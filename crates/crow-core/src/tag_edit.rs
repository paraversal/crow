//! Editing the selection's Finder tags: which tags all, some or none of the
//! items carry, what a click on a tag or a colour dot changes, and the one
//! `SetTags` request that carries the edit. UI-free; the app reads the items'
//! tags off the main thread and hands them in.

use crow_fs::tags::{COLOR_ROW, Tag, label_names, same_name};

/// How many of the selected items carry a tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagState {
    None,
    Some,
    All,
}

impl TagState {
    fn of(carriers: usize, items: usize) -> Self {
        match carriers {
            0 => TagState::None,
            n if n >= items => TagState::All,
            _ => TagState::Some,
        }
    }
}

/// How many of `items` carry a tag named `name`.
fn carriers(items: &[Vec<Tag>], name: &str) -> usize {
    items.iter().filter(|tags| tags.iter().any(|tag| same_name(&tag.name, name))).count()
}

/// The colour row's dots, in Finder's order (Red, Orange, Yellow, Green, Blue,
/// Purple, Gray): each colour tag's state across the items. No items is all none.
pub fn color_row_states(items: &[Vec<Tag>]) -> [TagState; 7] {
    let names = label_names();
    COLOR_ROW.map(|color| TagState::of(carriers(items, &names[usize::from(color)]), items.len().max(1)))
}

/// A click on colour `color`'s dot: remove that colour tag when every item has
/// it, add it otherwise (Finder's toggle). Returns `(add, remove)`.
pub fn color_click(items: &[Vec<Tag>], color: u8) -> (Vec<Tag>, Vec<String>) {
    let name = label_names()[usize::from(color.min(7))].clone();
    if !items.is_empty() && carriers(items, &name) == items.len() {
        (Vec::new(), vec![name])
    } else {
        (vec![Tag::new(name, color)], Vec::new())
    }
}

/// One line of the Tags… sheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagRow {
    pub tag: Tag,
    /// The state when the sheet opened.
    pub initial: TagState,
    pub now: TagState,
}

/// The Tags… sheet's model: every tag the items carry, then the other known
/// tags, each with its state; toggled lines and typed new tags become one edit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagEdit {
    pub rows: Vec<TagRow>,
}

impl TagEdit {
    /// `items` are the selected items' tags; `known` the other tags to offer (the
    /// sidebar's, the colour tags), whose colour is used when a carried tag has none.
    pub fn new(items: &[Vec<Tag>], known: &[Tag]) -> Self {
        let total = items.len().max(1);
        let mut rows: Vec<TagRow> = Vec::new();
        let push = |tag: &Tag, rows: &mut Vec<TagRow>| {
            if rows.iter().any(|row| same_name(&row.tag.name, &tag.name)) {
                return;
            }
            let state = TagState::of(carriers(items, &tag.name), total);
            rows.push(TagRow { tag: tag.clone(), initial: state, now: state });
        };
        for tags in items {
            for tag in tags {
                push(tag, &mut rows);
            }
        }
        for tag in known {
            push(tag, &mut rows);
        }
        TagEdit { rows }
    }

    /// A click or Space on line `index`: none or some becomes all, all becomes none,
    /// and a line that started mixed comes back to mixed (left as it is), as an
    /// AppKit mixed-state checkbox cycles.
    pub fn toggle(&mut self, index: usize) {
        if let Some(row) = self.rows.get_mut(index) {
            row.now = match (row.now, row.initial) {
                (TagState::All, _) => TagState::None,
                (TagState::None, TagState::Some) => TagState::Some,
                _ => TagState::All,
            };
        }
    }

