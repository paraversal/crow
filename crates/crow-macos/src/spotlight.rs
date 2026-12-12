//! Whole-disk name search through Spotlight's `mdfind`. It streams paths and
//! stats each result on the calling (background) thread; killing the child
//! stops the query. Spotlight only sees indexed volumes, which the UI says.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BATCH: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpotlightHit {
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_package: bool,
    pub modified: Option<SystemTime>,
    pub size: u64,
    /// Spotlight's `kMDItemLastUsedDate`, asked for only by Recents.
    pub last_used: Option<SystemTime>,
}

/// Finder's Recents, as its `myDocuments.cannedSearch` defines it: the user's
/// documents (content, Office files, archives) that have ever been opened, with no
/// date window. The caller scopes it to the home folder (Finder's "my files").
pub const RECENTS_EXPRESSION: &str = r#"(kMDItemLastUsedDate = "*") && ((kMDItemContentTypeTree = public.content) || (kMDItemContentTypeTree = "com.microsoft.*"cdw) || (kMDItemContentTypeTree = public.archive))"#;

const LAST_USED: &str = "kMDItemLastUsedDate";

/// Recents, narrowed to names containing `name` when it isn't empty.
pub fn recents_expression(name: &str) -> String {
    if name.is_empty() {
        RECENTS_EXPRESSION.to_owned()
    } else {
        format!("({RECENTS_EXPRESSION}) && kMDItemFSName == \"*{}*\"cd", escape_literal(name))
    }
}

/// A metadata predicate Spotlight can answer for an empty text query. Kind is
/// decided by the content type tree (or an exact name suffix); the age upper
/// bound excludes future modification dates, which the engine predicate also
/// rejects client-side.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpotlightPredicate {
    pub content_type: Option<&'static str>,
    pub extension: Option<String>,
    pub modified_within_secs: Option<u64>,
    /// Finder tag values; every one must be present (Spotlight ANDs them).
    pub tags: Vec<String>,
    /// A name substring, for a tag query that also has text. `mdfind -name`
    /// cannot be combined with raw attributes, so the unified expression uses
    /// `kMDItemFSName` with the same case-insensitive substring semantics.
    pub name_contains: Option<String>,
}

/// Escape a `mdfind` quoted-literal value. `&`, `(` and `)` are literal inside
/// quotes; `*` and `?` are wildcards even there, and a quote or backslash needs
/// escaping. Verified with `mdfind` on macOS 27: `"star*tag"` also matched a
/// file tagged `starXXtag`, while `"star\*tag"` matched only the literal name.
pub fn escape_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '*' => out.push_str("\\*"),
            '?' => out.push_str("\\?"),
            _ => out.push(ch),
        }
    }
    out
}

impl SpotlightPredicate {
    /// The raw `mdfind` query, or `None` when nothing narrows the scan.
    pub fn expression(&self) -> Option<String> {
        let mut conditions: Vec<String> = Vec::new();
        if let Some(content_type) = self.content_type {
            conditions.push(format!("kMDItemContentTypeTree == \"{}\"", escape_literal(content_type)));
        }
        if let Some(extension) = &self.extension {
            conditions.push(format!("kMDItemFSName == \"*.{}\"cd", escape_literal(extension)));
        }
        if let Some(name) = &self.name_contains
            && !name.is_empty()
        {
            conditions.push(format!("kMDItemFSName == \"*{}*\"cd", escape_literal(name)));
        }
        for tag in &self.tags {
            conditions.push(format!("kMDItemUserTags == \"{}\"", escape_literal(tag)));
        }
        if let Some(seconds) = self.modified_within_secs {
            conditions.push(format!(
                "kMDItemFSContentChangeDate >= $time.now(-{seconds}) && kMDItemFSContentChangeDate <= $time.now(0)"
            ));
        }
        (!conditions.is_empty()).then(|| conditions.join(" && "))
    }
}

