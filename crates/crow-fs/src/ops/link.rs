//! Make Alias and Make Symbolic Link: a new item beside each original that points at it.
//!
//! An alias is a macOS bookmark file (it follows the original when it moves), written
//! by AppKit, which `crow-fs` can't call: the app hands the job an [`AliasWriter`] the
//! way it hands it a `Trash`. A symbolic link stores the original's absolute path (the
//! link is usually moved elsewhere afterwards, which would break a relative one).

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// Writes a macOS alias file. The app uses the bookmark-file writer in `crow-macos`;
/// tests use a fake.
pub trait AliasWriter: Send + Sync {
    /// Write an alias to `original` at `alias`, which does not exist yet.
    fn write_alias(&self, original: &Path, alias: &Path) -> io::Result<()>;
}

/// The default writer where no platform one was given: making an alias fails.
pub struct NoAliasWriter;

impl AliasWriter for NoAliasWriter {
    fn write_alias(&self, _original: &Path, _alias: &Path) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "aliases can't be made here"))
    }
}

/// Which kind of link a request makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkKind {
    Alias,
    Symlink,
}

impl LinkKind {
    fn word(self) -> &'static str {
        match self {
            LinkKind::Alias => "alias",
            LinkKind::Symlink => "symlink",
        }
    }
}

/// Finder's alias names beside `name` in `dir`: "report.pdf alias", "report.pdf alias 2",
/// … (the whole name, extension included, then the word), without checking the disk.
pub(crate) fn link_candidates<'a>(
    dir: &'a Path,
    name: &'a OsStr,
    kind: LinkKind,
) -> impl Iterator<Item = PathBuf> + 'a {
    let word = kind.word();
    std::iter::once(format!(" {word}")).chain((2..).map(move |n| format!(" {word} {n}"))).map(move |suffix| {
        let mut bytes = Vec::with_capacity(name.len() + suffix.len());
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(suffix.as_bytes());
        dir.join(OsString::from_vec(bytes))
    })
}

/// The path a symbolic link to `original` stores: absolute, so the link keeps working
/// wherever it is moved.
pub(crate) fn symlink_target(original: &Path) -> io::Result<PathBuf> {
    std::path::absolute(original)
}

/// Where a symbolic link finally leads: each link in a chain is followed (a relative
/// target is read from the link's own folder), keeping the folders above as they are
/// spelled rather than canonicalizing them. An error when the chain is broken, loops,
/// or ends at nothing.
pub fn symlink_original(link: &Path) -> io::Result<PathBuf> {
    const MAX_LINKS: usize = 40;
    let mut path = link.to_path_buf();
    for _ in 0..MAX_LINKS {
        if !path.symlink_metadata()?.file_type().is_symlink() {
            return Ok(path);
        }
        let target = std::fs::read_link(&path)?;
        path = match path.parent() {
            Some(parent) if target.is_relative() => normalize(&parent.join(target)),
            _ => normalize(&target),
        };
    }
    Err(io::Error::new(io::ErrorKind::InvalidInput, "too many levels of symbolic links"))
}

/// `a/./b/../c` → `a/c`, lexically. A `..` after a symlinked folder could mean
/// something else on disk, but the result is only shown and navigated to, and a
/// path that does not exist fails the next step.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chain_of_links_leads_to_the_original() {
        let dir = crate::test_support::TempDir::new("crow-link-original-");
        let original = dir.join("sub/a.txt");
        std::fs::create_dir_all(original.parent().unwrap()).unwrap();
        std::fs::write(&original, "a").unwrap();
        std::os::unix::fs::symlink("sub/a.txt", dir.join("rel")).unwrap();
        std::os::unix::fs::symlink(dir.join("rel"), dir.join("abs")).unwrap();
        std::os::unix::fs::symlink("../rel", dir.join("sub/up")).unwrap();
        assert_eq!(symlink_original(&dir.join("abs")).unwrap(), original);
        assert_eq!(symlink_original(&dir.join("sub/up")).unwrap(), original);
        assert_eq!(symlink_original(&original).unwrap(), original, "a plain file is its own original");

        std::os::unix::fs::symlink("gone", dir.join("broken")).unwrap();
        assert!(symlink_original(&dir.join("broken")).is_err());
        std::os::unix::fs::symlink("loop", dir.join("loop")).unwrap();
        assert!(symlink_original(&dir.join("loop")).is_err());
    }
}
