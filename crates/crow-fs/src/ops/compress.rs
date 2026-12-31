//! Compress: a ZIP archive like Archive Utility's, written by `/usr/bin/ditto`.
//!
//! `ditto` is a system tool, not a dependency. It takes one source, skips a file it
//! can't read with only a line on stderr (and exits 0), and hangs forever on a named
//! pipe, so the job never hands it a tree with a pipe in it and fails on the first
//! error line it prints.

use std::ffi::OsString;
use std::io::{self, BufRead};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use super::OpError;

/// Writes a ZIP archive of one file or folder. The app uses [`Ditto`]; tests can use
/// a fake that writes a known file or waits at a gate.
pub trait Archiver: Send + Sync {
    /// Archive `source` into `archive`, which does not exist yet. With `keep_parent`,
    /// the archive holds `source` itself (`dir/…`); without, a folder's contents sit at
    /// the archive's top level and a file is stored under its own name.
    ///
    /// `progress` gets the bytes archived so far and is called often, also while
    /// nothing is printed; an error from it (a cancel) stops the archiver and is
    /// returned. A partial `archive` may be left for the caller to remove.
    fn archive(
        &self,
        source: &Path,
        keep_parent: bool,
        archive: &Path,
        progress: &mut dyn FnMut(u64) -> Result<(), OpError>,
    ) -> Result<(), OpError>;
}

/// `ditto -c -k --sequesterRsrc`, what Archive Utility and Finder's Compress run:
/// extended attributes and tags travel as AppleDouble files under `__MACOSX/`.
pub struct Ditto;

const DITTO: &str = "/usr/bin/ditto";

/// How often the archiver polls for a cancel while `ditto` prints nothing (a big file).
const POLL: Duration = Duration::from_millis(50);

impl Archiver for Ditto {
    fn archive(
        &self,
        source: &Path,
        keep_parent: bool,
        archive: &Path,
        progress: &mut dyn FnMut(u64) -> Result<(), OpError>,
    ) -> Result<(), OpError> {
        let mut command = Command::new(DITTO);
        command.args(["-c", "-k", "--sequesterRsrc", "-V"]);
        if keep_parent {
            command.arg("--keepParent");
        }
        command.arg(source).arg(archive).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|e| OpError::Io(PathBuf::from(DITTO), Arc::new(e)))?;
        let stderr = child.stderr.take().expect("stderr is piped");
        // A reader thread, so a cancel is seen while ditto is busy with one big file.
        let (lines, received) = mpsc::channel::<Vec<u8>>();
        let reader = std::thread::Builder::new()
            .name("crow-ditto-stderr".into())
            .spawn(move || {
                for line in io::BufReader::new(stderr).split(b'\n') {
                    let Ok(line) = line else { break };
                    if lines.send(line).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| {
                // Nothing would read ditto's output or wait for it after this return.
                let _ = child.kill();
                let _ = child.wait();
                OpError::Io(source.to_path_buf(), Arc::new(e))
            })?;

        let mut done = 0u64;
        let mut first_error: Option<OpError> = None;
        let mut last_line = Vec::new();
        let stopped = loop {
            match received.recv_timeout(POLL) {
                Ok(line) => match parse_line(&line) {
                    Line::Bytes(bytes) => done = done.saturating_add(bytes),
                    Line::Error(path, message) => {
                        first_error.get_or_insert_with(|| OpError::Io(path, Arc::new(io::Error::other(message))));
                    }
                    Line::Other => last_line = line,
                },
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break None,
            }
            if let Err(error) = progress(done) {
                break Some(error);
            }
        };
        if let Some(error) = stopped {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(error);
        }
        let _ = reader.join();
        let status = child.wait().map_err(|e| OpError::Io(source.to_path_buf(), Arc::new(e)))?;
        if let Some(error) = first_error {
            return Err(error);
        }
        if !status.success() {
            let said = String::from_utf8_lossy(&last_line).trim().to_owned();
            let why = if said.is_empty() { format!("ditto stopped ({status})") } else { said };
            return Err(OpError::Io(source.to_path_buf(), Arc::new(io::Error::other(why))));
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Line {
    /// `123 bytes for ./dir/a.txt`
    Bytes(u64),
    /// `ditto: /full/path: Permission denied`
    Error(PathBuf, String),
    Other,
}

fn parse_line(line: &[u8]) -> Line {
    if let Some(rest) = line.strip_prefix(b"ditto: ") {
        // The path may hold ": " itself; the message is what follows the last one.
        let split = rest.windows(2).rposition(|pair| pair == b": ");
        return match split {
            Some(at) => Line::Error(
                PathBuf::from(OsString::from_vec(rest[..at].to_vec())),
                String::from_utf8_lossy(&rest[at + 2..]).trim().to_owned(),
            ),
            None => Line::Error(PathBuf::new(), String::from_utf8_lossy(rest).trim().to_owned()),
        };
    }
    if let Some(at) = line.windows(11).position(|w| w == b" bytes for ") {
        let digits: Vec<u8> = line[..at].iter().copied().filter(|b| *b != b',').collect();
        if !digits.is_empty()
            && digits.iter().all(u8::is_ascii_digit)
            && let Ok(bytes) = std::str::from_utf8(&digits).unwrap_or_default().parse()
        {
            return Line::Bytes(bytes);
        }
    }
    Line::Other
}

/// The archive's name for one item: "a.txt.zip", "dir.zip", every byte of the name kept.
pub(super) fn archive_name(item: &Path) -> Option<OsString> {
    let mut name = item.file_name()?.as_bytes().to_vec();
    name.extend_from_slice(b".zip");
    Some(OsString::from_vec(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ditto_lines_are_read_as_progress_errors_or_noise() {
        assert_eq!(parse_line(b"2 bytes for ./u/z.txt"), Line::Bytes(2));
        assert_eq!(parse_line(b"1,048,576 bytes for ./big"), Line::Bytes(1_048_576));
        assert_eq!(
            parse_line(b"ditto: /tmp/a: b/c.txt: Permission denied"),
            Line::Error(PathBuf::from("/tmp/a: b/c.txt"), "Permission denied".into())
        );
        assert_eq!(parse_line(b"copying file ./u/z.txt ... "), Line::Other);
        assert_eq!(parse_line(b">>> Copying u "), Line::Other);
        assert_eq!(parse_line(b"x bytes for ./y"), Line::Other);
    }

    #[test]
    fn archive_names_keep_every_byte() {
        assert_eq!(archive_name(Path::new("/x/a.txt")).unwrap(), OsString::from("a.txt.zip"));
        assert_eq!(archive_name(Path::new("/x/dir")).unwrap(), OsString::from("dir.zip"));
        let odd = PathBuf::from(OsString::from_vec(b"/x/f\xfe".to_vec()));
        assert_eq!(archive_name(&odd).unwrap().as_bytes(), b"f\xfe.zip");
    }
}