/// Run `mdfind -name query`, sending hits in batches. Returns an error only when
/// Spotlight itself fails; no results is success.
pub fn spotlight_names(query: &str, sink: impl FnMut(Vec<SpotlightHit>), cancel: &AtomicBool) -> Result<(), String> {
    run_mdfind(vec![OsString::from("-name"), OsString::from(query)], sink, cancel)
}

/// Run a raw metadata-only `mdfind` expression (no `-name`), for an empty text
/// query with kind/age predicates.
pub fn spotlight_expression(
    expression: &str,
    sink: impl FnMut(Vec<SpotlightHit>),
    cancel: &AtomicBool,
) -> Result<(), String> {
    run_mdfind(vec![OsString::from(expression)], sink, cancel)
}

/// Recents under `home` (names containing `name`), each hit with its last-used date.
pub fn spotlight_recents(
    home: &Path,
    name: &str,
    sink: impl FnMut(Vec<SpotlightHit>),
    cancel: &AtomicBool,
) -> Result<(), String> {
    let args = vec![
        OsString::from("-onlyin"),
        home.as_os_str().to_owned(),
        OsString::from("-attr"),
        OsString::from(LAST_USED),
        OsString::from(recents_expression(name)),
    ];
    run_mdfind_with(args, true, sink, cancel)
}

/// The last-opened dates Spotlight knows for the items directly inside `dir`: one
/// query for every used item under it, nothing statted. An unindexed volume
/// answers with nothing, as Finder shows no dates there. Kills the child when
/// `cancel` is set.
pub fn last_opened_in(dir: &Path, cancel: &AtomicBool) -> Result<HashMap<PathBuf, SystemTime>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(HashMap::new());
    }
    let canonical = std::fs::canonicalize(dir).ok();
    let mut child = Command::new("/usr/bin/mdfind")
        .arg("-onlyin")
        .arg(dir)
        .arg("-attr")
        .arg(LAST_USED)
        .arg(format!("{LAST_USED} = \"*\""))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Spotlight failed: {e}"))?;
    let stdout = child.stdout.take().ok_or_else(|| "Spotlight failed: no output".to_owned())?;
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    let mut dates = HashMap::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(HashMap::new());
        }
        let Some(raw) = next_path(&mut reader, &mut line) else { break };
        let (path, date) = split_attr(raw.as_os_str().as_bytes());
        if let Some(date) = date
            && let Some(child_path) = direct_child_under(&path, dir, canonical.as_deref())
        {
            dates.insert(child_path, date);
        }
    }
    let _ = child.wait();
    Ok(dates)
}

/// If `path` is a direct child of `dir` (or its canonical path, since `mdfind`
/// prints canonical paths even when `-onlyin` was a symlink), return it keyed
/// under `dir` so it matches the folder listing's paths.
fn direct_child_under(path: &Path, dir: &Path, canonical: Option<&Path>) -> Option<PathBuf> {
    let parent = path.parent()?;
    if parent == dir || canonical.is_some_and(|canon| parent == canon) {
        Some(dir.join(path.file_name()?))
    } else {
        None
    }
}

/// A `mdfind -attr kMDItemLastUsedDate` line: the path, then three spaces and
/// `kMDItemLastUsedDate = 2026-11-15 19:16:39 +0000` (or `(null)`).
fn split_attr(line: &[u8]) -> (PathBuf, Option<SystemTime>) {
    let marker = format!("   {LAST_USED} = ");
    let marker = marker.as_bytes();
    let at = line.windows(marker.len()).rposition(|window| window == marker);
    match at {
        Some(at) => {
            let value = std::str::from_utf8(&line[at + marker.len()..]).ok();
            (PathBuf::from(OsString::from_vec(line[..at].to_vec())), value.and_then(parse_date))
        }
        None => (PathBuf::from(OsString::from_vec(line.to_vec())), None),
    }
}

