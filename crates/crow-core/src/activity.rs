//! Telling apart History rows that would read the same.

use std::collections::{HashMap, HashSet};
use std::path::Path;

/// One row, as the text it would draw.
#[derive(Clone, Debug, Default)]
pub struct HistoryRow {
    pub label: String,
    /// The folders part of the second line, without the time.
    pub folders: String,
    pub size: Option<String>,
    pub modified: Option<String>,
    /// The row says it failed or was cancelled.
    pub stopped: bool,
}

/// What a row adds to its second line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tell {
    Nothing,
    Size,
    Modified,
    /// Show the time with seconds.
    Seconds,
}

/// Rows with the same label and folders, whatever their times, get the first fact
/// that differs between all of them: size, then modified date, then seconds.
/// Failed and cancelled rows, which have no facts, are compared among themselves.
pub fn tell_apart(rows: &[HistoryRow]) -> Vec<Tell> {
    let mut groups: HashMap<(&str, &str, bool), Vec<usize>> = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        groups.entry((&row.label, &row.folders, row.stopped)).or_default().push(i);
    }
    let mut tells = vec![Tell::Nothing; rows.len()];
    for group in groups.values().filter(|group| group.len() > 1) {
        let distinct = |fact: fn(&HistoryRow) -> Option<&String>| {
            let mut seen = HashSet::new();
            group.iter().all(|&i| fact(&rows[i]).is_some_and(|value| seen.insert(value)))
        };
        let tell = if distinct(|row| row.size.as_ref()) {
            Tell::Size
        } else if distinct(|row| row.modified.as_ref()) {
            Tell::Modified
        } else {
            Tell::Seconds
        };
        for &i in group {
            tells[i] = tell;
        }
    }
    tells
}

/// Each folder's name, with as many parents as it takes to differ from the other
/// folders given: `src`, or `app/src` and `core/src`.
pub fn folder_names<'a>(folders: impl IntoIterator<Item = &'a Path>) -> HashMap<&'a Path, String> {
    let folders: HashSet<&Path> = folders.into_iter().collect();
    let tail = |path: &Path, depth: usize| {
        let parts: Vec<_> = path.components().collect();
        let kept: std::path::PathBuf = parts[parts.len().saturating_sub(depth)..].iter().collect();
        kept.display().to_string()
    };
    let mut names = HashMap::new();
    let mut alike: Vec<&Path> = folders.into_iter().collect();
    let mut depth = 1;
    while !alike.is_empty() {
        let mut by_name: HashMap<String, Vec<&Path>> = HashMap::new();
        for path in alike.drain(..) {
            by_name.entry(tail(path, depth)).or_default().push(path);
        }
        for (name, paths) in by_name {
            // A path with no more parents to add keeps what it has.
            let (done, more): (Vec<_>, Vec<_>) = if paths.len() == 1 {
                (paths, Vec::new())
            } else {
                paths.into_iter().partition(|path| path.components().count() <= depth)
            };
            names.extend(done.into_iter().map(|path| (path, name.clone())));
            alike.extend(more);
        }
        depth += 1;
    }
    names
}

/// The most characters of one name a label shows.
const NAME_CHARS: usize = 32;

/// A label with its very long names cut in the middle, so both ends of each name,
/// "and 4 more" and a rename's new name stay in view when the label wraps.
pub fn short_label(label: &str) -> String {
    let short = |(text, name): (&str, bool)| {
        let count = text.chars().count();
        if !name || count <= NAME_CHARS {
            return text.to_owned();
        }
        let tail = NAME_CHARS / 2 - 1;
        let head: String = text.chars().take(NAME_CHARS - tail - 1).collect();
        let end: String = text.chars().skip(count - tail).collect();
        format!("{head}…{end}")
    };
    label_parts(label).into_iter().map(short).collect()
}

