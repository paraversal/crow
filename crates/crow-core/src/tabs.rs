/// What changed between two lists of tabs, for the tab bar's motion: the tabs
/// that are new, and the tabs that are gone with the place each one had.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TabChanges {
    pub opened: Vec<TabId>,
    pub closed: Vec<(usize, TabId)>,
}

/// Compare the tabs of the last draw with the tabs now (both in bar order).
pub fn tab_changes(before: &[TabId], now: &[TabId]) -> TabChanges {
    TabChanges {
        opened: now.iter().copied().filter(|id| !before.contains(id)).collect(),
        closed: before.iter().copied().enumerate().filter(|(_, id)| !now.contains(id)).collect(),
    }
}

/// Identifies a tab for its whole life, even as tabs around it open and close.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TabId(u64);

/// The tabs of one window, each holding a `T` (the UI keeps a pane there).
/// Never empty: closing the last tab means closing the window.
#[derive(Clone, Debug)]
pub struct Tabs<T> {
    tabs: Vec<(TabId, T)>,
    active: usize,
    next_id: u64,
}

impl<T> Tabs<T> {
    pub fn new(first: T) -> Self {
        Self { tabs: vec![(TabId(0), first)], active: 0, next_id: 1 }
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    /// Always false; present so `len` has its usual companion.
    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (TabId, &T)> {
        self.tabs.iter().map(|(id, t)| (*id, t))
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub fn active(&self) -> &T {
        &self.tabs[self.active].1
    }

    pub fn active_mut(&mut self) -> &mut T {
        &mut self.tabs[self.active].1
    }

    /// Open a tab right after the active one (Finder's placement) and activate it.
    pub fn open(&mut self, tab: T) -> TabId {
        let id = TabId(self.next_id);
        self.next_id += 1;
        self.tabs.insert(self.active + 1, (id, tab));
        self.active += 1;
        id
    }

    /// Open a tab at `index` (clamped to the end) and activate it: a closed tab
    /// comes back where it was.
    pub fn open_at(&mut self, index: usize, tab: T) -> TabId {
        let index = index.min(self.tabs.len());
        let id = TabId(self.next_id);
        self.next_id += 1;
        self.tabs.insert(index, (id, tab));
        self.active = index;
        id
    }

    /// Close the active tab and return it. Returns `None` when it is the last
    /// one, which stays open: the caller closes the window instead.
    pub fn close_active(&mut self) -> Option<T> {
        if self.tabs.len() == 1 {
            return None;
        }
        let (_, closed) = self.tabs.remove(self.active);
        self.active = self.active.min(self.tabs.len() - 1);
        Some(closed)
    }

    pub fn activate(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.active = index;
        }
    }

    /// Move the active tab by `delta`, wrapping around like Finder.
    pub fn cycle(&mut self, delta: isize) {
        let len = self.tabs.len() as isize;
        self.active = (self.active as isize + delta).rem_euclid(len) as usize;
    }
}

/// One tab's browser panes, in display order. Moving focus never reorders them.
#[derive(Debug)]
pub struct Panes<T> {
    left: T,
    right: Option<T>,
    focus_right: bool,
    left_share: f32,
}

impl<T> Panes<T> {
    pub fn new(left: T) -> Self {
        Self { left, right: None, focus_right: false, left_share: 0.5 }
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        std::iter::once(&self.left).chain(self.right.iter())
    }

    pub fn focused(&self) -> &T {
        if self.focus_right { self.right.as_ref().expect("right pane focused") } else { &self.left }
    }

    pub fn other(&self) -> Option<&T> {
        if self.focus_right { Some(&self.left) } else { self.right.as_ref() }
    }

    /// Reject a third pane so an existing browser cannot be silently discarded.
    pub fn split(&mut self, right: T) -> Result<(), T> {
        if self.right.is_some() {
            return Err(right);
        }
        self.left_share = 0.5;
        self.right = Some(right);
        self.focus_right = true;
        Ok(())
    }

    pub fn left_share(&self) -> f32 {
        self.left_share
    }

    pub fn resize(&mut self, share: f32) {
        self.left_share = share.clamp(0., 1.);
    }

    pub fn swap(&mut self) {
        if let Some(right) = &mut self.right {
            std::mem::swap(&mut self.left, right);
            self.focus_right = !self.focus_right;
        }
    }