    /// A typed tag: an existing line (same name) is set to all; otherwise a new
    /// line is added, set to all, after the others. Returns its line.
    pub fn add_typed(&mut self, name: &str, color: u8) -> Option<usize> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        if let Some(index) = self.rows.iter().position(|row| same_name(&row.tag.name, name)) {
            self.rows[index].now = TagState::All;
            return Some(index);
        }
        self.rows.push(TagRow { tag: Tag::new(name, color), initial: TagState::None, now: TagState::All });
        Some(self.rows.len() - 1)
    }

    /// What Done applies: lines now on every item that weren't before are added,
    /// lines now on none that were on some are removed. Untouched mixed lines stay.
    pub fn changes(&self) -> (Vec<Tag>, Vec<String>) {
        let add = self.rows.iter().filter(|row| row.now == TagState::All && row.initial != TagState::All);
        let remove = self.rows.iter().filter(|row| row.now == TagState::None && row.initial != TagState::None);
        (add.map(|row| row.tag.clone()).collect(), remove.map(|row| row.tag.name.clone()).collect())
    }

    pub fn is_changed(&self) -> bool {
        self.rows.iter().any(|row| row.now != row.initial)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crow_fs::tags::{BLUE, GRAY, RED};

    fn tag(name: &str, color: u8) -> Tag {
        Tag::new(name, color)
    }

    #[test]
    fn color_row_shows_all_some_and_none() {
        let items = vec![vec![tag("Red", RED), tag("Blue", BLUE)], vec![tag("Red", RED)]];
        let states = color_row_states(&items);
        assert_eq!(states[0], TagState::All, "Red");
        assert_eq!(states[4], TagState::Some, "Blue");
        assert_eq!(states[6], TagState::None, "Gray");
        assert_eq!(color_row_states(&[]), [TagState::None; 7]);
    }

    #[test]
    fn a_colour_click_adds_unless_every_item_has_it() {
        let items = vec![vec![tag("Red", RED)], vec![]];
        assert_eq!(color_click(&items, RED), (vec![tag("Red", RED)], vec![]));
        let items = vec![vec![tag("Red", RED)], vec![tag("Red", RED)]];
        assert_eq!(color_click(&items, RED), (vec![], vec!["Red".to_owned()]));
        assert_eq!(color_click(&items, GRAY), (vec![tag("Gray", GRAY)], vec![]));
    }

    #[test]
    fn the_sheet_lists_carried_tags_then_known_ones() {
        let items = vec![vec![tag("Work", BLUE)], vec![tag("Work", BLUE), tag("Home", 0)]];
        let edit = TagEdit::new(&items, &[tag("Red", RED), tag("Home", 0)]);
        let lines: Vec<(&str, TagState)> = edit.rows.iter().map(|row| (row.tag.name.as_str(), row.now)).collect();
        assert_eq!(lines, [("Work", TagState::All), ("Home", TagState::Some), ("Red", TagState::None)]);
    }

    #[test]
    fn toggling_and_typing_make_one_edit() {
        let items = vec![vec![tag("Work", BLUE)], vec![tag("Work", BLUE), tag("Home", 0)]];
        let mut edit = TagEdit::new(&items, &[tag("Red", RED)]);
        assert!(!edit.is_changed());
        assert_eq!(edit.changes(), (vec![], vec![]));
        edit.toggle(0); // Work: all → none
        edit.toggle(1); // Home: some → all
        assert_eq!(edit.add_typed("  Urgent ", 0), Some(3));
        assert_eq!(edit.add_typed("Red", 0), Some(2), "an existing line is set, not added again");
        assert_eq!(edit.add_typed("   ", 0), None);
        let (add, remove) = edit.changes();
        assert_eq!(add, vec![tag("Home", 0), tag("Red", RED), tag("Urgent", 0)]);
        assert_eq!(remove, vec!["Work".to_owned()]);
        edit.toggle(1); // Home: all → none removes it from the one item that had it
        assert_eq!(edit.changes().1, vec!["Work".to_owned(), "Home".to_owned()]);
        edit.toggle(1); // Home: back to mixed, left as it is
        assert_eq!(edit.rows[1].now, TagState::Some);
        assert_eq!(edit.changes().1, vec!["Work".to_owned()]);
    }
}