/// A label cut into pieces, `true` for the names.
fn label_parts(label: &str) -> Vec<(&str, bool)> {
    let mut parts = Vec::new();
    let mut rest = label;
    while let Some(open) = rest.find('“') {
        let start = open + '“'.len_utf8();
        let Some(len) = rest[start..].find('”') else { break };
        parts.push((&rest[..start], false));
        parts.push((&rest[start..start + len], true));
        rest = &rest[start + len..];
    }
    // The target of a Move or Copy is a name too, though it isn't quoted.
    let verb = label.split(' ').next().unwrap_or_default();
    match rest.find(" to ") {
        Some(at) if matches!(verb, "Move" | "Moving" | "Copy" | "Copying") => {
            let (head, target) = rest.split_at(at + " to ".len());
            parts.push((head, false));
            parts.push((target, true));
        }
        _ => parts.push((rest, false)),
    }
    parts.retain(|(text, _)| !text.is_empty());
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(label: &str, folders: &str, size: &str, modified: &str) -> HistoryRow {
        let some = |s: &str| (!s.is_empty()).then(|| s.to_owned());
        HistoryRow {
            label: label.into(),
            folders: folders.into(),
            size: some(size),
            modified: some(modified),
            stopped: false,
        }
    }

    #[test]
    fn two_trashes_of_one_name_show_their_sizes() {
        let rows = [row("Trash “example.txt”", "Docs", "1 KB", "a"), row("Trash “example.txt”", "Docs", "2 KB", "a")];
        assert_eq!(tell_apart(&rows), [Tell::Size; 2]);
    }

    #[test]
    fn the_same_name_in_two_folders_needs_nothing() {
        let rows = [row("Trash “a”", "Docs", "1 KB", "a"), row("Trash “a”", "Desktop", "1 KB", "a")];
        assert_eq!(tell_apart(&rows), [Tell::Nothing; 2]);
    }

    #[test]
    fn three_look_alikes_use_a_fact_that_separates_all_three() {
        let rows = [row("x", "f", "1 KB", "a"), row("x", "f", "1 KB", "b"), row("x", "f", "2 KB", "c")];
        assert_eq!(tell_apart(&rows), [Tell::Modified; 3]);
    }

    #[test]
    fn look_alikes_with_the_same_or_unknown_facts_show_seconds() {
        let rows = [row("x", "f", "1 KB", "a"), row("x", "f", "1 KB", "a")];
        assert_eq!(tell_apart(&rows), [Tell::Seconds; 2]);
        assert_eq!(tell_apart(&[row("x", "f", "", ""), row("x", "f", "", "")]), [Tell::Seconds; 2]);
    }

    #[test]
    fn failed_rows_do_not_cost_the_others_their_sizes() {
        let mut rows =
            [row("x", "f", "1 KB", "a"), row("x", "f", "2 KB", "a"), row("x", "f", "", ""), row("x", "f", "", "")];
        rows[2].stopped = true;
        assert_eq!(tell_apart(&rows[..3]), [Tell::Size, Tell::Size, Tell::Nothing]);
        rows[3].stopped = true;
        assert_eq!(tell_apart(&rows), [Tell::Size, Tell::Size, Tell::Seconds, Tell::Seconds]);
    }

    #[test]
    fn folders_take_parents_only_when_their_names_collide() {
        let paths = ["/p/app/src", "/p/core/src", "/p/docs", "/q/app/src"].map(Path::new);
        let names = folder_names(paths);
        assert_eq!(paths.map(|p| names[p].as_str()), ["p/app/src", "core/src", "docs", "q/app/src"]);
        let short = ["/src", "/a/src"].map(Path::new);
        let names = folder_names(short);
        assert_eq!(short.map(|p| names[p].as_str()), ["/src", "a/src"]);
    }

    #[test]
    fn a_long_name_is_cut_in_the_middle_and_the_rest_stays() {
        let long = format!("start{}end.txt", "x".repeat(60));
        let label = short_label(&format!("Trash “{long}” and “b” and 4 more"));
        assert!(label.starts_with("Trash “startx") && label.ends_with("xend.txt” and “b” and 4 more"), "{label}");
        assert_eq!(label.split(['“', '”']).nth(1).unwrap().chars().count(), NAME_CHARS);
        assert_eq!(short_label("Copy “a” to Desktop"), "Copy “a” to Desktop");
    }

    #[test]
    fn only_the_names_in_a_label_may_shorten() {
        let names = |label| label_parts(label).into_iter().filter(|p| p.1).map(|p| p.0).collect::<Vec<_>>();
        assert_eq!(names("Rename “a to b” to “c”"), ["a to b", "c"]);
        assert_eq!(names("Copy “a”, “b” and 4 more to Desktop"), ["a", "b", "Desktop"]);
        assert_eq!(names("Trash “a” and “b”"), ["a", "b"]);
        let label = "Moving “a” to X";
        assert_eq!(label_parts(label).iter().map(|p| p.0).collect::<String>(), label);
    }
}