    pub fn focus_other(&mut self) {
        if self.right.is_some() {
            self.focus_right = !self.focus_right;
        }
    }

    /// Keep the focused browser and return the other for cleanup or detaching.
    pub fn unsplit(&mut self) -> Option<T> {
        let right = self.right.take()?;
        Some(if std::mem::take(&mut self.focus_right) { std::mem::replace(&mut self.left, right) } else { right })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_changes_finds_opened_and_closed_tabs_with_their_old_places() {
        let mut t = Tabs::new("a");
        t.open("b");
        t.open("c");
        let before: Vec<TabId> = t.iter().map(|(id, _)| id).collect();
        assert_eq!(tab_changes(&before, &before), TabChanges::default());
        t.open("d");
        let after_open: Vec<TabId> = t.iter().map(|(id, _)| id).collect();
        let opened = tab_changes(&before, &after_open);
        assert_eq!(opened.opened.len(), 1);
        assert!(opened.closed.is_empty());
        t.close_active();
        t.close_active();
        let after_close: Vec<TabId> = t.iter().map(|(id, _)| id).collect();
        let closed = tab_changes(&after_open, &after_close);
        assert!(closed.opened.is_empty());
        assert_eq!(closed.closed.len(), 2);
        assert!(closed.closed.windows(2).all(|w| w[0].0 < w[1].0), "in bar order");
    }

    #[test]
    fn a_tab_reopens_at_its_old_place_or_at_the_end() {
        let mut t = Tabs::new("a");
        t.open("b");
        t.open_at(0, "c");
        t.open_at(9, "d");
        assert_eq!(t.iter().map(|(_, tab)| *tab).collect::<Vec<_>>(), ["c", "a", "b", "d"]);
        assert_eq!(*t.active(), "d");
    }

    #[test]
    fn each_tab_remembers_its_pair_and_focus() {
        let mut tabs = Tabs::new(Panes::new("a"));
        tabs.active_mut().split("b").unwrap();
        assert_eq!(tabs.active_mut().split("c"), Err("c"));
        tabs.open(Panes::new("c"));
        tabs.active_mut().focus_other();
        assert_eq!(tabs.active_mut().unsplit(), None);
        tabs.cycle(-1);
        assert_eq!(*tabs.active().focused(), "b");
        assert_eq!(tabs.active().other(), Some(&"a"));
        tabs.active_mut().swap();
        assert_eq!(*tabs.active().focused(), "b");
        assert_eq!(tabs.active().iter().copied().collect::<Vec<_>>(), ["b", "a"]);
        tabs.active_mut().swap();
        tabs.active_mut().focus_other();
        assert_eq!(tabs.active().iter().copied().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(tabs.active_mut().unsplit(), Some("b"));
        assert_eq!(*tabs.active().focused(), "a");
        tabs.active_mut().split("d").unwrap();
        assert_eq!(tabs.active_mut().unsplit(), Some("a"));
        assert_eq!(*tabs.active().focused(), "d");
        assert_eq!(tabs.active().other(), None);
    }

    fn names(t: &Tabs<&'static str>) -> Vec<&'static str> {
        t.iter().map(|(_, name)| *name).collect()
    }

    #[test]
    fn open_inserts_after_active() {
        let mut t = Tabs::new("a");
        t.open("b");
        t.activate(0);
        t.open("c");
        assert_eq!(names(&t), ["a", "c", "b"]);
        assert_eq!(t.active_index(), 1);
    }

    #[test]
    fn last_tab_cannot_close() {
        let mut t = Tabs::new("a");
        assert_eq!(t.close_active(), None);
        t.open("b");
        assert_eq!(t.close_active(), Some("b"));
        assert_eq!(names(&t), ["a"]);
    }

    #[test]
    fn closing_last_position_moves_left() {
        let mut t = Tabs::new("a");
        t.open("b");
        t.open("c");
        t.close_active();
        assert_eq!(*t.active(), "b");
    }

    #[test]
    fn ids_stay_stable() {
        let mut t = Tabs::new("a");
        let b = t.open("b");
        t.activate(0);
        t.open("c");
        assert!(t.iter().any(|(id, name)| id == b && *name == "b"));
    }

    #[test]
    fn cycle_wraps() {
        let mut t = Tabs::new("a");
        t.open("b");
        t.cycle(1);
        assert_eq!(t.active_index(), 0);
        t.cycle(-1);
        assert_eq!(t.active_index(), 1);
    }
}
