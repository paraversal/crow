//! Telling apart History rows that would read the same.

use std::collections::{HashMap, HashSet};

/// One row, as the text it would draw.
#[derive(Clone, Debug, Default)]
pub struct HistoryRow {
    pub label: String,
    /// The folders part of the second line, without the time.
    pub folders: String,
    pub size: Option<String>,
    pub modified: Option<String>,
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
pub fn tell_apart(rows: &[HistoryRow]) -> Vec<Tell> {
    let mut groups: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        groups.entry((&row.label, &row.folders)).or_default().push(i);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn row(label: &str, folders: &str, size: &str, modified: &str) -> HistoryRow {
        let some = |s: &str| (!s.is_empty()).then(|| s.to_owned());
        HistoryRow { label: label.into(), folders: folders.into(), size: some(size), modified: some(modified) }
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
}