/// `2026-11-15 19:16:39 +0000` as Spotlight prints a date.
fn parse_date(text: &str) -> Option<SystemTime> {
    let text = text.trim();
    let (date, rest) = text.split_once(' ')?;
    let (time, zone) = rest.split_once(' ')?;
    let mut ymd = date.split('-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (ymd.next()??, ymd.next()??, ymd.next()??);
    let mut hms = time.split(':').map(|part| part.parse::<i64>().ok());
    let (hour, minute, second) = (hms.next()??, hms.next()??, hms.next()??);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..=60).contains(&second)
        || zone.len() != 5
        || !zone.is_ascii()
    {
        return None;
    }
    let sign = match zone.as_bytes()[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let offset = sign * (zone[1..3].parse::<i64>().ok()? * 3600 + zone[3..5].parse::<i64>().ok()? * 60);
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset;
    u64::try_from(seconds).ok().map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds))
}

fn run_mdfind(args: Vec<OsString>, sink: impl FnMut(Vec<SpotlightHit>), cancel: &AtomicBool) -> Result<(), String> {
    run_mdfind_with(args, false, sink, cancel)
}

fn run_mdfind_with(
    args: Vec<OsString>,
    attr: bool,
    mut sink: impl FnMut(Vec<SpotlightHit>),
    cancel: &AtomicBool,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    let mut child = Command::new("/usr/bin/mdfind")
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Spotlight search failed: {e}"))?;
    let stdout = child.stdout.take().ok_or_else(|| "Spotlight search failed: no output".to_owned())?;
    let mut batch = Vec::with_capacity(BATCH);
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(());
        }
        let Some(path) = next_path(&mut reader, &mut line) else { break };
        let (path, last_used) = if attr { split_attr(path.as_os_str().as_bytes()) } else { (path, None) };
        let metadata = std::fs::symlink_metadata(&path).ok();
        let is_symlink = metadata.as_ref().is_some_and(|meta| meta.is_symlink());
        let metadata = if is_symlink { std::fs::metadata(&path).ok() } else { metadata };
        let is_dir = metadata.as_ref().is_some_and(|meta| meta.is_dir());
        let is_package = is_dir && !is_symlink && crow_fs::read_package_path(&path);
        let modified = metadata.as_ref().and_then(|meta| meta.modified().ok());
        let size = metadata.as_ref().map_or(0, |meta| meta.len());
        batch.push(SpotlightHit { path, is_dir, is_package, modified, size, last_used });
        if batch.len() >= BATCH {
            sink(std::mem::take(&mut batch));
        }
    }
    if !batch.is_empty() {
        sink(batch);
    }
    let status = child.wait().map_err(|e| format!("Spotlight search failed: {e}"))?;
    if !status.success() {
        let mut stderr = String::new();
        if let Some(mut error) = child.stderr.take() {
            let _ = error.read_to_string(&mut stderr);
        }
        return Err(format!("Spotlight search failed: {}", stderr.trim()));
    }
    Ok(())
}

/// The next path in `mdfind`'s output, one per line, as raw bytes: one path that
/// is not UTF-8 must not end the whole search. Skips empty lines; `None` at the end.
fn next_path(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Option<PathBuf> {
    loop {
        line.clear();
        match reader.read_until(b'\n', line) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if !line.is_empty() {
            return Some(PathBuf::from(OsString::from_vec(line.clone())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MAC-6: a path that is not UTF-8 is kept byte for byte, and the paths after
    /// it still arrive.
    #[test]
    fn output_paths_keep_raw_bytes_and_continue_past_non_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let output: &[u8] = b"/a/first.txt\n/a/bad\xff\xfename\n\n/a/after.txt\n/a/last-without-newline";
        let mut reader = output;
        let mut line = Vec::new();
        let paths: Vec<PathBuf> = std::iter::from_fn(|| next_path(&mut reader, &mut line)).collect();
        assert_eq!(paths.len(), 4, "{paths:?}");
        assert_eq!(paths[0], PathBuf::from("/a/first.txt"));
        assert_eq!(paths[1].as_os_str().as_bytes(), b"/a/bad\xff\xfename");
        assert_eq!(paths[2], PathBuf::from("/a/after.txt"));
        assert_eq!(paths[3], PathBuf::from("/a/last-without-newline"));
    }

    #[test]
    fn last_used_lines_split_into_path_and_date() {
        let (path, date) = split_attr(b"/a/b c.md   kMDItemLastUsedDate = 2026-11-15 19:16:39 +0000");
        assert_eq!(path, PathBuf::from("/a/b c.md"));
        assert_eq!(date, Some(UNIX_EPOCH + Duration::from_secs(1_794_770_199)));
        let (path, date) = split_attr(b"/a/x   kMDItemLastUsedDate = (null)");
        assert_eq!((path, date), (PathBuf::from("/a/x"), None));
        assert_eq!(split_attr(b"/plain").0, PathBuf::from("/plain"));
        assert_eq!(parse_date("1970-01-01 01:00:00 +0100"), Some(UNIX_EPOCH));
        assert_eq!(parse_date("2000-03-01 00:00:00 +0000"), Some(UNIX_EPOCH + Duration::from_secs(951_868_800)));
        assert_eq!(parse_date("garbage"), None);
        assert_eq!(parse_date("2026-11-15 19:16:39 +\u{e000}0"), None, "non-ASCII 5-byte zone must not panic");
        assert_eq!(parse_date("2026-11-15 25:00:00 +0000"), None);
    }

    #[test]
    fn direct_child_matches_symlinked_and_canonical_parents_only() {
        let dir = Path::new("/tmp/link");
        let canon = Path::new("/private/tmp/real");
        assert_eq!(
            direct_child_under(Path::new("/private/tmp/real/a.txt"), dir, Some(canon)),
            Some(PathBuf::from("/tmp/link/a.txt"))
        );
        assert_eq!(
            direct_child_under(Path::new("/tmp/link/b.txt"), dir, Some(canon)),
            Some(PathBuf::from("/tmp/link/b.txt"))
        );
        assert_eq!(direct_child_under(Path::new("/private/tmp/real/sub/c.txt"), dir, Some(canon)), None);
    }

    #[test]
    fn recents_is_finders_query_narrowed_by_name() {
        assert_eq!(recents_expression(""), RECENTS_EXPRESSION);
        assert_eq!(
            recents_expression("re*port"),
            format!(r#"({RECENTS_EXPRESSION}) && kMDItemFSName == "*re\*port*"cd"#)
        );
    }

    #[test]
    fn tag_and_name_terms_are_escaped_literals() {
        let predicate = SpotlightPredicate {
            tags: vec!["say \"hi\"".into(), "a\\b".into(), "star*tag".into(), "q?tag".into()],
            name_contains: Some("wo*rk?".into()),
            ..Default::default()
        };
        assert_eq!(
            predicate.expression().as_deref(),
            Some(
                r#"kMDItemFSName == "*wo\*rk\?*"cd && kMDItemUserTags == "say \"hi\"" && kMDItemUserTags == "a\\b" && kMDItemUserTags == "star\*tag" && kMDItemUserTags == "q\?tag""#
            )
        );
        assert_eq!(SpotlightPredicate::default().expression(), None);
    }

    #[test]
    fn the_extension_is_an_escaped_literal() {
        let predicate = SpotlightPredicate { extension: Some("t\"x*".into()), ..Default::default() };
        assert_eq!(predicate.expression().as_deref(), Some(r#"kMDItemFSName == "*.t\"x\*"cd"#));
    }

    #[test]
    fn a_tag_only_predicate_is_one_condition_per_value() {
        let predicate = SpotlightPredicate { tags: vec!["Work".into(), "review".into()], ..Default::default() };
        assert_eq!(
            predicate.expression().as_deref(),
            Some(r#"kMDItemUserTags == "Work" && kMDItemUserTags == "review""#)
        );
    }
}
