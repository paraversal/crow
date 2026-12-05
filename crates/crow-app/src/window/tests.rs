use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{Action, Entity, TestAppContext, VisualTestContext, WindowHandle};

use crow_fs::ops::{
    Conflict, ConflictKey, ConflictReason, EntryKind, FileIdentity, JobEvent, JobId, Outcome, Record, Step,
};
use crow_fs::testing::{Churn, ChurnHandle, EdgeTree};
use crow_search::{Control, Hit, HitKind, Query, RuleSet};

use crate::actions::StartFilter;
use crate::search::{MAX_OTHER_ROWS, MAX_STRONG_ROWS};

use super::operation_ui::quit;
use super::palette_view::{PALETTE_LIST_PAD, PaletteMode};
use super::*;
use crate::palette::{Item, Row, Source};
use crow_core::motion::Fx;

fn test_ranges(start: usize, end: usize) -> Vec<std::ops::Range<usize>> {
    std::iter::once(start..end).collect()
}

/// Deterministic Finder tags for folder-filter tests, with a read count so a
/// name-filter change can prove it reused the metadata facts.
struct TagMap {
    tags: std::collections::HashMap<PathBuf, Result<Vec<String>, String>>,
    reads: Arc<std::sync::atomic::AtomicUsize>,
}

impl crow_search::TagReader for TagMap {
    fn read_tags(&self, path: &Path) -> Result<Vec<String>, String> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.tags.get(path).cloned().unwrap_or_else(|| Ok(Vec::new()))
    }
}

/// A synthetic hit for `add_test_hits`.
fn test_hit(path: PathBuf, kind: HitKind, score: u32) -> Hit {
    Hit { path, is_dir: false, hidden: false, score, kind, modified: None, size: 0 }
}

fn content_hit(path: PathBuf) -> Hit {
    test_hit(
        path,
        HitKind::Content { line: 1, text: "qqzz lives here".to_owned(), ranges: test_ranges(0, 4), more: 0 },
        0,
    )
}

fn strong_hit(path: PathBuf) -> Hit {
    test_hit(path, HitKind::Name { ranges: test_ranges(0, 4) }, 100)
}

fn weak_hit(path: PathBuf) -> Hit {
    test_hit(path, HitKind::Name { ranges: vec![0..1, 2..3] }, 10)
}

/// The parent of a `/tmp` fixture, so its `.trash-*` sibling dies with it.
/// Every child is removed through `remove_tree`, which restores a mode-000
/// folder before deleting, even when a test failed before its own restore.
struct TestParent {
    dir: tempfile::TempDir,
}

impl Drop for TestParent {
    fn drop(&mut self) {
        let Ok(entries) = std::fs::read_dir(self.dir.path()) else { return };
        for entry in entries.flatten() {
            let _ = crow_fs::testing::remove_tree(&entry.path());
        }
    }
}

/// A `/tmp` parent with a named child. The parent guard also owns the sibling
/// `.trash-*` folder `open_with` creates, so a test cannot leak either.
fn temp_root(prefix: &str) -> (TestParent, PathBuf) {
    let guard = tempfile::Builder::new().prefix("crow-test-").tempdir_in("/tmp").expect("create fixture root");
    let path = guard.path().join(prefix.trim_end_matches('-'));
    std::fs::create_dir_all(&path).expect("create fixture child");
    (TestParent { dir: guard }, path)
}

/// An owned `/tmp` fixture. The base stays `/tmp`, not `std::env::temp_dir()`:
/// the palette scores a folder's whole path, so a random `$TMPDIR` prefix can
/// make a query match an unrelated sibling. The guard removes the tree when the
/// test and every clone finish.
#[derive(Clone)]
struct TestRoot {
    path: PathBuf,
    _guard: Arc<TestParent>,
}

impl TestRoot {
    fn new(prefix: &str) -> Self {
        let (guard, path) = temp_root(prefix);
        Self { path, _guard: Arc::new(guard) }
    }
}

impl std::fmt::Debug for TestRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.path.fmt(f)
    }
}

impl PartialEq<TestRoot> for PathBuf {
    fn eq(&self, other: &TestRoot) -> bool {
        self == &other.path
    }
}

impl PartialEq<PathBuf> for TestRoot {
    fn eq(&self, other: &PathBuf) -> bool {
        &self.path == other
    }
}

impl std::ops::Deref for TestRoot {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for TestRoot {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

/// `root/{alpha/inner/, beta/, notes.txt}` under an owned `/tmp` parent.
fn fixture(name: &str) -> TestRoot {
    let root = TestRoot::new(&format!("crow-app-{name}-"));
    std::fs::create_dir_all(root.join("alpha/inner")).expect("create fixture");
    std::fs::create_dir_all(root.join("beta")).expect("create fixture");
    std::fs::write(root.join("notes.txt"), "hello\n").expect("create fixture");
    root
}

fn copy_tree(source: &Path, target: &Path) {
    std::fs::create_dir_all(target).expect("create copied tree");
    for entry in std::fs::read_dir(source).expect("read copied tree") {
        let entry = entry.expect("copied entry");
        let to = target.join(entry.file_name());
        if entry.file_type().expect("copied type").is_dir() {
            copy_tree(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).expect("copy fixture file");
        }
    }
}

/// The deterministic search corpus (`crow_search::corpus`) at a fresh `/tmp`
/// path. The guard restores the unreadable folder's mode before deleting, so a
/// failure cannot leak it into the next run.
struct CorpusRoot {
    path: PathBuf,
    _guard: TestParent,
}

impl std::ops::Deref for CorpusRoot {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for CorpusRoot {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for CorpusRoot {
    fn drop(&mut self) {
        let _ = crow_search::corpus::remove(&self.path);
    }
}

fn corpus_fixture(name: &str) -> CorpusRoot {
    let (guard, path) = temp_root(&format!("crow-app-{name}-"));
    crow_search::corpus::build(&path).expect("build the search corpus");
    CorpusRoot { path, _guard: guard }
}

/// A fixture-owning test that unwinds still removes its tree and the sibling
/// trash folder.
#[test]
fn a_window_fixture_is_removed_on_unwind() {
    use std::sync::{Arc, Mutex};

    let path = Arc::new(Mutex::new(None));
    let tracked = path.clone();
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let root = fixture("unwind");
        *tracked.lock().unwrap() = Some(root.to_path_buf());
        assert!(root.join("notes.txt").exists());
        panic!("deliberate fixture panic");
    }));
    assert!(caught.is_err());
    let path = path.lock().unwrap().clone().expect("the fixture path");
    assert!(!path.exists(), "the fixture guard removed the tree");
    assert!(!path.parent().unwrap().exists(), "and its parent with the trash folder");
}

#[gpui::test]
fn first_row_sits_below_the_header_line(cx: &mut TestAppContext) {
    let root = fixture("list-inset");
    let (_view, mut cx) = open(cx, &root);
    let header = cx.debug_bounds("table-header").expect("header");
    let row = cx.debug_bounds("row-alpha").expect("first row");
    assert_eq!(row.top() - header.bottom(), px(crate::pane::LIST_TOP_INSET));
}

#[gpui::test]
fn list_dividers_trade_width_with_the_next_column(cx: &mut TestAppContext) {
    let root = fixture("list-dividers");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    settle(&view, &mut cx);
    let modifiers = gpui::Modifiers::default();
    let width = |cx: &mut VisualTestContext, i: usize| {
        let id = ["column-header-0", "column-header-1", "column-header-2"][i];
        cx.debug_bounds(id).expect("header cell").size.width
    };
    let (name, first, second) = (width(&mut cx, 0), width(&mut cx, 1), width(&mut cx, 2));
    let start = cx.debug_bounds("column-resize-1").expect("divider").center();
    // Far past the pane's edge, over the sidebar: the drag keeps following the pointer.
    let end = start - gpui::point(px(2000.), px(0.));
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(start + gpui::point(px(25.), px(0.)), Some(gpui::MouseButton::Left), modifiers);
    assert_eq!(cx.debug_bounds("column-resize-1").unwrap().center().x - start.x, px(25.), "the divider follows");
    assert_eq!((width(&mut cx, 1), width(&mut cx, 2)), (first + px(25.), second - px(25.)), "the next column gives");
    assert_eq!(width(&mut cx, 0), name, "Name stays");
    cx.simulate_mouse_move(end, Some(gpui::MouseButton::Left), modifiers);
    cx.simulate_mouse_up(end, gpui::MouseButton::Left, modifiers);
    settle(&view, &mut cx);
    assert!(width(&mut cx, 1) < first, "the column shrank to its minimum: {:?}", width(&mut cx, 1));
    assert_eq!(width(&mut cx, 1) + width(&mut cx, 2), first + second, "and the next column took the rest");
}

struct FixedSizer;

impl crate::folder_sizes::Sizer for FixedSizer {
    fn measure(&self, _: &Path, _: &crow_fs::sizes::Cancel) -> Option<crow_fs::sizes::Measured> {
        Some(crow_fs::sizes::Measured { bytes: 1_500_000, ..Default::default() })
    }
}

#[gpui::test]
fn a_folder_size_appears_after_the_measure(cx: &mut TestAppContext) {
    let root = fixture("folder-size-column");
    let (_view, mut cx) = open(cx, &root);
    let label = |cx: &mut VisualTestContext, name: &str| {
        let selector = format!("row-{name}");
        cx.update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec())
            .into_iter()
            .find(|element| element.selector.as_deref() == Some(selector.as_str()))
            .and_then(|element| element.label)
            .unwrap_or_default()
    };
    let before = label(&mut cx, "alpha");
    assert!(before.contains("size not calculated"), "before the measure: {before}");
    cx.update(|_, cx| crate::folder_sizes::init_for_tests(cx, std::sync::Arc::new(FixedSizer)));
    cx.update(|_, cx| {
        cx.global_mut::<crate::ui::Ui>().settings.folder_sizes = crow_core::FolderSizesMode::Visible;
    });
    // The draw that reports the visible rows still shows the old value; the test
    // runs the queued measure, and the next draw sees the result.
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    let measuring = label(&mut cx, "alpha");
    assert!(measuring.contains("calculating size"), "the measuring draw waits, it is not `--`: {measuring}");
    cx.update(|_, cx| {
        let service = cx.global::<crate::folder_sizes::SizeService>().0.clone();
        service.update(cx, |service, cx| service.measure_now(cx));
    });
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    let after = label(&mut cx, "alpha");
    assert!(after.contains("1.5 MB"), "after the measure: {after}");
}

#[gpui::test]
fn the_row_height_measure_pass_does_not_shrink_the_visible_sizes(cx: &mut TestAppContext) {
    let root = fixture("folder-size-measure-pass");
    let (_view, mut cx) = open(cx, &root);
    cx.update(|_, cx| crate::folder_sizes::init_for_tests(cx, std::sync::Arc::new(FixedSizer)));
    cx.update(|_, cx| {
        cx.global_mut::<crate::ui::Ui>().settings.folder_sizes = crow_core::FolderSizesMode::Visible;
    });
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    let (visible, live, cancelled) = cx.update(|_, cx| {
        let service = cx.global::<crate::folder_sizes::SizeService>().0.clone();
        service.read(cx).visible_and_live_requests()
    });
    assert!(visible > 1, "every folder row is reported, not only the one `uniform_list` measures: {visible}");
    assert_eq!(live, visible, "one walk per row");
    assert_eq!(cancelled, 0, "no frame cancelled a walk to ask for it again");
}

#[gpui::test]
fn palette_calculate_folder_sizes_measures_when_off(cx: &mut TestAppContext) {
    let root = fixture("calculate-sizes");
    let (_view, mut cx) = open(cx, &root);
    cx.update(|_, cx| crate::folder_sizes::init_for_tests(cx, std::sync::Arc::new(FixedSizer)));
    let label = |cx: &mut VisualTestContext, name: &str| {
        let selector = format!("row-{name}");
        cx.update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec())
            .into_iter()
            .find(|element| element.selector.as_deref() == Some(selector.as_str()))
            .and_then(|element| element.label)
            .unwrap_or_default()
    };
    assert!(label(&mut cx, "alpha").contains("size not calculated"), "the setting is off");
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">calculate folder sizes");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|_, cx| {
        let service = cx.global::<crate::folder_sizes::SizeService>().0.clone();
        service.update(cx, |service, cx| service.measure_now(cx));
    });
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    assert!(label(&mut cx, "alpha").contains("1.5 MB"), "the one-off command shows the size");
}

#[gpui::test]
fn filter_count_is_announced(cx: &mut TestAppContext) {
    let root = fixture("filter-announce");
    let executor = cx.executor();
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("a");
    cx.simulate_input("l");
    let announced =
        |cx: &VisualTestContext| view.read_with(cx, |w, cx| w.pane().read(cx).filter_announcement().to_string());
    assert_eq!(announced(&cx), "3 of 3 shown", "typing does not queue one announcement per letter");
    executor.advance_clock(std::time::Duration::from_millis(300));
    cx.run_until_parked();
    assert_eq!(announced(&cx), "1 of 3 shown", "the count is announced once typing stops");
}

#[gpui::test]
fn search_count_is_announced(cx: &mut TestAppContext) {
    let root = fixture("search-announce");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert_eq!(search.read_with(&cx, |search, _| search.footer_summary_text()), "1 result");
}

/// The search oracle accepts a finished search, and names a ghost hit and a missed name.
#[gpui::test]
fn search_oracle_checks_hits_against_the_disk(cx: &mut TestAppContext) {
    let root = fixture("search-oracle");
    std::fs::write(root.join("alpha/notes-two.txt"), "x").expect("second hit");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    let check = |cx: &mut VisualTestContext| search.read_with(cx, |search, cx| search.disk_violations(cx, true));
    assert!(search.read_with(&cx, |search, _| search.result_count()) >= 2);
    assert!(check(&mut cx).is_empty(), "a finished search agrees with the disk: {:?}", check(&mut cx));
    // A hit whose file is gone is a ghost.
    std::fs::remove_file(root.join("notes.txt")).expect("remove a hit");
    let found = check(&mut cx);
    assert!(found.iter().any(|v| v.check == "search" && v.detail.contains("not on disk")), "{found:?}");
    // A name the results omit is reported.
    std::fs::write(root.join("beta/notes-three.txt"), "x").expect("new match");
    let found = check(&mut cx);
    assert!(found.iter().any(|v| v.detail.contains("notes-three.txt") && v.detail.contains("omit")), "{found:?}");
}

#[gpui::test]
fn back_closes_search_like_escape(cx: &mut TestAppContext) {
    let root = fixture("search-back");
    let (view, mut cx) = open(cx, &root);
    let location = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.location().clone());
    pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(root.join("alpha"), cx));
    settle(&view, &mut cx);
    let before = location(&cx);
    cx.simulate_keystrokes("cmd-f");
    wait_for_search(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_some()));
    assert!(cx.debug_bounds("back").is_some());
    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "Back closes the search");
    assert_eq!(location(&cx), before, "and stays in the folder the search opened from");
    // The toolbar button does the same.
    cx.simulate_keystrokes("cmd-f");
    wait_for_search(&view, &mut cx);
    let back = cx.debug_bounds("back").expect("back button");
    cx.simulate_click(back.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_none()));
    assert_eq!(location(&cx), before);
    // With no search open Back walks history as before.
    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_ne!(location(&cx), before);
}

/// Closing the first tab leaves a ghost with the sentinel index `usize::MAX`; drawing it
/// added 1 to that index and panicked in debug builds (found by the layout shakeout).
#[gpui::test]
fn closing_the_first_tab_draws_its_ghost(cx: &mut TestAppContext) {
    let root = fixture("first-tab-ghost");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = crow_core::motion::Effective::Full);
    for _ in 0..2 {
        cx.simulate_keystrokes("cmd-t");
        finish_motion(&view, &mut cx);
    }
    for _ in 0..2 {
        cx.simulate_keystrokes("ctrl-shift-tab");
    }
    finish_motion(&view, &mut cx);
    cx.simulate_keystrokes("cmd-w");
    assert!(cx.debug_bounds("tab-ghost").is_some(), "the closing first tab is still drawn while it shrinks");
    finish_motion(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |window, _| window.tab_count()), 2);
}

/// The layout oracle sees the chrome (so it isn't vacuous) and finds nothing wrong
/// across a sweep of window widths, with and without the right sidebar.
#[gpui::test]
fn layout_oracle_holds_across_window_widths(cx: &mut TestAppContext) {
    let root = fixture("layout-oracle");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    for name in ["toolbar", "sidebar", "path-bar", "back", "toolbar-search"] {
        assert!(cx.debug_bounds(name).is_some(), "{name} is drawn, so the oracle has something to check");
    }
    for preview in [false, true] {
        if preview {
            cx.simulate_keystrokes("shift-cmd-p");
        }
        for width in [1600., 1280., 1000., 800., 640., 520.] {
            cx.simulate_resize(size(px(width), px(600.)));
            settle(&view, &mut cx);
            cx.executor().advance_clock(Duration::from_secs(2));
            cx.run_until_parked();
            let found = cx.update(|window, _| crate::fuzz::layout_violations(window));
            assert!(found.is_empty(), "preview={preview} width={width}: {found:?}");
        }
    }
}

/// The layout oracle is not vacuous: bands that overlap, or leave the window, are named.
#[gpui::test]
fn layout_oracle_catches_overlapping_and_escaping_chrome(cx: &mut TestAppContext) {
    use gpui::{IntoElement, ParentElement, Render, Styled, div};
    struct Bad;
    impl Render for Bad {
        fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(div().debug_selector(|| "toolbar".into()).w(px(300.)).h(px(50.)))
                .child(
                    div()
                        .absolute()
                        .top(px(20.))
                        .left(px(0.))
                        .w(px(300.))
                        .h(px(50.))
                        .debug_selector(|| "path-bar".into()),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(200.))
                        .left(px(-120.))
                        .w(px(300.))
                        .h(px(50.))
                        .debug_selector(|| "preview".into()),
                )
        }
    }
    let (_view, cx) = cx.add_window_view(|_, _| Bad);
    cx.simulate_resize(size(px(800.), px(600.)));
    let found = cx.update(|window, _| crate::fuzz::layout_violations(window));
    assert!(found.iter().any(|v| v.detail.contains("toolbar") && v.detail.contains("overlaps path-bar")), "{found:?}");
    assert!(found.iter().any(|v| v.detail.contains("preview") && v.detail.contains("leaves the window")), "{found:?}");
}

/// The sidebar-toggle and Projects oracles name a mismatch.
#[gpui::test]
fn sidebar_oracles_name_a_mismatch(cx: &mut TestAppContext) {
    let root = fixture("sidebar-oracles");
    let (view, mut cx) = open(cx, &root);
    settle(&view, &mut cx);
    assert!(cx.update(|window, _| crate::fuzz::sidebar_toggle_violations(window, false)).is_empty());
    let found = cx.update(|window, _| crate::fuzz::sidebar_toggle_violations(window, true));
    assert!(found.iter().any(|v| v.detail.contains("hidden but drawn")), "{found:?}");
    cx.simulate_keystrokes("ctrl-cmd-s");
    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    assert!(cx.update(|window, _| crate::fuzz::sidebar_toggle_violations(window, true)).is_empty());
    let found = cx.update(|window, _| crate::fuzz::sidebar_toggle_violations(window, false));
    assert!(found.iter().any(|v| v.detail.contains("not on screen")), "{found:?}");
}

#[gpui::test]
fn assembled_layout_matches_boards(cx: &mut TestAppContext) {
    let root = fixture("assembled");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Columns, cx));
    settle(&view, &mut cx);
    assert_eq!(cx.debug_bounds("toolbar").expect("band").size.height, px(52.), "band");
    assert_eq!(cx.debug_bounds("sidebar").expect("sidebar").size.width, px(210.), "sidebar");
    assert_eq!(cx.debug_bounds("path-bar").expect("bottom bar").size.height, px(38.), "bottom bar");
    assert_eq!(cx.debug_bounds("column-0-row-alpha").expect("a column row").size.height, px(24.), "row");
    cx.simulate_keystrokes("/");
    cx.simulate_input("vi");
    assert_eq!(cx.debug_bounds("filter-field").expect("filter field").size.height, px(28.), "filter field");
    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("cmd-f");
    wait_for_search(&view, &mut cx);
    assert_eq!(cx.debug_bounds("search-scope-bar").expect("scope bar").size.height, px(38.), "scope bar");
}

#[gpui::test]
fn same_key_everywhere(cx: &mut TestAppContext) {
    let root = fixture("same-key");
    let (view, mut cx) = open(cx, &root);
    let actions: [(&str, &dyn gpui::Action); 5] = [
        ("ShowSearch", &ShowSearch),
        ("ShowCommandPalette", &ShowCommandPalette),
        ("StartFilter", &StartFilter),
        ("GoToFolder", &GoToFolder),
        ("SearchReveal", &crate::actions::SearchReveal),
    ];
    for vim in [false, true] {
        if vim {
            use_vim(&view, &mut cx);
        }
        for (label, action) in actions {
            let mut seen: Vec<(KeyScope, String)> = Vec::new();
            for scope in [
                KeyScope::Window,
                KeyScope::List,
                KeyScope::Columns,
                KeyScope::Sidebar,
                KeyScope::Filter,
                KeyScope::Search,
                KeyScope::SearchResults,
                KeyScope::Palette,
            ] {
                if let Some(text) = cx.read(|cx| keys::text(action, scope, cx).map(|text| text.to_string())) {
                    seen.push((scope, text));
                }
            }
            assert!(!seen.is_empty(), "{label} has a key");
            let first = seen[0].1.clone();
            for (scope, text) in &seen {
                assert_eq!(*text, first, "{label} shows one key everywhere ({scope:?}, vim: {vim})");
            }
        }
    }
}

#[gpui::test]
fn long_names_stay_in_their_rows(cx: &mut TestAppContext) {
    let root = fixture("long-names");
    for name in [
        format!("{}.txt", "a".repeat(200)),
        "🙂 ملف عربي.txt".to_owned(),
        "Résumé.txt".to_owned(),
        // NFD only (no NFC twin): APFS is normalization-insensitive, so a twin
        // would be the same entry; this name keeps its combining marks.
        "Cafe\u{301}.txt".to_owned(),
    ] {
        std::fs::write(root.join(name), "x").expect("create fixture");
    }
    let mut deep = root.to_path_buf();
    for level in 0..20 {
        deep = deep.join(format!("level-{level}"));
    }
    std::fs::create_dir_all(&deep).expect("create fixture");
    // The names as the listing reports them (the filesystem may normalize).
    let names: Vec<String> = std::fs::read_dir(&root)
        .expect("read fixture")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !matches!(name.as_str(), "alpha" | "beta" | "notes.txt"))
        .collect();
    assert!(names.len() >= 4, "the edge-case names exist: {names:?}");
    for width in [1280., 700.] {
        let (view, mut cx) = open_sized(cx, &root, width, 800.);
        let list = cx.debug_bounds("file-list").expect("list");
        let selector = |text: String| Box::leak(text.into_boxed_str()) as &'static str;
        for name in &names {
            let row = cx.debug_bounds(selector(format!("row-{name}"))).expect("list row");
            assert!(
                row.left() >= list.left() && row.right() <= list.right(),
                "{name:?} stays inside its row at {width}"
            );
            let text = cx.debug_bounds(selector(format!("row-name-{name}"))).expect("list name");
            assert!(
                text.left() >= row.left() && text.right() <= row.right(),
                "{name:?} text stays inside its row at {width}"
            );
        }
        pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Columns, cx));
        settle(&view, &mut cx);
        let strip = cx.debug_bounds("columns").expect("strip");
        for name in &names {
            let row = cx.debug_bounds(selector(format!("column-0-row-{name}"))).expect("column row");
            assert!(
                row.left() >= strip.left() && row.right() <= strip.right(),
                "{name:?} stays inside its column at {width}"
            );
            let text = cx.debug_bounds(selector(format!("column-0-row-name-{name}"))).expect("column name");
            assert!(
                text.left() >= row.left() && text.right() <= row.right(),
                "{name:?} text stays inside its column at {width}"
            );
        }
        // The deep folder as a favorite and in the path bar.
        write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&deep]));
        let sidebar = cx.debug_bounds("sidebar").expect("sidebar");
        let favorite = cx.debug_bounds("sidebar-1").expect("favorite row");
        assert!(favorite.right() <= sidebar.right(), "the favorite stays inside the sidebar at {width}");
        pane(&view, &cx).update(&mut cx, |pane, cx| pane.navigate(deep.clone(), cx));
        settle(&view, &mut cx);
        let bar = cx.debug_bounds("path-bar").expect("bar");
        for i in 0..12 {
            let Some(segment) = cx.debug_bounds(selector(format!("path-segment-{i}"))) else { break };
            assert!(segment.right() <= bar.right(), "path segment {i} stays inside the bar at {width}");
        }
    }
}

#[gpui::test]
fn one_accent_fill_in_column_view(cx: &mut TestAppContext) {
    let root = fixture("one-fill");
    std::fs::create_dir_all(root.join("alpha/inner")).expect("create fixture");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Columns, cx));
    settle(&view, &mut cx);
    let fills =
        |cx: &mut VisualTestContext| cx.update(|window, cx| view.read(cx).pane().read(cx).selection_fills(window, cx));
    assert_eq!(fills(&mut cx), (1, 0), "the pane owns the keys: one accent fill");
    cx.simulate_keystrokes("tab");
    assert_eq!(fills(&mut cx), (0, 1), "with the sidebar focused the pane's fill is inactive");
}

#[gpui::test]
fn column_preview_fills_the_rest(cx: &mut TestAppContext) {
    let root = fixture("preview-fills");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Columns, cx));
    settle(&view, &mut cx);
    // alpha and beta are folders; notes.txt is a file, so no child column follows it.
    cx.simulate_keystrokes("down down");
    settle(&view, &mut cx);
    let strip = cx.debug_bounds("columns").expect("strip");
    let column = cx.debug_bounds("column-0").expect("first column");
    let preview = cx.debug_bounds("preview-column").expect("preview column");
    assert_eq!(preview.size.width, strip.size.width - column.size.width, "the preview takes the rest");
}

#[gpui::test]
fn side_dividers_resize_and_left_width_persists(app: &mut TestAppContext) {
    let root = fixture("side-dividers");
    let (view, mut cx) = open_sized(app, &root, 1280., 800.);
    settle(&view, &mut cx);
    let start = cx.debug_bounds("sidebar-resize").expect("sidebar divider").center();
    let end = start + gpui::point(px(60.), px(0.));
    let modifiers = gpui::Modifiers::default();
    let config = cx.read(|cx| cx.global::<Ui>().config_dir.clone());
    let saved_width = || crow_core::load_settings(&config).expect("read settings").window.sidebar_width;
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(end, Some(gpui::MouseButton::Left), modifiers);
    assert_eq!(cx.debug_bounds("sidebar").unwrap().size.width, px(270.));
    assert_eq!(saved_width(), 210, "dragging only previews the width");
    cx.simulate_mouse_up(end, gpui::MouseButton::Left, modifiers);
    settle(&view, &mut cx);
    assert_eq!(cx.debug_bounds("sidebar").unwrap().size.width, px(270.));
    assert_eq!(saved_width(), 270);
    cx.simulate_keystrokes("left left");
    settle(&view, &mut cx);
    assert_eq!(cx.debug_bounds("sidebar").unwrap().size.width, px(238.));
    assert_eq!(saved_width(), 238, "fast edits save in input order");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(cx.debug_bounds("sidebar").unwrap().size.width, px(210.));
    assert_eq!(saved_width(), 210);

    let start = cx.debug_bounds("preview-resize").expect("preview divider").center();
    let end = start - gpui::point(px(45.), px(0.));
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(end, Some(gpui::MouseButton::Left), modifiers);
    cx.simulate_mouse_up(end, gpui::MouseButton::Left, modifiers);
    settle(&view, &mut cx);
    assert_eq!(cx.debug_bounds("preview").unwrap().size.width, px(345.));
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Columns, cx));
    settle(&view, &mut cx);
    assert_eq!(cx.debug_bounds("preview-column").unwrap().size.width, px(345.));

    let start = cx.debug_bounds("sidebar-resize").expect("sidebar divider").center();
    let end = start + gpui::point(px(180.), px(0.));
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(end, Some(gpui::MouseButton::Left), modifiers);
    cx.simulate_mouse_up(end, gpui::MouseButton::Left, modifiers);
    settle(&view, &mut cx);
    assert_eq!(saved_width(), 390);
    let new_window = cx.update(|_, cx| {
        ui::reload_config(cx);
        super::open(root.join("alpha"), false, None, cx).expect("open another window")
    });
    let new_view = new_window.root(app).expect("root view");
    let mut other = VisualTestContext::from_window(new_window.into(), app);
    settle(&new_view, &mut other);
    assert_eq!(other.debug_bounds("sidebar").unwrap().size.width, px(390.));
    assert_eq!(other.debug_bounds("preview").unwrap().size.width, px(300.));
    app.simulate_window_resize(new_window.into(), size(px(640.), px(500.)));
    settle(&new_view, &mut other);
    assert_eq!(other.debug_bounds("sidebar").unwrap().size.width, px(350.));
    assert_eq!(saved_width(), 390, "clamping to the window does not change the preference");
}

#[gpui::test]
fn side_divider_highlight_follows_hover_or_keyboard_focus(cx: &mut TestAppContext) {
    let root = fixture("side-divider-highlight");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    let highlighted = |cx: &mut VisualTestContext, divider| {
        let bounds = cx.debug_bounds(divider).expect("divider");
        cx.update(|window, cx| {
            let bounds = bounds.scale(window.scale_factor());
            let accent = color(cx.global::<Ui>().theme.role("accent")).opacity(0.25).into();
            window.painted_quads().iter().any(|quad| quad.bounds == bounds && quad.background == accent)
        })
    };
    let modifiers = gpui::Modifiers::default();
    for (divider, dx) in [("sidebar-resize", 60.), ("preview-resize", -45.)] {
        let start = cx.debug_bounds(divider).expect("divider").center();
        let end = start + gpui::point(px(dx), px(0.));
        cx.simulate_mouse_move(start, None, modifiers);
        settle(&view, &mut cx);
        assert!(highlighted(&mut cx, divider), "{divider} highlights on hover");

        cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
        cx.simulate_mouse_move(end, Some(MouseButton::Left), modifiers);
        cx.simulate_mouse_up(end, MouseButton::Left, modifiers);
        cx.simulate_mouse_move(end + gpui::point(px(20.), px(0.)), None, modifiers);
        settle(&view, &mut cx);
        assert!(!highlighted(&mut cx, divider), "{divider} clears when the pointer leaves after release");

        cx.simulate_keystrokes("left");
        settle(&view, &mut cx);
        assert!(highlighted(&mut cx, divider), "{divider} shows keyboard focus");
    }
}

#[gpui::test]
fn git_review_switches_scope_and_closes_from_the_keyboard(cx: &mut TestAppContext) {
    let root = fixture("git-review-keyboard");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    settle(&view, &mut cx);
    view.update_in(&mut cx, |this, window, cx| {
        crate::git::set_enabled_for_test(cx, true);
        this.open_git_review(root.to_path_buf(), window, cx);
    });
    assert!(view.read_with(&cx, |this, _| !this.git_review.as_ref().unwrap().pinned()));
    cx.simulate_keystrokes("tab");
    assert!(view.read_with(&cx, |this, _| this.git_review.as_ref().unwrap().pinned()));
    cx.simulate_keystrokes("escape");
    assert!(view.read_with(&cx, |this, _| this.git_review.is_none()));
}

#[gpui::test]
fn the_column_picker_toggles_list_columns_with_the_keyboard(cx: &mut TestAppContext) {
    let root = fixture("chooser-keys");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    settle(&view, &mut cx);
    let at = cx.debug_bounds("table-header").expect("List header").center();
    let modifiers = gpui::Modifiers::default();
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, modifiers);
    cx.simulate_mouse_up(at, gpui::MouseButton::Right, modifiers);
    assert!(view.read_with(&cx, |this, _| this.column_picker.is_some()));
    let prior = view.read_with(&cx, |this, _| this.column_picker.as_ref().unwrap().columns_for_test().to_vec());
    cx.simulate_keystrokes("space");
    let new = view.read_with(&cx, |this, _| this.column_picker.as_ref().unwrap().columns_for_test().to_vec());
    assert_ne!(new, prior);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |this, _| this.column_picker.is_none()));
    cx.update(|_, cx| {
        let ui = cx.global::<Ui>();
        assert_eq!(ui.views.resolve(&root).columns.0, new);
    });
}

#[gpui::test]
fn column_picker_tabs_to_each_footer_action(cx: &mut TestAppContext) {
    let root = fixture("chooser-footer");
    let (view, mut cx) = open(cx, &root);
    settle(&view, &mut cx);
    let open_picker = |cx: &mut VisualTestContext| {
        view.update_in(cx, |this, window, cx| this.choose_list_columns(&crate::actions::ChooseListColumns, window, cx));
        view.read_with(cx, |this, _| {
            let picker = this.column_picker.as_ref().unwrap();
            (picker.focus.clone(), picker.buttons.clone())
        })
    };

    let (choices, buttons) = open_picker(&mut cx);
    cx.simulate_keystrokes("shift-tab");
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(buttons[2].clone()));
    cx.simulate_keystrokes("tab");
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(choices));
    cx.simulate_keystrokes("down space tab tab");
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(buttons[1].clone()));
    cx.simulate_keystrokes("space");
    assert!(view.read_with(&cx, |this, _| this.column_picker.is_none()));
    let (_, buttons) = open_picker(&mut cx);
    cx.simulate_keystrokes("down space");
    let changed = view.read_with(&cx, |this, _| this.column_picker.as_ref().unwrap().columns_for_test().to_vec());
    cx.simulate_keystrokes("tab");
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(buttons[0].clone()));
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |this, _| this.column_picker.is_none()));
    cx.update(|_, cx| assert_eq!(cx.global::<Ui>().views.resolve(Path::new("/another-folder")).columns.0, changed));
}

#[gpui::test]
fn no_matches_show_the_folder_summary(cx: &mut TestAppContext) {
    let root = fixture("no-match-summary");
    let src = root.join("src");
    std::fs::create_dir_all(&src).expect("create fixture");
    std::fs::write(src.join("a.txt"), "x").expect("create fixture");
    let (view, mut cx) = open_sized(cx, &src, 1280., 800.);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Columns, cx));
    settle(&view, &mut cx);
    cx.simulate_keystrokes("/");
    cx.simulate_input("zzz");
    settle(&view, &mut cx);
    let label = view.read_with(&cx, |w, cx| w.pane().read(cx).preview_label(cx));
    assert_eq!(label.as_deref(), Some("src, Folder, 1 item"), "the strip is never an empty quarter");
}

#[gpui::test]
fn unreadable_folder_summary_has_no_count(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt;
    let root = fixture("locked-summary");
    let locked = root.join("locked");
    std::fs::create_dir_all(&locked).expect("create fixture");
    std::fs::write(locked.join("a.txt"), "x").expect("create fixture");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("lock fixture");
    let (view, mut cx) = open_sized(cx, &locked, 1280., 800.);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Columns, cx));
    settle(&view, &mut cx);
    let label = view.read_with(&cx, |w, cx| w.pane().read(cx).preview_label(cx));
    // The same folder under the cursor, with its child column failing to list.
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.reveal(locked.clone(), cx));
    settle(&view, &mut cx);
    let cursor_label = view.read_with(&cx, |w, cx| w.pane().read(cx).preview_label(cx));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("unlock fixture");
    assert_eq!(label.as_deref(), Some("locked, Folder"), "a folder that can't be listed has no item count");
    assert_eq!(cursor_label.as_deref(), Some("locked, Folder"), "nor when the cursor is on it");
}

#[gpui::test]
fn folder_cursor_shows_summary(cx: &mut TestAppContext) {
    let root = fixture("folder-summary");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Columns, cx));
    settle(&view, &mut cx);
    let label = view.read_with(&cx, |window, cx| window.pane().read(cx).preview_label(cx));
    assert_eq!(label.as_deref(), Some("alpha, Folder, 1 item"));
}

fn open(cx: &mut TestAppContext, dir: &Path) -> (Entity<CrowWindow>, VisualTestContext) {
    open_with(cx, dir, Default::default())
}

/// A window at an explicit size, for layout checks against the boards (1280×800).
fn open_sized(cx: &mut TestAppContext, dir: &Path, width: f32, height: f32) -> (Entity<CrowWindow>, VisualTestContext) {
    let bounds = Bounds::new(point(px(0.), px(0.)), size(px(width), px(height)));
    let options = WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() };
    open_with(cx, dir, options)
}

fn open_with(cx: &mut TestAppContext, dir: &Path, options: WindowOptions) -> (Entity<CrowWindow>, VisualTestContext) {
    open_with_before(cx, dir, options, |_| {})
}

/// `open_with`, with `before` run after the test globals exist and before the
/// window is created (a test that needs a different first-launch state).
fn open_with_before(
    cx: &mut TestAppContext,
    dir: &Path,
    options: WindowOptions,
    before: impl FnOnce(&mut App),
) -> (Entity<CrowWindow>, VisualTestContext) {
    let (view, mut cx) = open_untouched(cx, dir, options, before);
    // A folder opens with nothing selected. Most tests start from the first row,
    // so they get it here; `open_untouched` is the real opening.
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.select_first_for_test(cx));
    settle(&view, &mut cx);
    (view, cx)
}

/// The window as a user finds it: the folder listed, nothing selected.
fn open_untouched(
    cx: &mut TestAppContext,
    dir: &Path,
    options: WindowOptions,
    before: impl FnOnce(&mut App),
) -> (Entity<CrowWindow>, VisualTestContext) {
    let trash =
        dir.parent().unwrap_or(dir).join(format!(".trash-{}", dir.file_name().unwrap_or_default().to_string_lossy()));
    std::fs::create_dir_all(&trash).expect("create test trash");
    cx.update(|cx| {
        crate::ui::init_for_tests(cx);
        crate::operations::init(cx, std::sync::Arc::new(crate::operations::FolderTrash(trash)));
        crate::keymap::install(cx);
        before(cx);
    });
    let dir = dir.to_path_buf();
    let window: WindowHandle<CrowWindow> = cx
        .update(|cx| cx.open_window(options, |window, cx| cx.new(|cx| CrowWindow::new(dir, false, None, window, cx))))
        .expect("open window");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    let view = window.root(&mut cx).expect("root view");
    settle(&view, &mut cx);
    (view, cx)
}

/// Folders load on real threads; wait until every tab has finished.
/// Let a motion (a sliding column, a fading sheet) run out, so geometry assertions see
/// the end state. Steps the motion clock; nothing sleeps.
fn finish_motion(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) {
    step_motion(view, cx, crow_core::motion::ms::PANE_SLIDE + 40);
}

/// Move the motion clock (`crate::clock`, the test executor's clock) forward `ms` and
/// redraw, so a test samples an animation at an exact point instead of sleeping.
fn step_motion(view: &Entity<CrowWindow>, cx: &mut VisualTestContext, ms: u64) {
    cx.executor().advance_clock(std::time::Duration::from_millis(ms));
    view.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
}

fn settle(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) {
    for _ in 0..400 {
        // Operation events arrive through a 16 ms poll; the test clock must move
        // for that timer to fire.
        cx.executor().advance_clock(std::time::Duration::from_millis(20));
        cx.run_until_parked();
        let busy = view.read_with(cx, |w, cx| {
            w.tabs.iter().any(|(_, pane)| pane.read(cx).is_settling(cx)) || cx.global::<Operations>().is_settling()
        });
        if !busy {
            cx.run_until_parked();
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("folders never finished loading");
}

/// Wait until the palette's background listing of the current folder is in.
fn wait_for_palette_files(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) {
    for _ in 0..400 {
        cx.run_until_parked();
        let loaded = view.read_with(cx, |w, _| w.palette.as_ref().is_some_and(|palette| palette.here_dir.is_some()));
        if loaded {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the palette never listed the current folder");
}

/// Wait until the palette is not waiting on a background parent listing.
fn settle_palette(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) {
    for _ in 0..400 {
        cx.run_until_parked();
        let loading = view.read_with(cx, |w, _| {
            w.palette.as_ref().is_some_and(|palette| {
                palette.listing.rows.iter().any(|row| matches!(row, Row::Status(text) if text.as_ref() == "Loading…"))
            })
        });
        if !loading {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the palette never finished listing");
}

fn pane(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> Entity<Pane> {
    view.read_with(cx, |w, _| w.pane().clone())
}

fn selected(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> Option<String> {
    pane(view, cx).read_with(cx, |p, cx| p.cursor_entry(cx).map(|e| e.name))
}

fn dir(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> PathBuf {
    pane(view, cx).read_with(cx, |p, cx| p.current_dir(cx))
}

/// Whether the menu item for `action` would be enabled with the current focus.
fn action_available(action: &dyn gpui::Action, cx: &mut VisualTestContext) -> bool {
    let window = cx.update(|_, cx| cx.windows()[0]);
    cx.update_window(window, |_, window, cx| window.is_action_available(action, cx)).expect("check action")
}

/// The visible list rows as (name, indent depth).
fn rows(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> Vec<(String, usize)> {
    pane(view, cx).read_with(cx, |p, cx| p.rows(cx))
}

fn config_dir(cx: &VisualTestContext) -> PathBuf {
    cx.read(|cx| cx.global::<Ui>().config_dir.clone())
}

/// The escaping effects recorded since the last call, clearing them.
fn effect_calls(cx: &mut VisualTestContext) -> Vec<crate::effects::Call> {
    cx.update(|_, cx| crate::effects::recording(cx).expect("tests install recording effects").take_calls())
}

fn violations(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) -> Vec<crate::fuzz::Violation> {
    cx.update(|window, cx| view.read(cx).check_invariants(window, cx, false, None))
}

fn deep_violations(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) -> Vec<crate::fuzz::Violation> {
    cx.update(|window, cx| view.read(cx).check_invariants(window, cx, true, None))
}

#[gpui::test]
fn invariants_hold_after_open(cx: &mut TestAppContext) {
    let root = fixture("fuzz-invariants");
    let (view, mut cx) = open(cx, &root);
    let found = deep_violations(&view, &mut cx);
    assert!(found.is_empty(), "{found:?}");
}

#[gpui::test]
fn cursor_past_the_listing_fires(cx: &mut TestAppContext) {
    let root = fixture("fuzz-cursor");
    let (view, mut cx) = open(cx, &root);
    let pane = pane(&view, &cx);
    let folder = pane.read_with(&cx, |pane, _| pane.test_folder());
    folder.update(&mut cx, |folder, _| folder.set_cursor_ix_for_test(Some(999)));
    let found = violations(&view, &mut cx);
    assert!(found.iter().any(|violation| violation.check == "cursor"), "{found:?}");
}

#[gpui::test]
fn cursor_without_its_selection_fires(cx: &mut TestAppContext) {
    let root = fixture("fuzz-cursor-selection");
    let (view, mut cx) = open(cx, &root);
    let pane = pane(&view, &cx);
    let folder = pane.read_with(&cx, |pane, _| pane.test_folder());
    // Open selects row 0; move the cursor alone, as a highlight that skipped it would.
    folder.update(&mut cx, |folder, _| folder.set_cursor_ix_for_test(Some(1)));
    let found = violations(&view, &mut cx);
    assert!(found.iter().any(|violation| violation.check == "cursor"), "{found:?}");
}

#[gpui::test]
fn selection_outside_the_listing_fires(cx: &mut TestAppContext) {
    let root = fixture("fuzz-selection");
    let (view, mut cx) = open(cx, &root);
    let pane = pane(&view, &cx);
    let folder = pane.read_with(&cx, |pane, _| pane.test_folder());
    folder.update(&mut cx, |folder, _| folder.select_path_for_test(root.join("ghost.txt")));
    let found = violations(&view, &mut cx);
    assert!(found.iter().any(|violation| violation.check == "selection"), "{found:?}");
}

#[gpui::test]
fn inline_child_selection_is_in_the_listing(cx: &mut TestAppContext) {
    let root = fixture("fuzz-inline-selection");
    let (view, mut cx) = open(cx, &root);
    // Right expands alpha inline; down selects its child row.
    cx.simulate_keystrokes("right down");
    let found = violations(&view, &mut cx);
    assert!(found.is_empty(), "{found:?}");
}

#[gpui::test]
fn listing_mismatch_fires(cx: &mut TestAppContext) {
    let root = fixture("fuzz-listing");
    let (view, mut cx) = open(cx, &root);
    let pane = pane(&view, &cx);
    let folder = pane.read_with(&cx, |pane, _| pane.test_folder());
    folder.update(&mut cx, |folder, cx| folder.drop_entry_for_test("notes.txt", cx));
    let found = deep_violations(&view, &mut cx);
    assert!(found.iter().any(|violation| violation.check == "listing"), "{found:?}");
}

#[gpui::test]
fn focus_outside_the_surface_fires(cx: &mut TestAppContext) {
    let root = fixture("fuzz-focus");
    let (view, mut cx) = open(cx, &root);
    let stray = cx.update(|_, cx| cx.focus_handle());
    let found = cx.update(|window, cx| {
        window.focus(&stray, cx);
        view.read(cx).check_invariants(window, cx, false, None)
    });
    assert!(found.iter().any(|violation| violation.check == "focus"), "{found:?}");
}

#[gpui::test]
fn focus_left_in_a_hidden_sidebar_fires(cx: &mut TestAppContext) {
    let root = fixture("fuzz-hidden-sidebar-focus");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    let in_sidebar =
        cx.update(|window, cx| view.read(cx).sidebar.read(cx).focus_handle(cx).contains_focused(window, cx));
    assert!(in_sidebar, "Tab moved focus into the sidebar");
    // Hide it without the focus move the toggle does, then let the slide end.
    let found = cx.update(|window, cx| {
        cx.global_mut::<Ui>().sidebar_hidden = true;
        view.read(cx).check_invariants(window, cx, false, None)
    });
    assert!(found.iter().any(|violation| violation.check == "focus"), "{found:?}");
}

/// H4 #8: ⌘N's second window must not fire the focus invariant.
#[gpui::test]
fn a_second_window_keeps_the_focus_invariant(cx: &mut TestAppContext) {
    let root = fixture("fuzz-inactive-focus");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-n");
    cx.run_until_parked();
    let found = check_all_windows(&mut cx, false, None);
    let windows = cx.update(|_, cx| cx.windows().len());
    assert_eq!(windows, 2, "cmd-n opened a second window");
    assert!(found.is_empty(), "windows={windows} {found:?}");
    drop(view);
}

/// H4 #20: the live run checks every browser window, and a window that is not
/// key may have no focused element (the Settings window or a second browser
/// window is key). The test fuzzer still requires focus.
#[gpui::test]
fn closing_one_window_releases_its_plugin_surfaces(cx: &mut TestAppContext) {
    let root = fixture("window-teardown-surfaces");
    let (first, mut cx) = open(cx, &root);
    let first_surfaces = cx.update(|_, cx| {
        let sidebar = first.read(cx).sidebar.clone();
        let info = first.read(cx).info.clone();
        let info_surface = info.read(cx).plugin_surface_for_test();
        let sidebar_surface = crate::plugins::new_surface();
        sidebar.update(cx, |sidebar, _| sidebar.add_surface_for_test("teardown", sidebar_surface));
        let plugin_surfaces = &mut cx.global_mut::<crate::plugins::Plugins>().surfaces;
        plugin_surfaces.track_surface_for_test(sidebar_surface);
        plugin_surfaces.track_surface_for_test(info_surface);
        (sidebar_surface, info_surface)
    });
    cx.simulate_keystrokes("cmd-n");
    cx.run_until_parked();
    let handles = cx.update(|_, cx| cx.windows());
    let second = handles
        .into_iter()
        .filter_map(|handle| handle.downcast::<CrowWindow>())
        .next_back()
        .expect("the second window");
    let (second_sidebar, second_info) = second
        .update(&mut cx.cx, |view, _, _| (view.sidebar.clone(), view.info.clone()))
        .expect("the second window view");
    let info_surface = second_info.read_with(&cx, |info, _| info.plugin_surface_for_test());
    let sidebar_surface = crate::plugins::new_surface();
    second_sidebar.update(&mut cx, |sidebar, _| sidebar.add_surface_for_test("teardown", sidebar_surface));
    cx.update(|_, cx| {
        let plugin_surfaces = &mut cx.global_mut::<crate::plugins::Plugins>().surfaces;
        plugin_surfaces.track_surface_for_test(sidebar_surface);
        plugin_surfaces.track_surface_for_test(info_surface);
    });
    let second_surfaces = (sidebar_surface, info_surface);
    second.update(&mut cx.cx, |_, window, _| window.remove_window()).expect("close the second window");
    cx.run_until_parked();
    cx.update(|_, cx| {
        let surfaces = &cx.global::<crate::plugins::Plugins>().surfaces;
        assert!(!surfaces.has_tracked_surface_for_test(second_surfaces.0));
        assert!(!surfaces.has_tracked_surface_for_test(second_surfaces.1));
        assert!(surfaces.has_tracked_surface_for_test(first_surfaces.0));
        assert!(surfaces.has_tracked_surface_for_test(first_surfaces.1));
    });
}

#[gpui::test]
fn inactive_windows_may_have_no_focus(cx: &mut TestAppContext) {
    let root = fixture("fuzz-inactive-focus-blur");
    let (view, mut cx) = open(cx, &root);
    let (inactive, required) = cx.update(|window, cx| {
        window.blur(cx);
        assert!(window.focused(cx).is_none(), "the window has no focus");
        let view = view.read(cx);
        (
            view.check_invariants_with_focus(window, cx, false, None, false),
            view.check_invariants_with_focus(window, cx, false, None, true),
        )
    });
    assert!(!inactive.iter().any(|violation| violation.check == "focus"), "{inactive:?}");
    assert!(required.iter().any(|violation| violation.check == "focus"), "{required:?}");

    // GPUI keeps a deactivated window's focus handle; an inactive window may
    // still name a surface that is no longer allowed. Only the active window's
    // focus is checked.
    let (inactive, required) = cx.update(|window, cx| {
        let stray = cx.focus_handle();
        window.focus(&stray, cx);
        assert!(window.focused(cx).is_some(), "the window has a stray focus");
        let view = view.read(cx);
        (
            view.check_invariants_with_focus(window, cx, false, None, false),
            view.check_invariants_with_focus(window, cx, false, None, true),
        )
    });
    assert!(!inactive.iter().any(|violation| violation.check == "focus"), "{inactive:?}");
    assert!(required.iter().any(|violation| violation.check == "focus"), "{required:?}");
}

#[gpui::test]
fn filter_and_rename_keep_focus_in_the_pane(cx: &mut TestAppContext) {
    use crate::fuzz::Step;
    let tree = fuzz_tree("fuzz-filter-rename", 40);
    let found = replay(
        cx,
        &tree,
        40,
        crate::script![
            Step::Keys("/".into()),
            Step::Keys("enter".into()),
            Step::Keys("cmd-shift-n".into()),
            Step::Settle
        ],
    );
    assert!(found.is_empty(), "{found:?}");
}

#[gpui::test]
fn focus_outside_an_open_overlay_fires(cx: &mut TestAppContext) {
    let root = fixture("fuzz-overlay-focus");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    let pane_focus = pane(&view, &cx).read_with(&cx, |pane, _| pane.focus_handle().clone());
    let found = cx.update(|window, cx| {
        window.focus(&pane_focus, cx);
        view.read(cx).check_invariants(window, cx, false, None)
    });
    assert!(found.iter().any(|violation| violation.check == "focus"), "{found:?}");
}

/// Replace a config file and reload, as the file watcher would.
fn write_config(view: &Entity<CrowWindow>, cx: &mut VisualTestContext, name: &str, text: &str) {
    let dir = config_dir(cx);
    std::fs::create_dir_all(&dir).expect("config dir");
    std::fs::write(dir.join(name), text).expect("write config");
    cx.update(|_, cx| crate::ui::reload_config(cx));
    settle(view, cx);
}

#[gpui::test]
fn icon_packs_follow_settings_and_view_layers_without_re_reading(cx: &mut TestAppContext) {
    const GLYPH: &str =
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 4h16v16H4z"/></svg>"#;
    let root = fixture("icon-packs-window");
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"x\"\n").expect("fixture");
    std::fs::create_dir(root.join("src")).expect("fixture");
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), |cx| {
        let config = cx.global::<Ui>().config_dir.clone();
        let home = cx.global::<Ui>().home.clone();
        let pack = config.join("icon-packs/sample");
        std::fs::create_dir_all(&pack).expect("pack dir");
        std::fs::write(
            pack.join("pack.toml"),
            r#"
api = 1
name = "Sample"
[file_name]
"Cargo.toml" = { icon = "cargo.svg", color = "accent" }
[folder_name]
"src" = { icon = "src.svg", color = "base0D" }
"#,
        )
        .expect("pack");
        std::fs::write(pack.join("cargo.svg"), GLYPH).expect("glyph");
        std::fs::write(pack.join("src.svg"), GLYPH).expect("glyph");
        std::fs::write(config.join("settings.toml"), "icon_pack = \"sample\"\n").expect("settings");
        crate::ui::reload_config(cx);
        let snapshot = crate::icon_packs::load_catalog(&config, &home).expect("catalog");
        cx.global_mut::<crate::icon_packs::IconPacks>().install_for_tests(snapshot);
    });
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("pack-glyph").is_some(), "the pack's glyph draws in the list");

    // The snapshot owns the bytes: deleting the pack cannot change this frame.
    std::fs::remove_dir_all(config_dir(&cx).join("icon-packs/sample")).expect("remove pack");
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("pack-glyph").is_some(), "no render-time file read");

    // An explicit native layer wins over settings.toml.
    write_config(&view, &mut cx, "views.toml", "[defaults]\nicon_source = \"native\"\n");
    assert!(cx.debug_bounds("pack-glyph").is_none(), "native at the defaults layer wins");

    // A rule for this folder selects the pack again; the folder layer inherits it.
    let views = format!(
        "[defaults]\nicon_source = \"native\"\n[[rule]]\npath = \"{}\"\nicon_source = \"sample\"\n",
        root.display()
    );
    write_config(&view, &mut cx, "views.toml", &views);
    assert!(cx.debug_bounds("pack-glyph").is_some(), "the folder's rule selects the pack");

    // Native in settings.toml draws Finder's icons even while the pack is installed.
    write_config(&view, &mut cx, "views.toml", "[defaults]\n");
    cx.update(|_, cx| {
        cx.global_mut::<Ui>().settings.icon_pack = "native".into();
        cx.refresh_windows();
    });
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("pack-glyph").is_none(), "native in settings.toml wins");

    // A missing configured pack falls back to native and keeps the setting.
    cx.update(|_, cx| {
        cx.global_mut::<Ui>().settings.icon_pack = "missing".into();
        cx.refresh_windows();
    });
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("pack-glyph").is_none(), "a missing pack uses native icons");
    cx.update(|_, cx| {
        let ui = cx.global::<Ui>();
        assert_eq!(ui.settings.icon_pack, "missing", "the configured id is kept");
    });

    // A plugin-declared pack uses the same resolver and falls back when it goes.
    let plugin_pack = std::sync::Arc::from(
        b"api = 1\n[file_name]\n\"Cargo.toml\" = { icon = \"cargo.svg\", color = \"base0E\" }\n".as_slice(),
    );
    let mut assets = std::collections::HashMap::new();
    assets.insert("cargo.svg".to_owned(), std::sync::Arc::from(GLYPH.as_bytes()));
    let plugin = crate::icon_packs::TestPluginPack { key: "example.pack.theme".into(), pack: plugin_pack, assets };
    cx.update(|_, cx| {
        let config = cx.global::<Ui>().config_dir.clone();
        let home = cx.global::<Ui>().home.clone();
        let snapshot = crate::icon_packs::load_catalog_with(&config, &home, &[plugin]).expect("plugin catalog");
        cx.global_mut::<crate::icon_packs::IconPacks>().install_for_tests(snapshot);
        cx.global_mut::<Ui>().settings.icon_pack = "example.pack.theme".into();
        cx.refresh_windows();
    });
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("pack-glyph").is_some(), "a plugin-declared pack draws");

    cx.update(|_, cx| {
        let config = cx.global::<Ui>().config_dir.clone();
        let home = cx.global::<Ui>().home.clone();
        let empty = crate::icon_packs::load_catalog_with(&config, &home, &[] as &[crate::icon_packs::TestPluginPack])
            .expect("empty catalog");
        cx.global_mut::<crate::icon_packs::IconPacks>().install_for_tests(empty);
        cx.refresh_windows();
    });
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("pack-glyph").is_none(), "removing the plugin pack restores native icons");
    cx.update(|_, cx| {
        assert_eq!(cx.global::<Ui>().settings.icon_pack, "example.pack.theme", "the choice is kept");
    });
}

/// Wait until the icon loader publishes an error, and return its text.
fn wait_for_icon_error(cx: &mut VisualTestContext) -> Option<String> {
    for _ in 0..400 {
        cx.run_until_parked();
        if let Some(error) = cx.read(|cx| {
            cx.try_global::<crate::icon_packs::IconPacks>()
                .and_then(|packs| packs.error().map(|error| error.to_string()))
        }) {
            return Some(error);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

/// Wait until a reload succeeds and the error state is clear.
fn wait_for_icon_success(cx: &mut VisualTestContext) {
    for _ in 0..400 {
        cx.run_until_parked();
        let error = cx.read(|cx| {
            cx.try_global::<crate::icon_packs::IconPacks>()
                .and_then(|packs| packs.error().map(|error| error.to_string()))
        });
        if error.is_none() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("the fixed icon pack never loaded");
}

#[gpui::test]
fn fixing_an_icon_pack_clears_its_sticky_status_error(cx: &mut TestAppContext) {
    const GLYPH: &str =
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 4h16v16H4z"/></svg>"#;
    let root = fixture("icon-pack-error-clears");
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), |cx| {
        let config = cx.global::<Ui>().config_dir.clone();
        let pack = config.join("icon-packs/sample");
        std::fs::create_dir_all(&pack).expect("pack dir");
        std::fs::write(pack.join("pack.toml"), "api = 1\n[generic]\nfile = { icon = \"x.svg\", color = \"nope\" }")
            .expect("broken pack");
        std::fs::write(config.join("settings.toml"), "icon_pack = \"sample\"\n").expect("settings");
        crate::ui::reload_config(cx);
        crate::icon_packs::reload(cx);
    });
    let error = wait_for_icon_error(&mut cx).expect("the broken pack reports");
    let message = cx.read(|cx| cx.global::<crate::operations::Operations>().message.clone());
    assert!(message.as_ref().is_some_and(|(text, is_error)| *is_error && text.as_ref() == error), "{message:?}");

    let pack = config_dir(&cx).join("icon-packs/sample");
    std::fs::write(pack.join("x.svg"), GLYPH).expect("glyph");
    std::fs::write(pack.join("pack.toml"), "api = 1\n[generic]\nfile = { icon = \"x.svg\" }").expect("fixed pack");
    cx.update(|_, cx| crate::icon_packs::reload(cx));
    wait_for_icon_success(&mut cx);
    settle(&view, &mut cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("pack-glyph").is_some(), "the fixed pack draws");
    assert!(
        cx.read(|cx| cx.global::<crate::operations::Operations>().message.is_none()),
        "a successful reload drops the error it put in the status line"
    );
}

fn favorites_toml(paths: &[&Path]) -> String {
    let items: String = paths.iter().map(|p| format!("  {{ path = \"{}\" }},\n", p.display())).collect();
    format!("[[group]]\nname = \"Favorites\"\nitems = [\n{items}]\n[recent]\nshow = false\n")
}

fn sidebar_paths(cx: &VisualTestContext) -> Vec<PathBuf> {
    cx.read(Sidebar::paths)
}

/// What each selectable sidebar row shows, as the window renders it.
fn sidebar_looks(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) -> Vec<crate::sidebar::RowLook> {
    let sidebar = view.read_with(cx, |w, _| w.sidebar.clone());
    cx.update(|window, cx| sidebar.read_with(cx, |s, cx| s.looks_for_test(window, cx)))
}

/// The sidebar's looks without the first group's title, so tests index their favorites from 0.
fn row_looks(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) -> Vec<crate::sidebar::RowLook> {
    let mut looks = sidebar_looks(view, cx);
    assert_eq!(looks.first().map(|look| look.spoken.as_str()), Some("Favorites section, expanded"));
    looks.remove(0);
    looks
}

/// Right-click sidebar row `i`, then pick the line running `id` (`None`: dismiss).
fn sidebar_menu_choose(view: &Entity<CrowWindow>, cx: &mut VisualTestContext, i: usize, id: Option<CommandId>) {
    let at = cx.debug_bounds(Box::leak(format!("sidebar-{i}").into_boxed_str())).expect("row on screen").center();
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
    cx.simulate_mouse_up(at, gpui::MouseButton::Right, gpui::Modifiers::default());
    let sidebar = view.read_with(cx, |w, _| w.sidebar.clone());
    let (row, kind) = sidebar.read_with(cx, |s, _| s.menu()).expect("a sidebar menu is open");
    assert_eq!(row, i, "the menu is about the clicked row");
    let ix = id.map(|id| {
        crate::context_menu::sidebar_slots(kind)
            .iter()
            .position(|slot| slot.is_some_and(|(slot_id, _)| slot_id == id))
            .expect("in the menu")
    });
    sidebar.update_in(cx, |s, window, cx| s.choose_menu_item(ix, window, cx));
    cx.run_until_parked();
    assert!(sidebar.read_with(cx, |s, _| s.menu().is_none()), "the menu closed");
}

#[gpui::test]
fn sidebar_context_menu_acts_on_the_clicked_favorite(cx: &mut TestAppContext) {
    use crate::context_menu::SidebarMenuKind;
    let root = fixture("sidebar-menu");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));

    // Dismissed: nothing changes, the window stays where it was.
    sidebar_menu_choose(&view, &mut cx, 2, None);
    assert_eq!(dir(&view, &cx), root);
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());

    sidebar_menu_choose(&view, &mut cx, 2, Some(CommandId::MoveFavoriteUp));
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [root.join("beta"), root.join("alpha")], "beta moved up");

    sidebar_menu_choose(&view, &mut cx, 2, Some(CommandId::NewTab));
    settle(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |w, _| w.tabs.len()), 2, "Open in New Tab opens a tab");
    assert_eq!(dir(&view, &cx), root.join("alpha"), "on the clicked folder");

    sidebar_menu_choose(&view, &mut cx, 1, Some(CommandId::CopyPath));
    let copied = cx.read(|cx| crate::effects::recording(cx).and_then(|recorder| recorder.text()));
    assert_eq!(copied.as_deref(), Some(root.join("beta").to_string_lossy().as_ref()));

    sidebar_menu_choose(&view, &mut cx, 1, Some(CommandId::Open));
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"));

    sidebar_menu_choose(&view, &mut cx, 1, Some(CommandId::RemoveFromSidebar));
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [root.join("alpha")], "beta left the sidebar");
    assert!(root.join("beta").is_dir(), "the folder itself stays");

    // Ctrl-click opens the same menu.
    let at = cx.debug_bounds("sidebar-1").expect("row on screen").center();
    cx.simulate_click(at, gpui::Modifiers::control());
    let menu = sidebar.read_with(&cx, |s, _| s.menu());
    assert_eq!(menu, Some((1, SidebarMenuKind::Favorite)));
    assert_eq!(dir(&view, &cx), root.join("beta"), "Ctrl-click does not open the folder");
}

#[gpui::test]
fn sidebar_menu_keeps_its_row_through_a_refresh(cx: &mut TestAppContext) {
    let root = fixture("sidebar-menu-stable");
    std::fs::create_dir_all(root.join("gamma")).expect("gamma");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));
    let at = cx.debug_bounds("sidebar-2").expect("beta row").center();
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
    cx.simulate_mouse_up(at, gpui::MouseButton::Right, gpui::Modifiers::default());
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let (_, kind) = sidebar.read_with(&cx, |sidebar, _| sidebar.menu()).expect("the menu opened");

    // A refresh inserts a row before the menu's row. The menu must still act
    // on beta, not on whatever now sits at the old display index.
    write_config(
        &view,
        &mut cx,
        "sidebar.toml",
        &favorites_toml(&[&root.join("gamma"), &root.join("alpha"), &root.join("beta")]),
    );
    settle(&view, &mut cx);
    let ix = crate::context_menu::sidebar_slots(kind)
        .iter()
        .position(|slot| slot.is_some_and(|(id, _)| id == CommandId::Open))
        .expect("Open in the menu");
    sidebar.update_in(&mut cx, |sidebar, window, cx| sidebar.choose_menu_item(Some(ix), window, cx));
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"), "the menu followed its original row");
}

#[gpui::test]
fn sidebar_context_menu_adds_a_recent_folder(cx: &mut TestAppContext) {
    use crate::context_menu::SidebarMenuKind;
    let root = fixture("sidebar-menu-recent");
    let (view, mut cx) = open(cx, &root);
    write_config(
        &view,
        &mut cx,
        "sidebar.toml",
        &favorites_toml(&[&root.join("alpha")]).replace("show = false", "show = true"),
    );
    pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(root.join("beta"), cx));
    settle(&view, &mut cx);
    let mut recent = None;
    for _ in 0..400 {
        cx.run_until_parked();
        recent = sidebar_paths(&cx).iter().position(|p| *p == root.join("beta"));
        if recent.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    recent.expect("beta is in Recent");
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let recent = sidebar
        .read_with(&cx, |sidebar, cx| sidebar.index_of_path(&root.join("beta"), cx))
        .expect("beta is a selectable row");
    let at = cx.debug_bounds(Box::leak(format!("sidebar-{recent}").into_boxed_str())).expect("row").center();
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
    assert_eq!(sidebar.read_with(&cx, |s, _| s.menu()), Some((recent, SidebarMenuKind::Recent)));
    sidebar.update_in(&mut cx, |s, window, cx| s.choose_menu_item(None, window, cx));

    sidebar_menu_choose(&view, &mut cx, recent, Some(CommandId::AddToSidebar));
    settle(&view, &mut cx);
    let text = std::fs::read_to_string(config_dir(&cx).join("sidebar.toml")).expect("sidebar.toml");
    assert!(text.contains(&root.join("beta").display().to_string()), "beta is a favorite now: {text}");
}

#[gpui::test]
fn add_to_sidebar_adds_only_the_selected_folders(cx: &mut TestAppContext) {
    let root = fixture("add-sidebar-mixed");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-a ctrl-cmd-t");
    settle(&view, &mut cx);
    let paths = sidebar_paths(&cx);
    assert!(paths.contains(&root.join("alpha")), "the selected folder is added: {paths:?}");
    assert!(paths.contains(&root.join("beta")), "…and the other one");
    assert!(!paths.contains(&root.join("notes.txt")), "a selected file is not a sidebar row: {paths:?}");
    let text = std::fs::read_to_string(config_dir(&cx).join("sidebar.toml")).expect("sidebar.toml");
    for name in ["alpha", "beta"] {
        assert!(text.contains(&root.join(name).display().to_string()), "{name} is written: {text}");
    }
    assert!(!text.contains(&root.join("notes.txt").display().to_string()), "the file is not written: {text}");
}

#[gpui::test]
fn sidebar_looks_follow_rows(cx: &mut TestAppContext) {
    let root = fixture("looks");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));
    let looks = row_looks(&view, &mut cx);
    let labels: Vec<&str> = looks.iter().map(|look| look.label.as_str()).collect();
    assert_eq!(labels, ["alpha", "beta"]);
    assert!(!looks.is_empty(), "the sidebar draws rows");
    assert!(looks.iter().all(|look| look.spoken == look.label), "no hint or mark yet: {looks:?}");
}

#[gpui::test]
fn sidebar_twins_get_their_parent_in_label_and_aria(cx: &mut TestAppContext) {
    let root = fixture("twins");
    std::fs::create_dir_all(root.join("one/git")).expect("create fixture");
    std::fs::create_dir_all(root.join("two/git")).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("one/git"), &root.join("two/git")]));
    let looks = row_looks(&view, &mut cx);
    let hints: Vec<Option<&str>> = looks.iter().map(|look| look.hint.as_deref()).collect();
    assert_eq!(hints, [Some("one"), Some("two")]);
    assert_eq!(looks[0].spoken, "git, in one");
    assert_eq!(looks[1].spoken, "git, in two");
}

#[gpui::test]
fn sidebar_twins_span_favorites_and_recent(cx: &mut TestAppContext) {
    let root = fixture("twins-recent");
    std::fs::create_dir_all(root.join("one/git")).expect("create fixture");
    std::fs::create_dir_all(root.join("two/git")).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    write_config(
        &view,
        &mut cx,
        "sidebar.toml",
        &favorites_toml(&[&root.join("one/git")]).replace("show = false", "show = true"),
    );
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.navigate(root.join("two/git"), cx));
    settle(&view, &mut cx);
    let looks = row_looks(&view, &mut cx);
    let git: Vec<&crate::sidebar::RowLook> = looks.iter().filter(|look| look.label == "git").collect();
    assert_eq!(git.len(), 2, "one favorite, one recent: {looks:?}");
    assert_eq!(git[0].hint.as_deref(), Some("one"));
    assert_eq!(git[1].hint.as_deref(), Some("two"));
}

#[gpui::test]
fn sidebar_twins_walk_up(cx: &mut TestAppContext) {
    let root = fixture("twins-walk");
    std::fs::create_dir_all(root.join("x/a/git")).expect("create fixture");
    std::fs::create_dir_all(root.join("y/a/git")).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("x/a/git"), &root.join("y/a/git")]));
    let looks = row_looks(&view, &mut cx);
    let hints: Vec<Option<&str>> = looks.iter().map(|look| look.hint.as_deref()).collect();
    assert_eq!(hints, [Some("x"), Some("y")]);
}

#[gpui::test]
fn sidebar_twin_in_home_shows_a_tilde(cx: &mut TestAppContext) {
    let root = fixture("twins-home");
    std::fs::create_dir_all(root.join("git")).expect("create fixture");
    std::fs::create_dir_all(root.join("other/git")).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<Ui>().home = root.to_path_buf());
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("git"), &root.join("other/git")]));
    let looks = row_looks(&view, &mut cx);
    assert_eq!(looks[0].hint.as_deref(), Some("~"));
    assert_eq!(looks[1].hint.as_deref(), Some("other"));
    assert_eq!(looks[0].spoken, format!("git, in {}", root.file_name().unwrap().to_string_lossy()));
}

#[gpui::test]
fn sidebar_click_shows_fill_before_window_confirms_navigation(cx: &mut TestAppContext) {
    let root = fixture("pending-sidebar-click");
    let (view, mut browser) = open(cx, &root.join("alpha"));
    write_config(&view, &mut browser, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));

    // Render the sidebar on its own so the click emits navigation but the
    // browser cannot confirm it before we inspect the first frame.
    let window = cx
        .update(|cx| {
            cx.open_window(WindowOptions::default(), |window, cx| {
                cx.new(|cx| {
                    let mut sidebar = Sidebar::new(cx);
                    sidebar.set_current(root.join("alpha"), cx);
                    window.focus(&sidebar.focus_handle(cx), cx);
                    sidebar
                })
            })
        })
        .expect("sidebar window");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    let sidebar = window.root(&mut cx).expect("sidebar");
    cx.run_until_parked();
    let beta = cx.debug_bounds("sidebar-2").expect("beta row");
    cx.simulate_mouse_down(beta.center(), gpui::MouseButton::Left, Default::default());
    cx.simulate_mouse_up(beta.center(), gpui::MouseButton::Left, Default::default());
    cx.run_until_parked();
    let looks = cx.update(|window, cx| sidebar.read(cx).looks_for_test(window, cx));
    assert!(looks[2].current && !looks[1].current);
    assert!(!looks.is_empty(), "the sidebar draws rows");
    assert!(looks.iter().all(|look| !look.ring));

    cx.simulate_keystrokes("up");
    let looks = cx.update(|window, cx| sidebar.read(cx).looks_for_test(window, cx));
    assert!(looks[1].ring, "up shows the keyboard cursor");
}

#[gpui::test]
fn sidebar_failed_click_restores_fill_and_keeps_the_error(cx: &mut TestAppContext) {
    let root = fixture("failed-sidebar-click");
    let alpha = root.join("alpha");
    let missing = root.join("missing");
    let (view, mut cx) = open(cx, &alpha);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&alpha, &missing]));
    let target = cx.debug_bounds("sidebar-2").expect("missing favorite");
    cx.simulate_mouse_down(target.center(), gpui::MouseButton::Left, Default::default());
    cx.simulate_mouse_up(target.center(), gpui::MouseButton::Left, Default::default());
    settle(&view, &mut cx);

    let listing = pane(&view, &cx).read_with(&cx, |p, _| p.focused_folder_for_test());
    listing.read_with(&cx, |listing, _| {
        assert_eq!(listing.dir(), missing);
        assert!(listing.error().is_some());
    });
    let looks = row_looks(&view, &mut cx);
    assert!(looks[0].current && !looks[1].current);
    assert!(!looks.is_empty(), "the sidebar draws rows");
    assert!(looks.iter().all(|look| !look.ring));
}

#[gpui::test]
fn sidebar_cursor_is_a_ring_and_only_the_current_folder_is_filled(cx: &mut TestAppContext) {
    let root = fixture("ring");
    let (view, mut cx) = open(cx, &root.join("alpha"));
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));

    let looks = row_looks(&view, &mut cx);
    assert!(looks[0].current && !looks[0].ring, "unfocused: the current folder is filled: {looks:?}");
    assert!(!looks[1].current && !looks[1].ring);

    cx.simulate_keystrokes("tab");
    let looks = row_looks(&view, &mut cx);
    assert!(looks[0].current && looks[0].ring, "cursor 0 on the current folder: fill and ring");
    assert!(!looks[1].ring);

    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    let looks = row_looks(&view, &mut cx);
    assert!(!looks[0].current && !looks[0].ring, "the fill left alpha with the pane");
    assert!(looks[1].current && looks[1].ring, "beta is current and carries the cursor ring");

    cx.simulate_keystrokes("tab");
    let looks = row_looks(&view, &mut cx);
    assert!(!looks.is_empty(), "the sidebar draws rows");
    assert!(looks.iter().all(|look| !look.ring), "no ring while the list has focus");
    assert!(looks[1].current, "the current folder stays filled");
}

#[gpui::test]
fn sidebar_fill_glides_in_full_and_jumps_in_off(cx: &mut TestAppContext) {
    let root = fixture("sidebar-fill-glide");
    let (view, mut cx) = open(cx, &root.join("alpha"));
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));
    set_motion(&mut cx, "full");
    // The config reload changed the sidebar rows; redraw it and let the fill
    // settle on the new favorite row before measuring.
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    sidebar.update(&mut cx, |_, cx| cx.notify());
    for _ in 0..30 {
        cx.executor().advance_clock(Duration::from_millis(32));
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
    }
    let alpha = cx.debug_bounds("sidebar-1").expect("alpha row");
    let beta = cx.debug_bounds("sidebar-2").expect("beta row");
    let fill = cx.debug_bounds("sidebar-fill").expect("the fill");
    assert!((fill.top() - alpha.top()).abs() <= px(1.), "the fill starts on alpha: {fill:?} vs {alpha:?}");

    // Full: the fill springs from alpha to beta.
    cx.simulate_keystrokes("tab down");
    let fill = cx.debug_bounds("sidebar-fill").expect("the fill");
    assert!((fill.top() - alpha.top()).abs() <= px(1.), "the glide starts on alpha: {fill:?}");
    for _ in 0..30 {
        cx.executor().advance_clock(Duration::from_millis(32));
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
    }
    let fill = cx.debug_bounds("sidebar-fill").expect("the fill");
    assert!((fill.top() - beta.top()).abs() <= px(1.), "the glide lands on beta: {fill:?} vs {beta:?}");
    assert_eq!(fill.size.height, beta.size.height, "the fill matches the row's height");

    // A fast sequence still leaves one fill, on the last folder.
    cx.simulate_keystrokes("up down up");
    let fill = cx.debug_bounds("sidebar-fill").expect("one fill");
    assert!(fill.top() >= alpha.top() - px(1.) && fill.top() <= beta.top() + px(1.), "one fill: {fill:?}");

    // Off: the fill jumps to alpha.
    set_motion(&mut cx, "off");
    cx.simulate_keystrokes("up");
    let fill = cx.debug_bounds("sidebar-fill").expect("the fill");
    assert!((fill.top() - alpha.top()).abs() <= px(1.), "Off jumps to alpha: {fill:?} vs {alpha:?}");

    // Low: no glide; the fill appears on the new row and fades.
    set_motion(&mut cx, "low");
    cx.simulate_keystrokes("down down");
    let fill = cx.debug_bounds("sidebar-fill").expect("the fill");
    assert!((fill.top() - beta.top()).abs() <= px(1.), "Low jumps to beta: {fill:?} vs {beta:?}");
}

#[gpui::test]
fn sidebar_vim_j_moves_the_ring(cx: &mut TestAppContext) {
    let root = fixture("ring-vim");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("tab j");
    let looks = row_looks(&view, &mut cx);
    assert!(looks[1].ring && !looks[0].ring, "j moves the ring: {looks:?}");
}

#[gpui::test]
fn disk_row_shows_free_space_and_keeps_its_aria_label(cx: &mut TestAppContext) {
    let root = fixture("disk");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[]));
    cx.update(|_, cx| {
        cx.global_mut::<Ui>().volumes = vec![crow_macos::Volume {
            name: "Test HD".into(),
            path: root.to_path_buf(),
            total_bytes: 494_384_795_648,
            free_bytes: 182_400_000_000,
            ejectable: true,
            read_only: false,
        }];
        cx.refresh_windows();
    });
    cx.run_until_parked();
    let looks = sidebar_looks(&view, &mut cx);
    let disk = looks.iter().find(|look| look.label == "Test HD").expect("volume row");
    assert_eq!(disk.right.as_deref(), Some("182 GB free"));
    let (used, tone) = disk.bar.expect("a bar for a known total");
    assert!((used - 0.631).abs() < 0.001, "used fraction {used}");
    assert_eq!(tone, crate::sidebar::BarTone::Neutral);
    assert_eq!(disk.spoken, "Test HD, 182.4 GB free of 494.4 GB, ejectable");

    cx.update(|_, cx| {
        cx.global_mut::<Ui>().volumes[0].free_bytes = 24_719_239_782;
        cx.refresh_windows();
    });
    cx.run_until_parked();
    let looks = sidebar_looks(&view, &mut cx);
    let disk = looks.iter().find(|look| look.label == "Test HD").expect("volume row");
    assert_eq!(disk.bar.expect("a bar").1, crate::sidebar::BarTone::Warning);
    assert!(disk.spoken.ends_with(", ejectable, almost full"), "{}", disk.spoken);
    // A read-only volume (a mounted disk image) shows no free space, no bar and no spoken space.
    cx.update(|_, cx| {
        cx.global_mut::<Ui>().volumes = vec![crow_macos::Volume {
            name: "Image".into(),
            path: root.to_path_buf(),
            total_bytes: 494_384_795_648,
            free_bytes: 0,
            ejectable: true,
            read_only: true,
        }];
        cx.refresh_windows();
    });
    cx.run_until_parked();
    let looks = sidebar_looks(&view, &mut cx);
    let image = looks.iter().find(|look| look.label == "Image").expect("volume row");
    assert_eq!(image.right, None, "no free space on a read-only volume");
    assert!(image.bar.is_none(), "and no capacity bar");
    assert!(!image.spoken.contains("free"), "nor in what VoiceOver says: {}", image.spoken);
}

#[gpui::test]
fn vim_marks_show_as_letters_in_the_sidebar(cx: &mut TestAppContext) {
    let root = fixture("marks-letters");
    let (view, mut cx) = open(cx, &root);
    let toml = format!(
        "[[group]]\nname = \"Favorites\"\nitems = [\n  {{ path = \"{}\", key = \"a\" }},\n  {{ path = \"{}\" }},\n]\n[recent]\nshow = false\n",
        root.join("alpha").display(),
        root.join("beta").display()
    );
    write_config(&view, &mut cx, "sidebar.toml", &toml);
    let looks = row_looks(&view, &mut cx);
    assert!(!looks.is_empty(), "the sidebar draws rows");
    assert!(looks.iter().all(|look| look.right.is_none()), "the Finder layer shows no letters: {looks:?}");

    use_vim(&view, &mut cx);
    let looks = row_looks(&view, &mut cx);
    assert_eq!(looks[0].right.as_deref(), Some("a"));
    assert!(looks[1].right.is_none(), "only the marked favorite shows a letter");

    cx.simulate_keystrokes("down cmd-down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"));
    cx.simulate_keystrokes("m a");
    settle(&view, &mut cx);
    let looks = row_looks(&view, &mut cx);
    assert!(looks[0].right.is_none(), "the mark moved away from alpha");
    assert_eq!(looks[1].right.as_deref(), Some("a"), "beta now shows the mark");
}

#[gpui::test]
fn symlinked_twin_says_alias(cx: &mut TestAppContext) {
    let root = fixture("alias");
    std::fs::create_dir_all(root.join("real/git")).expect("create fixture");
    std::fs::create_dir_all(root.join("link")).expect("create fixture");
    std::os::unix::fs::symlink(root.join("real/git"), root.join("link/git")).expect("create symlink");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("real/git"), &root.join("link/git")]));
    for _ in 0..400 {
        cx.run_until_parked();
        if cx.update(|_, cx| cx.global::<Ui>().aliases.contains(&root.join("link/git"))) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let looks = row_looks(&view, &mut cx);
    assert_eq!(looks[0].hint.as_deref(), Some("real"));
    assert_eq!(looks[1].hint.as_deref(), Some("link · alias"));
    assert_eq!(looks[1].spoken, "git, in link, alias");
}

#[gpui::test]
fn same_keys_mean_different_things_in_sidebar_and_list(cx: &mut TestAppContext) {
    let root = fixture("contexts");
    std::fs::write(root.join("beta/b.txt"), "").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));

    cx.simulate_keystrokes("down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"), "Down in the list moves the selection");

    cx.simulate_keystrokes("tab down");
    settle(&view, &mut cx);
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    assert_eq!(sidebar.read_with(&cx, |s, _| s.cursor()), 2, "Down in the sidebar moves its cursor");
    assert_eq!(dir(&view, &cx), root.join("beta"), "…and shows beta in the center");
    assert_eq!(selected(&view, &cx), None, "a folder shown from the sidebar has nothing selected");

    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"), "Return in the sidebar opens the favorite");
    let list_focus = pane(&view, &cx).read_with(&cx, |p, _| p.focus_handle().clone());
    assert!(cx.update(|window, _| list_focus.is_focused(window)), "…and moves focus to the list");

    cx.simulate_keystrokes("down enter");
    assert!(pane(&view, &cx).read_with(&cx, |p, _| p.is_renaming()), "Return in the list means rename");
}

#[gpui::test]
fn sidebar_arrows_show_the_folder_and_keep_focus(cx: &mut TestAppContext) {
    let root = fixture("sidebar-show");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));
    assert_eq!(dir(&view, &cx), root);

    cx.simulate_keystrokes("tab");
    assert_eq!(dir(&view, &cx), root, "tabbing into the sidebar does not navigate");
    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"), "Down shows the cursor's folder");
    assert!(sidebar_focused(&view, &mut cx), "…and focus stays in the sidebar");

    cx.simulate_keystrokes("up");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
    assert!(sidebar_focused(&view, &mut cx));

    cx.simulate_keystrokes("tab");
    assert!(!sidebar_focused(&view, &mut cx), "Tab moves to the center");
    assert_eq!(dir(&view, &cx), root.join("alpha"), "…which already shows the cursor's folder");
}

/// Open a window whose sidebar sees `icloud` as the iCloud Drive folder (or none).
fn open_with_icloud(
    cx: &mut TestAppContext,
    root: &Path,
    icloud: Option<PathBuf>,
) -> (Entity<CrowWindow>, VisualTestContext) {
    let (view, mut cx) = open_with_before(cx, root, Default::default(), move |cx| {
        cx.global_mut::<Ui>().icloud = icloud;
    });
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha")]));
    (view, cx)
}

#[gpui::test]
fn the_icloud_section_lists_icloud_drive_after_favorites_and_opens_it(cx: &mut TestAppContext) {
    let root = fixture("sidebar-icloud");
    let drive = fixture("sidebar-icloud-drive");
    let (view, mut cx) = open_with_icloud(cx, &root, Some(drive.to_path_buf()));
    let looks = sidebar_looks(&view, &mut cx);
    let spoken: Vec<&str> = looks.iter().map(|look| look.spoken.as_str()).collect();
    assert_eq!(
        &spoken[..4],
        ["Favorites section, expanded", "alpha", "iCloud section, expanded", "iCloud Drive"],
        "after Favorites, before the rest: {spoken:?}"
    );
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let row = sidebar.read_with(&cx, |s, cx| s.index_of_path(&drive, cx)).expect("the iCloud Drive row");
    let at = cx.debug_bounds(Box::leak(format!("sidebar-{row}").into_boxed_str())).expect("row on screen").center();
    cx.simulate_click(at, Default::default());
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), drive.to_path_buf(), "clicking the row opens the folder");
    let looks = sidebar_looks(&view, &mut cx);
    assert!(looks[row].current, "the row is highlighted while the window shows that folder");
}

#[gpui::test]
fn the_icloud_section_is_absent_without_icloud_drive_or_when_hidden(cx: &mut TestAppContext) {
    let root = fixture("sidebar-icloud-off");
    let (view, mut cx) = open_with_icloud(cx, &root, None);
    let spoken: Vec<String> = sidebar_looks(&view, &mut cx).into_iter().map(|look| look.spoken).collect();
    assert!(!spoken.iter().any(|text| text.contains("iCloud")), "no iCloud Drive, no section: {spoken:?}");

    let drive = fixture("sidebar-icloud-hidden");
    cx.update(|_, cx| cx.global_mut::<Ui>().icloud = Some(drive.to_path_buf()));
    let config = format!("{}\n[section.icloud]\nshow = false\n", favorites_toml(&[&root.join("alpha")]));
    write_config(&view, &mut cx, "sidebar.toml", &config);
    let spoken: Vec<String> = sidebar_looks(&view, &mut cx).into_iter().map(|look| look.spoken).collect();
    assert!(!spoken.iter().any(|text| text.contains("iCloud")), "hidden by config: {spoken:?}");
}

#[gpui::test]
fn the_sidebar_cursor_reaches_icloud_drive_and_return_opens_it(cx: &mut TestAppContext) {
    let root = fixture("sidebar-icloud-keys");
    let drive = fixture("sidebar-icloud-keys-drive");
    let (view, mut cx) = open_with_icloud(cx, &root, Some(drive.to_path_buf()));
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let row = sidebar.read_with(&cx, |s, cx| s.index_of_path(&drive, cx)).expect("the iCloud Drive row");
    cx.simulate_keystrokes("tab");
    for _ in 0..8 {
        if sidebar.read_with(&cx, |s, _| s.cursor()) == row {
            break;
        }
        cx.simulate_keystrokes("down");
    }
    assert_eq!(sidebar.read_with(&cx, |s, _| s.cursor()), row, "Down walks to the iCloud Drive row");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), drive.to_path_buf());
    assert!(!sidebar_focused(&view, &mut cx), "Return focuses the center");
}

#[gpui::test]
fn favorites_can_be_placed_after_another_section_and_the_cursor_walks_them_in_that_order(cx: &mut TestAppContext) {
    let root = fixture("sidebar-favorites-moved");
    let drive = fixture("sidebar-favorites-moved-drive");
    let (view, mut cx) = open_with_icloud(cx, &root, Some(drive.to_path_buf()));
    let config = format!(
        "{}\n[sections]\norder = [\"icloud\", \"favorites\"]\n",
        favorites_toml(&[&root.join("alpha"), &root.join("beta")])
    );
    write_config(&view, &mut cx, "sidebar.toml", &config);
    let spoken: Vec<String> = sidebar_looks(&view, &mut cx).into_iter().map(|look| look.spoken).collect();
    assert_eq!(
        spoken,
        ["iCloud section, expanded", "iCloud Drive", "Favorites section, expanded", "alpha", "beta"],
        "the whole favorites block follows iCloud"
    );
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    cx.simulate_keystrokes("tab");
    let mut walked = vec![sidebar.read_with(&cx, |s, _| s.cursor())];
    for _ in 0..3 {
        cx.simulate_keystrokes("down");
        walked.push(sidebar.read_with(&cx, |s, _| s.cursor()));
    }
    assert_eq!(walked, [1, 2, 3, 4], "Down walks iCloud Drive, the Favorites title, alpha, beta");
    assert_eq!(sidebar.read_with(&cx, |s, cx| s.cursor_path(cx)), Some(root.join("beta")));
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"), "the cursor's folder is shown");

    // Without `favorites` in the order they stay first, as before.
    let config = format!("{}\n[sections]\norder = [\"icloud\"]\n", favorites_toml(&[&root.join("alpha")]));
    write_config(&view, &mut cx, "sidebar.toml", &config);
    let spoken: Vec<String> = sidebar_looks(&view, &mut cx).into_iter().map(|look| look.spoken).collect();
    assert_eq!(
        spoken[..2],
        ["Favorites section, expanded", "alpha"],
        "an order that leaves favorites out keeps them first"
    );
    assert_eq!(spoken[2], "iCloud section, expanded");
    let config = favorites_toml(&[&root.join("alpha")]);
    write_config(&view, &mut cx, "sidebar.toml", &config);
    let spoken: Vec<String> = sidebar_looks(&view, &mut cx).into_iter().map(|look| look.spoken).collect();
    assert_eq!(spoken[..2], ["Favorites section, expanded", "alpha"], "no order: favorites first");
}

#[gpui::test]
fn a_moved_favorites_block_still_reorders_collapses_and_takes_additions(cx: &mut TestAppContext) {
    let root = fixture("sidebar-favorites-moved-edit");
    let drive = fixture("sidebar-favorites-moved-edit-drive");
    let (view, mut cx) = open_with_icloud(cx, &root, Some(drive.to_path_buf()));
    let (alpha, beta) = (root.join("alpha"), root.join("beta"));
    let config = format!("{}\n[sections]\norder = [\"icloud\", \"favorites\"]\n", favorites_toml(&[&alpha, &beta]));
    write_config(&view, &mut cx, "sidebar.toml", &config);
    cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = crow_core::motion::Effective::Off);
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());

    // Drag: rows 3 and 4 are the favorites now (iCloud title, iCloud Drive, Favorites title).
    let from = cx.debug_bounds("sidebar-3").expect("first favorite row");
    let to = cx.debug_bounds("sidebar-4").expect("second favorite row");
    let start = gpui::point(from.left() + gpui::px(20.), from.top() + gpui::px(6.));
    let over = gpui::point(to.left() + gpui::px(20.), to.bottom() - gpui::px(3.));
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(over, Some(gpui::MouseButton::Left), gpui::Modifiers::default());
    assert_eq!(sidebar.read_with(&cx, |s, _| s.insert_slot()), Some((0, 2)), "one slot below beta");
    cx.simulate_mouse_up(over, gpui::MouseButton::Left, gpui::Modifiers::default());
    settle(&view, &mut cx);
    let favorites = |cx: &VisualTestContext| -> Vec<PathBuf> {
        sidebar_paths(cx).into_iter().filter(|path| *path != drive.to_path_buf()).collect()
    };
    assert_eq!(favorites(&cx), [beta.clone(), alpha.clone()], "the drag reorders the moved block");
    let spoken: Vec<String> = sidebar_looks(&view, &mut cx).into_iter().map(|look| look.spoken).collect();
    assert_eq!(spoken[..3], ["iCloud section, expanded", "iCloud Drive", "Favorites section, expanded"]);

    // Add to Sidebar from the list goes to the favorites group, wherever the block sits.
    let gamma = root.join("gamma");
    std::fs::create_dir_all(&gamma).expect("gamma");
    cx.update(|_, cx| crate::ui::reload_config(cx));
    settle(&view, &mut cx);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.navigate(root.to_path_buf(), cx));
    settle(&view, &mut cx);
    click_selector(&mut cx, "row-gamma");
    cx.simulate_keystrokes("ctrl-cmd-t");
    settle(&view, &mut cx);
    assert_eq!(favorites(&cx), [beta.clone(), alpha.clone(), gamma.clone()], "added at the group's end");

    // The group's title collapses the favorites alone, not the iCloud section.
    click_selector(&mut cx, "sidebar-header-favorites-group-0");
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [drive.to_path_buf()], "only iCloud Drive is left");
    let spoken: Vec<String> = sidebar_looks(&view, &mut cx).into_iter().map(|look| look.spoken).collect();
    assert_eq!(spoken, ["iCloud section, expanded", "iCloud Drive", "Favorites section, collapsed"]);
    click_selector(&mut cx, "sidebar-header-favorites-group-0");
    settle(&view, &mut cx);

    // Keyboard reorder from the cursor: Cmd-Option-Up on the second favorite.
    if !sidebar_focused(&view, &mut cx) {
        cx.simulate_keystrokes("tab");
    }
    sidebar.update(&mut cx, |sidebar, cx| sidebar.set_cursor_for_test(4, cx));
    cx.simulate_keystrokes("cmd-alt-up");
    settle(&view, &mut cx);
    assert_eq!(favorites(&cx), [alpha, beta, gamma], "Cmd-Option-Up moves the favorite under the cursor");
    assert_eq!(sidebar.read_with(&cx, |s, _| s.cursor()), 3, "…and the cursor goes with it");
}

#[gpui::test]
fn the_icloud_row_has_a_context_menu_and_is_a_palette_place(cx: &mut TestAppContext) {
    use crate::context_menu::SidebarMenuKind;
    let root = fixture("sidebar-icloud-menu");
    let drive = fixture("sidebar-icloud-menu-drive");
    let (view, mut cx) = open_with_icloud(cx, &root, Some(drive.to_path_buf()));
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let row = sidebar.read_with(&cx, |s, cx| s.index_of_path(&drive, cx)).expect("the iCloud Drive row");
    let at = cx.debug_bounds(Box::leak(format!("sidebar-{row}").into_boxed_str())).expect("row").center();
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
    assert_eq!(sidebar.read_with(&cx, |s, _| s.menu()), Some((row, SidebarMenuKind::ICloud)));
    sidebar.update_in(&mut cx, |s, window, cx| s.choose_menu_item(None, window, cx));

    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input("icloud drive");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), drive.to_path_buf(), "the palette goes to iCloud Drive by name");
}

#[gpui::test]
fn sidebar_return_and_right_focus_the_center(cx: &mut TestAppContext) {
    let root = fixture("sidebar-open");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));

    cx.simulate_keystrokes("tab down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"));
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(!sidebar_focused(&view, &mut cx), "Return focuses the center");
    assert_eq!(dir(&view, &cx), root.join("beta"));

    cx.simulate_keystrokes("tab");
    assert!(sidebar_focused(&view, &mut cx));
    cx.simulate_keystrokes("right");
    assert!(!sidebar_focused(&view, &mut cx), "→ focuses the center too");
    assert_eq!(dir(&view, &cx), root.join("beta"), "…without navigating again");
}

#[gpui::test]
fn sidebar_arrow_closes_search(cx: &mut TestAppContext) {
    let root = fixture("sidebar-search");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("tab tab");
    assert!(sidebar_focused(&view, &mut cx));

    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "a sidebar move closes search");
    assert_eq!(dir(&view, &cx), root.join("beta"));
    assert!(sidebar_focused(&view, &mut cx), "focus stays in the sidebar");
}

#[gpui::test]
fn sidebar_tab_in_does_not_navigate(cx: &mut TestAppContext) {
    let root = fixture("sidebar-tab");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));
    let before = dir(&view, &cx);
    cx.simulate_keystrokes("tab");
    assert_eq!(dir(&view, &cx), before);
}

#[gpui::test]
fn option_arrows_jump_between_sidebar_groups(cx: &mut TestAppContext) {
    let root = fixture("groups");
    let (view, mut cx) = open(cx, &root);
    let toml = format!(
        "[[group]]\nname = \"One\"\nitems = [ {{ path = \"{}\" }} ]\n[[group]]\nname = \"Two\"\nitems = [ {{ path = \"{}\" }} ]\n[recent]\nshow = true\ncount = 6\n[locations]\nshow = false\n",
        root.join("alpha").display(),
        root.join("beta").display()
    );
    write_config(&view, &mut cx, "sidebar.toml", &toml);
    assert_eq!(
        sidebar_paths(&cx),
        [root.join("alpha"), root.join("beta"), root.to_path_buf()],
        "two groups, then Recent"
    );

    cx.simulate_keystrokes("tab alt-down");
    settle(&view, &mut cx);
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    assert_eq!(sidebar.read_with(&cx, |s, _| s.cursor()), 3, "the first row of the next group");
    assert_eq!(dir(&view, &cx), root.join("beta"));

    cx.simulate_keystrokes("alt-down");
    settle(&view, &mut cx);
    assert_eq!(sidebar.read_with(&cx, |s, _| s.cursor()), 5, "Recent's first row is after its heading");
    assert_eq!(dir(&view, &cx), root);

    cx.simulate_keystrokes("alt-up");
    settle(&view, &mut cx);
    assert_eq!(sidebar.read_with(&cx, |s, _| s.cursor()), 3);
    cx.simulate_keystrokes("alt-up");
    settle(&view, &mut cx);
    assert_eq!(sidebar.read_with(&cx, |s, _| s.cursor()), 1);
}

#[gpui::test]
fn plugin_sidebar_destination_identity_is_checked_before_navigation(cx: &mut TestAppContext) {
    use crow_core::{
        Descriptor, DescriptorSource, ExtensionId, ExtensionKind, LocalId, PluginId, SectionDestination, SectionRow,
    };
    let root = fixture("sidebar-plugin-identity");
    let alpha = root.join("alpha");
    if !alpha.exists() {
        std::fs::create_dir(&alpha).expect("alpha");
    }
    let (view, mut cx) = open(cx, &root);
    let id = ExtensionId::new(PluginId::parse("example.p1b-fixture").unwrap(), LocalId::parse("folders").unwrap());
    let descriptor = Descriptor::new(
        ExtensionKind::Sidebar,
        id.clone(),
        "Fixture folders".into(),
        DescriptorSource::Function("folders".into()),
    );
    let mut snapshot = crate::plugins::PublishedSurfaces::default();
    snapshot.extensions.insert(
        id.clone(),
        crate::plugins::PublishedExtension {
            generation: 3,
            package: "P1B Fixture".into(),
            read_allowed: false,
            descriptor,
        },
    );
    cx.update(|_, cx| cx.global_mut::<crate::plugins::Plugins>().surfaces.publish_rows_for_test(snapshot));
    view.update(&mut cx, |_, cx| cx.notify());
    settle(&view, &mut cx);
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let surface = sidebar
        .read_with(&cx, |sidebar, _| sidebar.section_surface_for_test("example.p1b-fixture.folders"))
        .expect("the sidebar section surface");
    let identity = {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(&alpha).expect("alpha metadata");
        (meta.dev(), meta.ino())
    };
    let rows = vec![SectionRow {
        id: "alpha".into(),
        text: "Alpha".into(),
        meta: None,
        badge: None,
        destination: SectionDestination::Folder { path: alpha.clone(), identity },
    }];
    cx.update(|_, cx| {
        cx.global_mut::<crate::plugins::Plugins>().surfaces.set_sidebar_rows_for_test(
            surface,
            id.clone(),
            rows.clone(),
        );
    });
    settle(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    let index = sidebar.read_with(&cx, |sidebar, cx| sidebar.index_of_path(&alpha, cx)).expect("alpha row");
    sidebar.update(&mut cx, |sidebar, cx| sidebar.set_cursor_for_test(index, cx));
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), alpha, "a matching identity opens the folder");

    pane(&view, &cx).update(&mut cx, |pane, cx| pane.navigate(root.to_path_buf(), cx));
    settle(&view, &mut cx);
    std::fs::remove_dir_all(&alpha).expect("remove alpha");
    cx.update(|_, cx| {
        cx.global_mut::<crate::plugins::Plugins>().surfaces.set_sidebar_rows_for_test(
            surface,
            id.clone(),
            rows.clone(),
        );
    });
    settle(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    let index = sidebar.read_with(&cx, |sidebar, cx| sidebar.index_of_path(&alpha, cx)).expect("alpha row");
    sidebar.update(&mut cx, |sidebar, cx| sidebar.set_cursor_for_test(index, cx));
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "a withdrawn destination does not navigate");

    std::fs::create_dir(&alpha).expect("recreate alpha");
    cx.update(|_, cx| {
        cx.global_mut::<crate::plugins::Plugins>().surfaces.set_sidebar_rows_for_test(surface, id, rows);
    });
    settle(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    let index = sidebar.read_with(&cx, |sidebar, cx| sidebar.index_of_path(&alpha, cx)).expect("alpha row");
    sidebar.update(&mut cx, |sidebar, cx| sidebar.set_cursor_for_test(index, cx));
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "a same-path replacement does not navigate");
}

#[gpui::test]
fn section_headers_collapse_and_expand_from_the_keyboard(cx: &mut TestAppContext) {
    let root = fixture("sidebar-section-keyboard");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[]).replace("show = false", "show = true"));
    cx.simulate_keystrokes("tab");
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let recent =
        sidebar.read_with(&cx, |sidebar, cx| sidebar.index_of_section_for_test("recent", cx)).expect("Recent heading");
    sidebar.update(&mut cx, |sidebar, cx| sidebar.set_cursor_for_test(recent, cx));
    let before = sidebar_looks(&view, &mut cx).len();
    cx.simulate_keystrokes("left");
    settle(&view, &mut cx);
    let text = std::fs::read_to_string(config_dir(&cx).join("sidebar.toml")).expect("sidebar.toml");
    assert!(text.contains("collapsed = true"), "← collapses the heading: {text}");
    assert!(sidebar_looks(&view, &mut cx).len() < before, "the Recent rows are hidden");
    assert!(
        sidebar_looks(&view, &mut cx).iter().any(|look| look.spoken.contains("Recent section, collapsed")),
        "VoiceOver hears the collapsed state"
    );
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    let text = std::fs::read_to_string(config_dir(&cx).join("sidebar.toml")).expect("sidebar.toml");
    assert!(text.contains("collapsed = false"), "→ expands it: {text}");
    assert_eq!(sidebar_looks(&view, &mut cx).len(), before);
}

#[gpui::test]
fn enter_on_a_sidebar_heading_collapses_an_open_group_and_opens_a_closed_one(cx: &mut TestAppContext) {
    let root = fixture("sidebar-heading-enter");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[]).replace("show = false", "show = true"));
    cx.simulate_keystrokes("tab");
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let recent =
        sidebar.read_with(&cx, |sidebar, cx| sidebar.index_of_section_for_test("recent", cx)).expect("Recent heading");
    sidebar.update(&mut cx, |sidebar, cx| sidebar.set_cursor_for_test(recent, cx));
    let before = sidebar_looks(&view, &mut cx).len();
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(sidebar_looks(&view, &mut cx).len() < before, "Enter collapses the open group");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(sidebar_looks(&view, &mut cx).len(), before, "and opens it again");
}

#[gpui::test]
fn walking_recent_keeps_the_cursor_on_the_shown_folder(cx: &mut TestAppContext) {
    let root = fixture("recent-walk");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[]).replace("show = false", "show = true"));
    // beta ranks above alpha, which ranks above root: a visit to alpha would tie it with beta.
    for d in ["alpha", "beta", "alpha", "beta", "beta"] {
        pane(&view, &cx).update(&mut cx, |pane, cx| pane.navigate(root.join(d), cx));
        settle(&view, &mut cx);
    }
    assert_eq!(sidebar_paths(&cx), [root.join("beta"), root.join("alpha"), root.to_path_buf()]);
    cx.simulate_keystrokes("tab");
    // Tab lands on the section heading; one step reaches the first Recent row.
    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"));
    for (step, want) in [root.join("alpha"), root.to_path_buf()].into_iter().enumerate() {
        cx.simulate_keystrokes("down");
        settle(&view, &mut cx);
        assert_eq!(dir(&view, &cx), want);
        let looks = sidebar_looks(&view, &mut cx);
        assert!(looks[step + 3].ring && looks[step + 3].current, "Recent kept its order under the cursor: {looks:?}");
    }
    assert_eq!(
        sidebar_paths(&cx),
        [root.join("beta"), root.join("alpha"), root.to_path_buf()],
        "the walk re-ranked nothing"
    );
}

#[gpui::test]
fn a_sidebar_walk_counts_only_the_folder_you_leave_on(cx: &mut TestAppContext) {
    let root = fixture("walk-visits");
    std::fs::create_dir_all(root.join("gamma")).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    write_config(
        &view,
        &mut cx,
        "sidebar.toml",
        &favorites_toml(&[&root.join("alpha"), &root.join("beta"), &root.join("gamma")]),
    );
    let visited = |cx: &mut VisualTestContext| cx.update(|_, cx| cx.global::<Ui>().palette_recents.clone());
    cx.simulate_keystrokes("tab down down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("gamma"));
    let during = visited(&mut cx);
    assert!(!during.contains(&root.join("beta")) && !during.contains(&root.join("gamma")), "{during:?}");

    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    let after = visited(&mut cx);
    assert!(after.contains(&root.join("gamma")), "leaving the sidebar counts gamma: {after:?}");
    assert!(!after.contains(&root.join("beta")), "beta was only passed: {after:?}");
}

#[gpui::test]
fn sidebar_arrow_walk_is_one_history_step(cx: &mut TestAppContext) {
    let root = fixture("sidebar-history");
    std::fs::create_dir_all(root.join("gamma")).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    write_config(
        &view,
        &mut cx,
        "sidebar.toml",
        &favorites_toml(&[&root.join("alpha"), &root.join("beta"), &root.join("gamma")]),
    );
    cx.simulate_keystrokes("tab down down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("gamma"));
    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "Back returns to where the walk began");
}

#[gpui::test]
fn favorites_reorder_remove_and_add_from_the_keyboard(cx: &mut TestAppContext) {
    let root = fixture("favorites");
    let (view, mut cx) = open(cx, &root);
    let (alpha, beta) = (root.join("alpha"), root.join("beta"));
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&alpha, &beta]));
    assert_eq!(sidebar_paths(&cx), [alpha.clone(), beta.clone()]);

    cx.simulate_keystrokes("tab cmd-alt-down");
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [beta.clone(), alpha.clone()], "Cmd-Option-Down moves the favorite down");
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    assert_eq!(sidebar.read_with(&cx, |s, _| s.cursor()), 2, "…and the cursor goes with it");
    let text = std::fs::read_to_string(config_dir(&cx).join("sidebar.toml")).unwrap();
    assert!(text.find("beta").unwrap() < text.find("alpha").unwrap(), "saved in sidebar.toml: {text}");

    cx.simulate_keystrokes("cmd-backspace");
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), std::slice::from_ref(&beta), "Cmd-Delete removes it from the sidebar");
    assert!(alpha.is_dir(), "…and only from the sidebar");

    // In the list, Ctrl-Cmd-T adds the selected folder (Finder's Add to Sidebar).
    cx.simulate_keystrokes("tab");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));
    cx.simulate_keystrokes("ctrl-cmd-t");
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [beta, alpha]);
}

#[gpui::test]
fn dragging_a_favorite_down_inserts_below_the_row(cx: &mut TestAppContext) {
    let root = fixture("favorite-drag");
    let (view, mut cx) = open(cx, &root);
    let (alpha, beta) = (root.join("alpha"), root.join("beta"));
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&alpha, &beta]));
    let from = cx.debug_bounds("sidebar-1").expect("first favorite row");
    let to = cx.debug_bounds("sidebar-2").expect("second favorite row");
    let start = gpui::point(from.left() + gpui::px(20.), from.top() + gpui::px(6.));
    let over = gpui::point(to.left() + gpui::px(20.), to.bottom() - gpui::px(3.));

    cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(over, Some(gpui::MouseButton::Left), gpui::Modifiers::default());
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    assert_eq!(sidebar.read_with(&cx, |s, _| s.insert_slot()), Some((0, 2)), "one slot below beta");
    cx.simulate_mouse_up(over, gpui::MouseButton::Left, gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [beta.clone(), alpha.clone()], "the lower half of a row drops after it");

    // And the upper half of a row is the single slot before it.
    let alpha_row = cx.debug_bounds("sidebar-2").expect("alpha row");
    let start = gpui::point(alpha_row.left() + gpui::px(20.), alpha_row.center().y);
    let beta_row = cx.debug_bounds("sidebar-1").expect("beta row");
    let top = gpui::point(beta_row.left() + gpui::px(20.), beta_row.top() + gpui::px(6.));
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(top, Some(gpui::MouseButton::Left), gpui::Modifiers::default());
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    assert_eq!(sidebar.read_with(&cx, |s, _| s.insert_slot()), Some((0, 0)), "one slot above alpha");
    cx.simulate_mouse_up(top, gpui::MouseButton::Left, gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [alpha, beta], "…and dropping there moves it back");
}

#[gpui::test]
fn plugin_section_dirs_stay_frozen_through_a_sidebar_walk(cx: &mut TestAppContext) {
    let root = fixture("plugin-walk-freeze");
    std::fs::create_dir_all(root.join("alpha")).expect("alpha");
    std::fs::create_dir_all(root.join("beta")).expect("beta");
    let target = root.join("walk-target");
    std::fs::create_dir_all(&target).expect("target");
    let (view, mut cx) = open(cx, &root);
    let pane = view.read_with(&cx, |window, _| window.pane().clone());
    pane.update(&mut cx, |pane, cx| pane.navigate(root.to_path_buf(), cx));
    cx.run_until_parked();
    let (dir, _, dirs) = pane.read_with(&cx, |pane, cx| pane.sidebar_plugin_dirs(false, cx));
    assert_eq!(dir, root);
    assert!(dirs.iter().any(|dir| dir.name == "alpha"));
    cx.simulate_keystrokes("tab");

    pane.update(&mut cx, |pane, cx| pane.show_from_sidebar(target.clone(), cx));
    cx.run_until_parked();
    assert!(pane.read_with(&cx, |pane, _| pane.sidebar_walk()), "the walk started");
    let (frozen, _, frozen_dirs) = pane.read_with(&cx, |pane, cx| pane.sidebar_plugin_dirs(true, cx));
    assert_eq!(frozen, root, "the walk keeps the folder it started in");
    assert!(frozen_dirs.iter().any(|dir| dir.name == "alpha"));

    pane.update(&mut cx, |pane, _| pane.end_sidebar_walk());
    let (current, _, _) = pane.read_with(&cx, |pane, cx| pane.sidebar_plugin_dirs(true, cx));
    assert_eq!(current, target, "ending the walk follows the shown folder");
}

#[gpui::test]
fn dropping_on_a_favorite_in_full_motion_pulses_it(cx: &mut TestAppContext) {
    let root = fixture("drop-favorite-full");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("beta")]));
    let sidebar = view.read_with(&cx, |window, _| window.sidebar.clone());
    drop_on(&mut cx, "sidebar-1", vec![root.join("notes.txt")]);
    for _ in 0..200 {
        if sidebar.read_with(&cx, |sidebar, _| sidebar.receiving(&root.join("beta"))) {
            break;
        }
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(sidebar.read_with(&cx, |sidebar, _| sidebar.receiving(&root.join("beta"))), "the favorite pulses");
    settle(&view, &mut cx);
    assert!(root.join("beta/notes.txt").exists());
}

#[gpui::test]
fn dropping_on_a_favorite_moves_into_it(cx: &mut TestAppContext) {
    let root = fixture("drop-favorite");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("beta")]));
    drop_on(&mut cx, "sidebar-1", vec![root.join("notes.txt")]);
    settle(&view, &mut cx);
    assert!(root.join("beta/notes.txt").exists());

    assert_eq!(sidebar_paths(&cx), [root.join("beta")], "the middle of a row is not an insertion point");

    // Folders dropped on a group's title become favorites.
    drop_on(&mut cx, "sidebar-header-favorites-group-0", vec![root.join("alpha")]);
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [root.join("beta"), root.join("alpha")]);
    assert!(root.join("alpha").is_dir(), "added, not moved");
}

#[gpui::test]
fn dropping_between_favorites_adds_a_favorite_there(cx: &mut TestAppContext) {
    let root = fixture("drop-between");
    for name in ["gamma", "delta"] {
        std::fs::create_dir_all(root.join(name)).expect("create fixture");
    }
    let (view, mut cx) = open(cx, &root);
    let (alpha, beta, gamma, delta) = (root.join("alpha"), root.join("beta"), root.join("gamma"), root.join("delta"));
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&alpha, &beta]));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());

    // A folder from another app over the lower edge of the first favorite: the line
    // marks the boundary before the second, and no row takes the drop fill.
    let first = cx.debug_bounds("sidebar-1").expect("first favorite row");
    let edge = gpui::point(first.left() + gpui::px(20.), first.bottom() - gpui::px(2.));
    let paths = gpui::ExternalPaths(vec![gamma.clone()].into());
    cx.simulate_event(gpui::FileDropEvent::Entered {
        position: edge,
        paths,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.simulate_event(gpui::FileDropEvent::Pending {
        position: edge,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.run_until_parked();
    assert_eq!(sidebar.read_with(&cx, |s, _| s.insert_slot()), Some((0, 1)), "between alpha and beta");
    assert_eq!(sidebar.read_with(&cx, |s, _| s.drop_target()), None, "no row is the target");
    assert!(sidebar_looks(&view, &mut cx).iter().all(|look| !look.drop));
    cx.simulate_event(gpui::FileDropEvent::Submit {
        position: edge,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [alpha.clone(), gamma.clone(), beta.clone()], "added at that place");
    assert!(gamma.is_dir() && !alpha.join("gamma").exists(), "added, not moved");

    // A folder dragged from the list onto the upper edge of the first favorite goes first.
    let from = cx.debug_bounds("row-delta").expect("delta row").center();
    let first = cx.debug_bounds("sidebar-1").expect("first favorite row");
    let edge = gpui::point(first.left() + gpui::px(20.), first.top() + gpui::px(2.));
    cx.simulate_mouse_down(from, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(edge, Some(gpui::MouseButton::Left), gpui::Modifiers::default());
    assert_eq!(sidebar.read_with(&cx, |s, _| s.insert_slot()), Some((0, 0)), "above alpha");
    cx.simulate_mouse_up(edge, gpui::MouseButton::Left, gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [delta.clone(), alpha.clone(), gamma, beta]);
    assert!(delta.is_dir(), "added, not moved");

    // A file can't be a favorite: dropped between rows it is left where it is.
    let last = cx.debug_bounds("sidebar-4").expect("last favorite row");
    drop_at(
        &mut cx,
        gpui::point(last.left() + gpui::px(20.), last.bottom() - gpui::px(2.)),
        vec![root.join("notes.txt")],
    );
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx).len(), 4);
    assert!(root.join("notes.txt").exists(), "not moved into the folder next to the line");
}

#[gpui::test]
fn recent_lists_visited_folders_that_are_not_favorites(cx: &mut TestAppContext) {
    let root = fixture("recent");
    let (view, mut cx) = open(cx, &root);
    write_config(
        &view,
        &mut cx,
        "sidebar.toml",
        &favorites_toml(&[&root.join("beta")]).replace("show = false", "show = true"),
    );
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    let paths = sidebar_paths(&cx);
    assert!(paths.contains(&root.join("alpha")), "visited: {paths:?}");
    assert_eq!(paths.iter().filter(|p| **p == root.join("beta")).count(), 1, "favorites aren't repeated");
    let state = cx.update(|_, cx| cx.global::<Ui>().state_dir.clone());
    assert!(state.join("recent.json").exists(), "saved for next time");
}

#[gpui::test]
fn recent_leaves_out_favorites_reached_through_a_symlink(cx: &mut TestAppContext) {
    let root = fixture("recent-symlink");
    std::os::unix::fs::symlink(&root, root.join("link")).expect("create symlink");
    let (view, mut cx) = open(cx, &root);
    write_config(
        &view,
        &mut cx,
        "sidebar.toml",
        &favorites_toml(&[&root.join("alpha")]).replace("show = false", "show = true"),
    );
    for dir in ["link/alpha", "link/beta", "beta"] {
        pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(root.join(dir), cx));
        settle(&view, &mut cx);
    }
    let mut paths = Vec::new();
    for _ in 0..400 {
        cx.run_until_parked();
        paths = sidebar_paths(&cx);
        if paths.iter().any(|p| p.ends_with("beta")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!paths.contains(&root.join("link/alpha")), "alpha is a favorite, by either path: {paths:?}");
    let betas = paths.iter().filter(|p| p.ends_with("beta")).count();
    assert_eq!(betas, 1, "one beta, though it was visited by two paths: {paths:?}");
}

#[gpui::test]
fn view_changes_are_remembered_per_folder(cx: &mut TestAppContext) {
    let root = fixture("views");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    let text = std::fs::read_to_string(config_dir(&cx).join("views.toml")).unwrap();
    assert!(text.contains("view = \"columns\""), "saved as this folder's own setting: {text}");

    // A folder without its own setting shows the defaults…
    let mode = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.mode());
    pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(root.join("beta"), cx));
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::List);
    // …and going back shows the remembered one.
    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::Columns);
}

#[gpui::test]
fn icon_view_projects_direct_entries_and_keeps_list_expansion(cx: &mut TestAppContext) {
    let root = fixture("icons");
    let (view, mut cx) = open(cx, &root);
    let mode = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.mode());
    let names = |cx: &VisualTestContext| rows(&view, cx).into_iter().map(|(name, _)| name).collect::<Vec<_>>();

    // Open alpha inline in List, then move the cursor onto its child.
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    assert_eq!(names(&cx), vec!["alpha", "inner", "beta", "notes.txt"], "alpha's child is a list row");
    cx.simulate_keystrokes("down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("inner"));

    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::Icons);
    assert_eq!(names(&cx), vec!["alpha", "beta", "notes.txt"], "the grid shows direct entries only");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "the cursor falls back to its direct ancestor");
    let tile = cx.debug_bounds("tile-alpha").expect("the first tile is laid out");
    assert_eq!(tile.size.width, px(crow_core::IconSize::Standard.metrics().tile_width));
    let text = std::fs::read_to_string(config_dir(&cx).join("views.toml")).unwrap();
    assert!(text.contains("view = \"icons\""), "Cmd-1 is remembered for the folder: {text}");

    // The filter travels into the grid and back.
    cx.simulate_keystrokes("/");
    cx.simulate_input("alp");
    settle(&view, &mut cx);
    assert_eq!(names(&cx), vec!["alpha"]);
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert_eq!(names(&cx), vec!["alpha", "beta", "notes.txt"]);

    // Returning to List restores the inline folder and its row.
    cx.simulate_keystrokes("cmd-2");
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::List);
    assert_eq!(names(&cx), vec!["alpha", "inner", "beta", "notes.txt"], "the expansion survived the round trip");
}

#[gpui::test]
fn icon_grid_arrows_follow_the_tile_geometry(cx: &mut TestAppContext) {
    let root = TestRoot::new("icon-arrows");
    for i in 0..8 {
        std::fs::write(root.join(format!("f{i}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open_sized(cx, &root, 600., 800.);
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    // Hide Preview so the 600 pt window leaves a three-column pane.
    cx.simulate_keystrokes("cmd-shift-p");
    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    let bounds = |cx: &VisualTestContext, name: &str| {
        view.read_with(cx, |window, cx| window.debug_selector_bounds(&format!("tile-{name}"), cx)).expect("tile")
    };
    let f0 = bounds(&cx, "f0.txt");
    let f1 = bounds(&cx, "f1.txt");
    let f2 = bounds(&cx, "f2.txt");
    let f3 = bounds(&cx, "f3.txt");
    assert_eq!(f0.origin.y, f1.origin.y, "the first three tiles share a row");
    assert_eq!(f0.origin.y, f2.origin.y);
    assert!(f3.origin.y > f0.origin.y, "the fourth tile starts the next row");

    cx.simulate_keystrokes("down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("f3.txt"), "Down keeps the column");
    cx.simulate_keystrokes("down down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("f6.txt"), "the short final row clamps");
    cx.simulate_keystrokes("down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("f6.txt"), "Down at the bottom stays");
    cx.simulate_keystrokes("right");
    assert_eq!(selected(&view, &cx).as_deref(), Some("f7.txt"));
    cx.simulate_keystrokes("right");
    assert_eq!(selected(&view, &cx).as_deref(), Some("f7.txt"), "Right stops at the row's edge");
    cx.simulate_keystrokes("left");
    assert_eq!(selected(&view, &cx).as_deref(), Some("f6.txt"));
    cx.simulate_keystrokes("up up");
    assert_eq!(selected(&view, &cx).as_deref(), Some("f0.txt"), "Up keeps the column");
    cx.simulate_keystrokes("up");
    assert_eq!(selected(&view, &cx).as_deref(), Some("f0.txt"), "Up at the top stays");

    cx.simulate_keystrokes("shift-down");
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_names(cx)),
        vec!["f0.txt", "f1.txt", "f2.txt", "f3.txt"],
        "Shift extends in row-major display order"
    );

    // Cmd-click adds an unselected tile without losing the clicked selection.
    let f5 = bounds(&cx, "f5.txt").center();
    cx.simulate_mouse_down(f5, MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_up(f5, MouseButton::Left, gpui::Modifiers::default());
    let f2 = bounds(&cx, "f2.txt").center();
    cx.simulate_mouse_down(f2, MouseButton::Left, gpui::Modifiers { platform: true, ..Default::default() });
    cx.simulate_mouse_up(f2, MouseButton::Left, gpui::Modifiers { platform: true, ..Default::default() });
    assert_eq!(selected(&view, &cx).as_deref(), Some("f2.txt"), "Cmd-click makes the added tile the cursor");
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_names(cx)),
        vec!["f2.txt", "f5.txt"],
        "Cmd-click toggles without clearing the previous selection"
    );
}

#[gpui::test]
fn marquee_selects_columns_and_restores_the_start_on_escape(cx: &mut TestAppContext) {
    let root = TestRoot::new("icon-marquee");
    for i in 0..8 {
        std::fs::write(root.join(format!("f{i}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open_sized(cx, &root, 600., 800.);
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-shift-p");
    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    let bounds = |cx: &VisualTestContext, name: &str| {
        view.read_with(cx, |window, cx| window.debug_selector_bounds(&format!("tile-{name}"), cx)).expect("tile")
    };
    let list = cx.debug_bounds("file-list").expect("icon viewport");
    let f0 = bounds(&cx, "f0.txt").center();
    let f2 = bounds(&cx, "f2.txt").center();
    let f7 = bounds(&cx, "f7.txt");
    let start = gpui::point(list.right() - px(2.), f7.bottom() - px(4.));
    let modifiers = gpui::Modifiers::default();
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(f0, Some(gpui::MouseButton::Left), modifiers);
    assert!(pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_active()), "the drag rectangle is live");
    assert!(cx.debug_bounds("marquee").is_some(), "the rectangle is drawn");
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_hit_names()).len(), 8);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_names(cx)),
        vec!["f0.txt", "f1.txt", "f2.txt", "f3.txt", "f4.txt", "f5.txt", "f6.txt", "f7.txt"]
    );

    // Reversing to the rightmost column drops the others immediately.
    cx.simulate_mouse_move(f2, Some(gpui::MouseButton::Left), modifiers);
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_hit_names()), vec!["f2.txt", "f5.txt"]);

    cx.simulate_mouse_up(f2, gpui::MouseButton::Left, modifiers);
    assert!(!pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_active()), "release commits");
    assert!(cx.debug_bounds("marquee").is_none());

    // Escape restores the selection that was present when the drag began.
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(f0, Some(gpui::MouseButton::Left), modifiers);
    cx.simulate_keystrokes("escape");
    assert!(!pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_active()));
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_names(cx)),
        vec!["f2.txt", "f5.txt"],
        "Esc restores the selection that was committed before the drag"
    );
}

/// List, Columns and Gallery select by dragging over empty space, like Icons.
#[gpui::test]
fn dragging_over_empty_space_selects_rows_in_every_row_view(cx: &mut TestAppContext) {
    for (mode, prefix) in
        [(ViewMode::List, "row-"), (ViewMode::Columns, "column-0-row-"), (ViewMode::Gallery, "gallery-row-")]
    {
        let root = TestRoot::new("row-marquee");
        for i in 0..8 {
            std::fs::write(root.join(format!("f{i}.txt")), "x").expect("create fixture");
        }
        let (view, mut cx) = open_sized(cx, &root, 900., 800.);
        pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(mode, cx));
        finish_motion(&view, &mut cx);
        settle(&view, &mut cx);
        let row = |cx: &VisualTestContext, name: &str| {
            view.read_with(cx, |window, cx| window.debug_selector_bounds(&format!("{prefix}{name}"), cx))
                .unwrap_or_else(|| panic!("{mode:?}: row {name}"))
        };
        let names = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |pane, cx| pane.selected_names(cx));
        let modifiers = gpui::Modifiers::default();
        let last = row(&cx, "f7.txt");
        let start = gpui::point(last.left() + px(30.), last.bottom() + px(40.));
        let f2 = gpui::point(last.left() + px(30.), row(&cx, "f2.txt").center().y);
        let f5 = gpui::point(last.left() + px(30.), row(&cx, "f5.txt").center().y);

        // A press without a drag only clears, as before.
        cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
        cx.simulate_mouse_up(start, MouseButton::Left, modifiers);
        assert!(names(&cx).is_empty(), "{mode:?}: an empty click selects nothing");

        cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
        cx.simulate_mouse_move(f2, Some(MouseButton::Left), modifiers);
        assert!(pane(&view, &cx).read_with(&cx, |p, _| p.marquee_active()), "{mode:?}: the rectangle is live");
        assert!(cx.debug_bounds("marquee").is_some(), "{mode:?}: the rectangle is drawn");
        assert_eq!(
            names(&cx),
            vec!["f2.txt", "f3.txt", "f4.txt", "f5.txt", "f6.txt", "f7.txt"],
            "{mode:?}: rows the rectangle crosses"
        );
        cx.simulate_mouse_move(f5, Some(MouseButton::Left), modifiers);
        assert_eq!(names(&cx), vec!["f5.txt", "f6.txt", "f7.txt"], "{mode:?}: shrinking drops rows");
        cx.simulate_mouse_up(f5, MouseButton::Left, modifiers);
        assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.marquee_active()), "{mode:?}: release commits");
        assert!(cx.debug_bounds("marquee").is_none(), "{mode:?}: rectangle gone");
        assert_eq!(names(&cx), vec!["f5.txt", "f6.txt", "f7.txt"]);

        // Shift keeps what was selected and adds the rows it crosses.
        let shift = gpui::Modifiers { shift: true, ..Default::default() };
        let top = gpui::point(last.left() + px(30.), row(&cx, "f0.txt").center().y);
        cx.simulate_mouse_down(start, MouseButton::Left, shift);
        cx.simulate_mouse_move(top, Some(MouseButton::Left), shift);
        cx.simulate_mouse_up(top, MouseButton::Left, shift);
        assert_eq!(names(&cx).len(), 8, "{mode:?}: an additive drag keeps the starting selection");

        // Escape ends the drag and returns to the selection before it.
        cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
        cx.simulate_mouse_move(f2, Some(MouseButton::Left), modifiers);
        cx.simulate_keystrokes("escape");
        assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.marquee_active()), "{mode:?}: Esc ends the drag");
    }
}

#[gpui::test]
fn cmd_marquee_keeps_the_starting_selection(cx: &mut TestAppContext) {
    let root = TestRoot::new("icon-marquee-add");
    for i in 0..8 {
        std::fs::write(root.join(format!("f{i}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open_sized(cx, &root, 600., 800.);
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-shift-p");
    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    let list = cx.debug_bounds("file-list").expect("icon viewport");
    let tile = |cx: &VisualTestContext, name: &str| {
        view.read_with(cx, |window, cx| window.debug_selector_bounds(&format!("tile-{name}"), cx)).expect("tile")
    };
    let f7 = tile(&cx, "f7.txt");
    let f2 = tile(&cx, "f2.txt").center();
    let start = gpui::point(list.right() - px(2.), f7.bottom() - px(4.));
    let modifiers = gpui::Modifiers { platform: true, ..Default::default() };
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(f2, Some(gpui::MouseButton::Left), modifiers);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_names(cx)),
        vec!["f0.txt", "f2.txt", "f5.txt"],
        "the frozen starting selection is not cleared and new hits join it"
    );
    cx.simulate_mouse_up(f2, gpui::MouseButton::Left, modifiers);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_names(cx)),
        vec!["f0.txt", "f2.txt", "f5.txt"],
        "the additive selection commits as-is"
    );
}

#[gpui::test]
fn a_watch_update_mid_marquee_cancels_and_restores_the_start(cx: &mut TestAppContext) {
    let root = TestRoot::new("icon-marquee-watch");
    for i in 0..8 {
        std::fs::write(root.join(format!("f{i}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open_sized(cx, &root, 700., 800.);
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-shift-p");
    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    let list = cx.debug_bounds("file-list").expect("icon viewport");
    let tile = |cx: &VisualTestContext, name: &str| {
        view.read_with(cx, |window, cx| window.debug_selector_bounds(&format!("tile-{name}"), cx)).expect("tile")
    };
    let f0 = tile(&cx, "f0.txt").center();
    let f7 = tile(&cx, "f7.txt");
    let start = gpui::point(list.right() - px(2.), f7.bottom() - px(4.));
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, Default::default());
    cx.simulate_mouse_move(f0, Some(gpui::MouseButton::Left), Default::default());
    assert!(pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_active()));

    let deleted = root.join("f4.txt");
    std::fs::remove_file(&deleted).expect("delete mid-drag");
    pane(&view, &cx).update(&mut cx, |pane, cx| {
        pane.test_folder().update(cx, |folder, _| folder.queue_changes(vec![deleted.clone()]));
    });
    for _ in 0..20 {
        cx.executor().advance_clock(std::time::Duration::from_millis(120));
        cx.run_until_parked();
        if !pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_active()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_active()), "the reorder ends the drag");
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_names(cx)),
        vec!["f0.txt"],
        "the starting selection survives; no old index selects a new row"
    );
    cx.simulate_mouse_up(f0, gpui::MouseButton::Left, Default::default());
}

#[gpui::test]
fn marquee_edge_autoscroll_reaches_rows_below_the_viewport(cx: &mut TestAppContext) {
    let root = TestRoot::new("icon-marquee-scroll");
    for i in 0..40 {
        std::fs::write(root.join(format!("f{i:02}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open_sized(cx, &root, 700., 500.);
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-shift-p");
    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    let list = cx.debug_bounds("file-list").expect("icon viewport");
    let start = gpui::point(list.right() - px(2.), list.bottom() - px(80.));
    let bottom = gpui::point(list.left() + px(4.), list.bottom() - px(8.));
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, Default::default());
    cx.simulate_mouse_move(bottom, Some(gpui::MouseButton::Left), Default::default());
    let before = pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_hit_names().len());
    for _ in 0..20 {
        cx.executor().advance_clock(std::time::Duration::from_millis(40));
        cx.run_until_parked();
    }
    let after = pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_hit_names().len());
    assert!(after > before, "edge autoscroll grows the selection ({before} -> {after})");
    cx.simulate_mouse_move(start, Some(gpui::MouseButton::Left), Default::default());
    cx.simulate_mouse_up(start, gpui::MouseButton::Left, Default::default());
}

#[gpui::test]
fn a_row_view_drag_scrolls_at_the_edge_and_reaches_rows_below(cx: &mut TestAppContext) {
    for (mode, selector) in [
        (ViewMode::List, "row-f05.txt"),
        (ViewMode::Columns, "column-0-row-f05.txt"),
        (ViewMode::Gallery, "gallery-row-f05.txt"),
    ] {
        let root = TestRoot::new("row-marquee-scroll");
        for i in 0..60 {
            std::fs::write(root.join(format!("f{i:02}.txt")), "x").expect("create fixture");
        }
        let (view, mut cx) = open_sized(cx, &root, 700., 500.);
        pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(mode, cx));
        finish_motion(&view, &mut cx);
        settle(&view, &mut cx);
        let row = view.read_with(&cx, |window, cx| window.debug_selector_bounds(selector, cx)).expect("a row");
        // The rows' side margin is empty space: press there, so a full list has a start.
        // (Column and Gallery row bounds already start inside the margin.)
        let gutter = if mode == ViewMode::List { 2. } else { -2. };
        let start = gpui::point(row.left() + px(gutter), row.center().y);
        let list = cx.debug_bounds("file-list").expect("the list");
        let bottom = gpui::point(row.left() + px(60.), list.bottom() - px(6.));
        let modifiers = gpui::Modifiers::default();
        cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
        cx.simulate_mouse_move(bottom, Some(MouseButton::Left), modifiers);
        let before = pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_hit_names().len());
        assert!(before > 0, "{mode:?}: the drag selects rows");
        for _ in 0..20 {
            cx.executor().advance_clock(std::time::Duration::from_millis(40));
            cx.run_until_parked();
        }
        let after = pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_hit_names().len());
        assert!(after > before, "{mode:?}: edge autoscroll grows the selection ({before} -> {after})");
        cx.simulate_mouse_up(bottom, MouseButton::Left, modifiers);
    }
}

#[gpui::test]
fn icon_size_presets_keep_the_filter_and_cursor_visible(cx: &mut TestAppContext) {
    let root = TestRoot::new("icon-sizes");
    for i in 0..200 {
        std::fs::write(root.join(format!("f{i:03}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open_sized(cx, &root, 700., 800.);
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-shift-p");
    settle(&view, &mut cx);
    let list = cx.debug_bounds("file-list").expect("icon viewport");
    let tile = |cx: &VisualTestContext, name: &str| {
        view.read_with(cx, |window, cx| window.debug_selector_bounds(&format!("tile-{name}"), cx)).expect("tile")
    };
    cx.simulate_keystrokes("/");
    cx.simulate_input("f100");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down down");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("f100.txt"));

    cx.dispatch_action(crate::actions::IconSizeCompact);
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, _| pane.icon_size()), crow_core::IconSize::Compact);
    assert_eq!(tile(&cx, "f100.txt").size.width, px(crow_core::IconSize::Compact.metrics().tile_width));
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, cx| pane.filter_query(cx)).as_deref(), Some("f100"));
    assert_eq!(selected(&view, &cx).as_deref(), Some("f100.txt"), "the cursor survives the preset change");
    let here = tile(&cx, "f100.txt");
    assert!(here.top() >= list.top() && here.bottom() <= list.bottom(), "the focused tile stays in view");

    cx.dispatch_action(crate::actions::IconSizeLarge);
    settle(&view, &mut cx);
    assert_eq!(tile(&cx, "f100.txt").size.width, px(crow_core::IconSize::Large.metrics().tile_width));
    let here = tile(&cx, "f100.txt");
    assert!(here.top() >= list.top() && here.bottom() <= list.bottom(), "Large keeps the focused tile visible");
    let text = std::fs::read_to_string(config_dir(&cx).join("views.toml")).unwrap();
    assert!(text.contains("icon_size = \"large\""), "{text}");
}

#[gpui::test]
fn icon_grid_reflow_preserves_the_partially_visible_path_offset(cx: &mut TestAppContext) {
    let root = long_fixture("icon-scroll-anchor", 200);
    let (view, mut cx) = open_sized(cx, &root, 600., 500.);
    cx.simulate_keystrokes("cmd-1 cmd-shift-p");
    settle(&view, &mut cx);
    finish_motion(&view, &mut cx);
    let viewport = cx.debug_bounds("file-list").expect("icon viewport");
    cx.simulate_event(gpui::ScrollEvent {
        position: viewport.center(),
        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-244.))),
        touch_phase: gpui::TouchPhase::Moved,
        ..Default::default()
    });
    settle(&view, &mut cx);
    let top = cx.debug_bounds("tile-f006.txt").expect("first visible tile").top();
    assert!(top < viewport.top() && top > viewport.top() - px(104.));

    cx.simulate_resize(size(px(1050.), px(500.)));
    settle(&view, &mut cx);
    let after = cx.debug_bounds("tile-f006.txt").expect("same path after reflow").top();
    assert_eq!(after, top, "resize preserves the path's pixel offset");
}

#[gpui::test]
fn icon_caption_reserves_a_line_and_off_removes_it(cx: &mut TestAppContext) {
    let root = TestRoot::new("icon-caption-config");
    for i in 0..4 {
        std::fs::write(root.join(format!("f{i}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open(cx, &root);
    let views = format!("[folder.\"{}\"]\nicon_caption = \"git.lines-changed\"\n", root.display());
    write_config(&view, &mut cx, "views.toml", &views);
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.icon_caption().map(str::to_owned)).as_deref(),
        Some("git.lines-changed")
    );
    let plain = px(crow_core::IconSize::Standard.metrics().tile_height);
    let with_caption =
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.debug_selector_bounds("tile-f0.txt", cx)).expect("tile");
    assert_eq!(with_caption.size.height, plain + px(18.), "the caption reserves one line on every tile");
    assert!(
        cx.update(|window, _| window.debug_bounds("caption-slot-f0.txt")).is_some(),
        "the reserved slot is blank while no provider answers"
    );

    cx.dispatch_action(crate::actions::IconCaptionOff);
    settle(&view, &mut cx);
    assert!(pane(&view, &cx).read_with(&cx, |pane, _| pane.icon_caption().is_none()));
    let without =
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.debug_selector_bounds("tile-f0.txt", cx)).expect("tile");
    assert_eq!(without.size.height, plain, "Off removes the reserved line");
    assert!(cx.update(|window, _| window.debug_bounds("caption-slot-f0.txt")).is_none());
    let text = std::fs::read_to_string(config_dir(&cx).join("views.toml")).unwrap();
    assert!(text.contains("icon_caption = \"off\""), "Off is an explicit override: {text}");
}

#[gpui::test]
fn icon_presets_glide_tiles_in_full_motion_and_snap_otherwise(cx: &mut TestAppContext) {
    let root = TestRoot::new("icon-preset-motion");
    for i in 0..40 {
        std::fs::write(root.join(format!("f{i:02}.txt")), "x").expect("create fixture");
    }
    for (mode, tracked) in [("full", true), ("low", false), ("off", false)] {
        let (view, mut cx) = open_sized(cx, &root, 840., 500.);
        set_motion(&mut cx, mode);
        cx.simulate_keystrokes("cmd-1");
        settle(&view, &mut cx);
        let pane = pane(&view, &cx);
        // Let the view-change glide finish so the capture is the settled grid.
        step_motion(&view, &mut cx, 300);
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let before = cx.debug_bounds("tile-f05.txt").expect("a visible tile");
        cx.dispatch_action(crate::actions::IconSizeCompact);
        let origin = pane.read_with(&cx, |pane, _| pane.reflow_origin(&root.join("f05.txt")));
        if tracked {
            assert_eq!(origin, Some(before), "{mode}: the glide starts where the last frame drew the tile");
        } else {
            assert!(origin.is_none(), "{mode}: no tile glide, the preset snaps");
        }
        let after = cx.debug_bounds("tile-f05.txt").expect("the destination tile is interactive at once");
        assert_ne!(after.size, before.size, "{mode}: the new preset is laid out immediately");
    }
}

#[gpui::test]
fn a_resize_that_changes_the_column_count_glides_the_tiles(cx: &mut TestAppContext) {
    let root = TestRoot::new("icon-resize-motion");
    for i in 0..40 {
        std::fs::write(root.join(format!("f{i:02}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open_sized(cx, &root, 840., 500.);
    set_motion(&mut cx, "full");
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    step_motion(&view, &mut cx, 300);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let pane = pane(&view, &cx);
    let before = cx.debug_bounds("tile-f05.txt").expect("a visible tile");
    // Same width: no reflow, no glide.
    cx.simulate_resize(size(px(840.), px(420.)));
    cx.run_until_parked();
    let same = pane.read_with(&cx, |pane, _| pane.view_motion_origin(&root.join("f05.txt")));
    assert_ne!(same, Some(before), "a height-only resize keeps the columns and does not glide");
    cx.simulate_resize(size(px(420.), px(420.)));
    cx.run_until_parked();
    let glide = pane.read_with(&cx, |pane, _| pane.reflow_origin(&root.join("f05.txt")));
    assert!(glide.is_some(), "fewer columns reflow the tiles from where they were");
}

#[gpui::test]
fn icon_view_transitions_track_the_same_paths(cx: &mut TestAppContext) {
    let root = fixture("icon-motion");
    let (view, mut cx) = open_sized(cx, &root, 840., 500.);
    set_motion(&mut cx, "full");
    let old = cx.debug_bounds("row-alpha").expect("alpha in list");
    cx.simulate_keystrokes("cmd-1");
    let pane = pane(&view, &cx);
    let tracked = pane
        .read_with(&cx, |pane, _| pane.view_motion_origin(&root.join("alpha")))
        .expect("the visible list row becomes a tile");
    assert_eq!(tracked.size.width, old.size.width, "the row's selection fill starts at the row bounds");
    assert!(
        pane.read_with(&cx, |pane, _| pane.view_motion_origin(&root.join("notes.txt"))).is_some(),
        "every visible path is matched"
    );
    let tile = cx.debug_bounds("tile-alpha").expect("the destination tile is interactive immediately");
    assert!(tile.size.width < old.size.width, "the destination hitbox is already its final tile");
    let selection = cx.update(|window, cx| {
        let shade = crate::style::active_selection(&cx.global::<Ui>().theme).into();
        let left = tile.left().scale(window.scale_factor());
        window.painted_quads().iter().any(|quad| quad.background == shade && quad.bounds.left() < left)
    });
    assert!(selection, "the fill is painted between the two layouts");
}

#[gpui::test]
fn an_icon_caption_comes_from_the_plugin_row_cache(cx: &mut TestAppContext) {
    use crow_core::{Descriptor, DescriptorSource, ExtensionId, ExtensionKind, LocalId, PluginId};
    let root = TestRoot::new("icon-caption-plugin");
    for i in 0..8 {
        std::fs::write(root.join(format!("f{i}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open(cx, &root);
    let id = ExtensionId::new(PluginId::parse("example.p3b").unwrap(), LocalId::parse("lines").unwrap());
    let descriptor =
        Descriptor::new(ExtensionKind::Column, id.clone(), "Lines".into(), DescriptorSource::Function("lines".into()));
    let mut snapshot = crate::plugins::PublishedSurfaces::default();
    snapshot.extensions.insert(
        id.clone(),
        crate::plugins::PublishedExtension {
            generation: 3,
            package: "P3B Fixture".into(),
            read_allowed: false,
            descriptor,
        },
    );
    cx.update(|_, cx| cx.global_mut::<crate::plugins::Plugins>().surfaces.publish_rows_for_test(snapshot));
    let views = format!("[folder.\"{}\"]\nicon_caption = \"{id}\"\n", root.display());
    write_config(&view, &mut cx, "views.toml", &views);
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);

    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.test_folder());
    let (scope, version, path) = folder.read_with(&cx, |folder, _| {
        let entry = folder.entries().iter().find(|entry| entry.name == "f0.txt").expect("f0");
        (
            crate::plugins::ScopeKey::Folder(folder.dir().to_path_buf()),
            folder.plugin_row_version(entry),
            entry.path.clone(),
        )
    });
    cx.update(|_, cx| {
        assert!(cx.global_mut::<crate::plugins::Plugins>().surfaces.insert_row_for_test(
            &id,
            &scope,
            &path,
            version,
            "22",
            Some("22 lines"),
        ));
    });
    pane(&view, &cx).update(&mut cx, |_, cx| cx.notify());
    settle(&view, &mut cx);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.icon_caption().map(str::to_owned)).as_deref(),
        Some(&*id.to_string())
    );
    let value = cx.update(|_, cx| crate::plugins::column_value(cx, &id, &scope, &path, version));
    assert_eq!(value.map(|value| (value.title, value.text)), Some(("Lines".into(), "22".into())));
    assert!(
        cx.update(|window, _| window.debug_bounds("caption-text-f0.txt")).is_some(),
        "the returned cell fills the reserved line"
    );
    let labels = cx.update(|window, _| {
        window
            .debug_interactive_elements()
            .unwrap_or(&[])
            .iter()
            .filter_map(|element| element.label.clone())
            .collect::<Vec<_>>()
    });
    assert!(
        labels.iter().any(|label| label.contains("22 lines") && label.contains("f0.txt")),
        "VoiceOver hears the cell's spoken value: {labels:?}"
    );

    folder.update(&mut cx, |folder, cx| {
        let mut entries = folder.entries().as_ref().clone();
        let changed = entries.iter_mut().find(|entry| entry.name == "f1.txt").expect("f1");
        changed.size += 1;
        let path = changed.path.clone();
        let stats = [(path.clone(), Some(changed.clone()))];
        folder.replace_entries_for_test(entries, Some(&stats), cx);
        cx.emit(crate::folder::FolderEvent::WatcherApplied { paths: vec![path] });
    });
    settle(&view, &mut cx);
    assert!(
        cx.debug_bounds("caption-text-f0.txt").is_some(),
        "a watcher update to another path keeps the ready caption visible"
    );

    // The configured id stays while the provider goes away; only the value clears.
    cx.update(|_, cx| {
        cx.global_mut::<crate::plugins::Plugins>()
            .surfaces
            .publish_rows_for_test(crate::plugins::PublishedSurfaces::default())
    });
    pane(&view, &cx).update(&mut cx, |_, cx| cx.notify());
    settle(&view, &mut cx);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.icon_caption().map(str::to_owned)).as_deref(),
        Some(&*id.to_string())
    );
    assert!(cx.update(|window, _| window.debug_bounds("caption-slot-f0.txt")).is_some(), "the slot stays reserved");
    assert!(cx.update(|window, _| window.debug_bounds("caption-text-f0.txt")).is_none(), "the value clears");
}

#[gpui::test]
fn icon_view_shares_typing_rename_menus_and_the_vim_switch(cx: &mut TestAppContext) {
    let root = fixture("icon-interactions");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("b");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"), "typing selects by name");

    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, _| pane.mode()), ViewMode::Icons);
    cx.simulate_keystrokes("right");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "arrows select tiles");
    cx.simulate_keystrokes("enter");
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.renaming_path()),
        Some(root.join("notes.txt")),
        "Return renames the focused tile"
    );
    cx.simulate_keystrokes("escape");
    assert!(pane(&view, &cx).read_with(&cx, |pane, _| pane.renaming_path()).is_none());

    let tile = view.read_with(&cx, |window, cx| window.debug_selector_bounds("tile-alpha", cx)).expect("alpha tile");
    let modifiers = gpui::Modifiers::default();
    cx.simulate_mouse_down(tile.center(), gpui::MouseButton::Right, modifiers);
    cx.simulate_mouse_up(tile.center(), gpui::MouseButton::Right, modifiers);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.context_menu()),
        Some(crate::context_menu::MenuKind::Items)
    );
    pane(&view, &cx).update_in(&mut cx, |pane, window, cx| pane.choose_context_item(None, window, cx));
    cx.run_until_parked();
    assert!(pane(&view, &cx).read_with(&cx, |pane, _| pane.context_menu().is_none()));

    // The Finder shortcut works from the Vim layer too.
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("cmd-2");
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, _| pane.mode()), ViewMode::List);
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, _| pane.mode()), ViewMode::Icons);
}

#[gpui::test]
fn focus_and_tab_changes_cancel_a_marquee(cx: &mut TestAppContext) {
    let root = TestRoot::new("icon-marquee-focus");
    for i in 0..12 {
        std::fs::write(root.join(format!("f{i}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open_sized(cx, &root, 700., 800.);
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-shift-p");
    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    let list = cx.debug_bounds("file-list").expect("icon viewport");
    let tile = |cx: &VisualTestContext, name: &str| {
        view.read_with(cx, |window, cx| window.debug_selector_bounds(&format!("tile-{name}"), cx)).expect("tile")
    };
    let f0 = tile(&cx, "f0.txt").center();
    let f11 = tile(&cx, "f11.txt");
    let start = gpui::point(list.right() - px(2.), f11.bottom() - px(4.));
    let modifiers = gpui::Modifiers::default();

    cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(f0, Some(gpui::MouseButton::Left), modifiers);
    assert!(pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_active()));
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    assert!(
        !pane(&view, &cx).read_with(&cx, |pane, _| pane.marquee_active()),
        "moving focus to the sidebar restores and releases the drag"
    );
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_names(cx)),
        vec!["f0.txt"],
        "the starting selection returns"
    );

    let old = pane(&view, &cx);
    old.update_in(&mut cx, |pane, window, cx| {
        window.focus(pane.focus_handle(), cx);
    });
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(f0, Some(gpui::MouseButton::Left), modifiers);
    assert!(old.read_with(&cx, |pane, _| pane.marquee_active()));
    cx.simulate_keystrokes("cmd-t");
    settle(&view, &mut cx);
    assert!(!old.read_with(&cx, |pane, _| pane.marquee_active()), "switching tabs releases the old pane's drag");
}

#[gpui::test]
fn view_per_folder_off_keeps_the_window_view(cx: &mut TestAppContext) {
    let root = fixture("views-locked");
    let (view, mut cx) = open(cx, &root);
    let mode = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.mode());
    write_config(&view, &mut cx, "settings.toml", "view_per_folder = false\n");
    let views = format!("[folder.\"{}\"]\nview = \"columns\"\n", root.join("beta").display());
    write_config(&view, &mut cx, "views.toml", &views);

    pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(root.join("beta"), cx));
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::List, "the folder's own view is ignored");

    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::Columns);
    let text = std::fs::read_to_string(config_dir(&cx).join("views.toml")).unwrap();
    assert_eq!(text, views, "Cmd-3 saves nothing");

    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root);
    assert_eq!(mode(&cx), ViewMode::Columns, "going back keeps the window's view");

    cx.simulate_keystrokes("cmd-t");
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::Columns, "a new tab copies its window");

    cx.simulate_keystrokes("cmd-2");
    settle(&view, &mut cx);
    write_config(&view, &mut cx, "settings.toml", "view_per_folder = true\n");
    pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(root.join("beta"), cx));
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::Columns, "turned back on, folders decide again");
}

#[gpui::test]
fn scope_hooks_follow_tab_and_search_transitions(cx: &mut TestAppContext) {
    let root = fixture("scope-transitions");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-t");
    settle(&view, &mut cx);
    cx.update(|_, cx| cx.global_mut::<crate::plugins::Plugins>().surfaces.clear_hooks_for_test());
    cx.simulate_keystrokes("ctrl-tab");
    settle(&view, &mut cx);
    assert!(
        cx.read(|cx| cx.global::<crate::plugins::Plugins>().surfaces.queued_scope_hooks()) > 0,
        "switching tabs announces the active folder even when both tabs show it"
    );

    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    cx.update(|_, cx| cx.global_mut::<crate::plugins::Plugins>().surfaces.clear_hooks_for_test());
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(
        cx.read(|cx| cx.global::<crate::plugins::Plugins>().surfaces.queued_scope_hooks()) > 0,
        "closing search announces the pane's folder again"
    );
}

#[gpui::test]
fn toolbar_view_buttons_switch_views(cx: &mut TestAppContext) {
    let root = fixture("toolbar-views");
    let (view, mut cx) = open(cx, &root);
    let mode = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.mode());
    assert_eq!(mode(&cx), ViewMode::List);
    let columns = cx.debug_bounds("view-columns").expect("columns button");
    cx.simulate_click(columns.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::Columns);
    let list = cx.debug_bounds("view-list").expect("list button");
    cx.simulate_click(list.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::List);
}

#[gpui::test]
fn the_chevrons_hide_the_left_and_right_sidebars(cx: &mut TestAppContext) {
    let root = fixture("sidebar-chevrons");
    let (view, mut cx) = open(cx, &root);
    let right_visible = |cx: &VisualTestContext| view.read_with(cx, |window, cx| window.info.read(cx).visible());
    assert!(!cx.read(|cx| cx.global::<Ui>().sidebar_hidden), "the left sidebar starts shown");
    assert!(right_visible(&cx), "the right sidebar starts shown");
    let left = cx.debug_bounds("hide-left-sidebar").expect("a chevron in the left sidebar");
    cx.simulate_click(left.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(cx.read(|cx| cx.global::<Ui>().sidebar_hidden), "its chevron hides the left sidebar");
    let right = cx.debug_bounds("hide-right-sidebar").expect("a chevron in the right sidebar");
    cx.simulate_click(right.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(!right_visible(&cx), "its chevron hides the right sidebar");
    let show_right =
        cx.debug_bounds("show-right-sidebar").expect("a button in the toolbar brings the right sidebar back");
    cx.simulate_click(show_right.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(right_visible(&cx), "the toolbar button shows the right sidebar");
    // Let both slides finish so the bounds are the resting ones.
    step_motion(&view, &mut cx, 600);
    cx.update(|window, _| window.refresh());
    settle(&view, &mut cx);
    let show_left = cx.debug_bounds("show-left-sidebar").expect("a button in the toolbar brings the left sidebar back");
    cx.simulate_click(show_left.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(!cx.read(|cx| cx.global::<Ui>().sidebar_hidden), "the toolbar button shows the left sidebar");
}

#[gpui::test]
fn gallery_mode_keeps_selection_filter_and_returns(cx: &mut TestAppContext) {
    let root = fixture("gallery-mode");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    let mode = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.mode());
    let names = |cx: &VisualTestContext| rows(&view, cx).into_iter().map(|(name, _)| name).collect::<Vec<_>>();

    cx.simulate_keystrokes("down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"));
    cx.simulate_keystrokes("cmd-4");
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::Gallery);
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"), "the cursor survives the switch");
    assert!(cx.debug_bounds("gallery-rail").is_some(), "rail is laid out");
    assert!(cx.debug_bounds("gallery-preview").is_some(), "preview is laid out");
    let selectors = pane(&view, &cx).read_with(&cx, |p, cx| p.debug_selectors(cx));
    assert!(
        cx.debug_bounds("gallery-row-name-beta").is_some(),
        "the cursor row is mounted: rail={:?} rows={:?}/{:?} selectors={selectors:?}",
        cx.debug_bounds("gallery-rail"),
        cx.debug_bounds("gallery-row-beta"),
        cx.debug_bounds("gallery-row-alpha")
    );
    let text = std::fs::read_to_string(config_dir(&cx).join("views.toml")).unwrap();
    assert!(text.contains("view = \"gallery\""), "Cmd-4 is remembered for the folder: {text}");

    // The filter travels through Gallery and back.
    cx.simulate_keystrokes("/");
    cx.simulate_input("bet");
    settle(&view, &mut cx);
    assert_eq!(names(&cx), vec!["beta"]);
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert_eq!(names(&cx), vec!["alpha", "beta", "notes.txt"]);

    // Icons and List still project their own rows, with the same cursor.
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::Icons);
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"));
    cx.simulate_keystrokes("cmd-2");
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::List);
    assert_eq!(names(&cx), vec!["alpha", "beta", "notes.txt"]);
}

#[gpui::test]
fn gallery_shows_the_same_text_preview_pipeline(cx: &mut TestAppContext) {
    let root = fixture("gallery-preview-text");
    std::fs::write(root.join("code.rs"), "pub fn main() {\n    let n = 42; // note\n}\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down down cmd-4");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("code.rs"));
    wait_for_selector(&view, &mut cx, "preview-code-line-0");
    assert!(cx.debug_bounds("preview-code-line-2").is_some(), "all three lines are numbered in the gallery cell");
    assert!(cx.debug_bounds("gallery-cell-code.rs").is_some(), "the preview belongs to the selected file");
}

#[gpui::test]
fn gallery_divider_resizes_the_rail_and_double_click_resets_it(cx: &mut TestAppContext) {
    let root = fixture("gallery-divider");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    cx.simulate_keystrokes("cmd-4");
    settle(&view, &mut cx);
    let modifiers = gpui::Modifiers::default();
    let rail = |cx: &mut VisualTestContext| cx.debug_bounds("gallery-rail").expect("rail").size.width;
    let before = rail(&mut cx);
    let start = cx.debug_bounds("gallery-divider").expect("divider").center();
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(start + gpui::point(px(-20.), px(0.)), Some(gpui::MouseButton::Left), modifiers);
    cx.simulate_mouse_up(start + gpui::point(px(-20.), px(0.)), gpui::MouseButton::Left, modifiers);
    settle(&view, &mut cx);
    assert_eq!(rail(&mut cx), before - px(20.), "the rail follows the pointer");
    let far = start + gpui::point(px(2000.), px(0.));
    let divider = cx.debug_bounds("gallery-divider").expect("divider").center();
    cx.simulate_mouse_down(divider, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(far, Some(gpui::MouseButton::Left), modifiers);
    cx.simulate_mouse_up(far, gpui::MouseButton::Left, modifiers);
    settle(&view, &mut cx);
    let widest = rail(&mut cx);
    assert!(widest > before && widest < px(1280.) - px(200.) + px(1.), "the preview keeps room: {widest:?}");
    let divider = cx.debug_bounds("gallery-divider").expect("divider").center();
    cx.simulate_event(gpui::MouseDownEvent {
        position: divider,
        modifiers,
        button: gpui::MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_mouse_up(divider, gpui::MouseButton::Left, modifiers);
    settle(&view, &mut cx);
    assert_eq!(rail(&mut cx), before, "a double click restores the default width");
}

#[gpui::test]
fn gallery_drops_out_of_order_pair_replies(cx: &mut TestAppContext) {
    let root = fixture("gallery-stale");
    let alpha = root.join("alpha");
    let beta = root.join("beta");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    let timeout = std::time::Duration::from_secs(5);

    // Alpha's initial preview is loaded. Hold its next request and force one by
    // moving the cursor away and back.
    let alpha_hold = crate::preview::test_hold::install(alpha.clone());
    cx.simulate_keystrokes("cmd-4");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down up");
    settle(&view, &mut cx);
    alpha_hold.0.recv_timeout(timeout).expect("the alpha load starts");

    // Exactly two selected: the second cell starts its own beta request.
    let beta_hold = crate::preview::test_hold::install(beta.clone());
    let beta_row = cx.debug_bounds("gallery-row-beta").expect("beta row");
    cx.simulate_click(beta_row.center(), gpui::Modifiers { platform: true, ..Default::default() });
    settle(&view, &mut cx);
    beta_hold.0.recv_timeout(timeout).expect("the beta load starts");
    assert!(cx.debug_bounds("gallery-cell-alpha").is_some());
    assert!(cx.debug_bounds("gallery-cell-beta").is_some());

    // A third selection collapses to one cell and replaces both targets.
    let notes = cx.debug_bounds("gallery-row-notes.txt").expect("notes row");
    cx.simulate_click(notes.center(), gpui::Modifiers { platform: true, ..Default::default() });
    settle(&view, &mut cx);
    wait_for_selector(&view, &mut cx, "gallery-cell-notes.txt");

    // Release the stale cells out of order, newest target already on screen.
    beta_hold.1.send(()).ok();
    alpha_hold.1.send(()).ok();
    cx.run_until_parked();
    cx.update(|window, cx| window.simulate_next_frame(cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("gallery-cell-notes.txt").is_some(), "the live selection stays");
    assert!(cx.debug_bounds("gallery-cell-alpha").is_none(), "no stale alpha media");
    assert!(cx.debug_bounds("gallery-cell-beta").is_none(), "no stale beta media");
}

#[gpui::test]
fn gallery_folder_preview_samples_children_and_states(cx: &mut TestAppContext) {
    let root = fixture("gallery-folders");
    for i in 0..20 {
        std::fs::write(root.join(format!("many-{i:02}.txt")), "").expect("create fixture");
    }
    std::fs::create_dir_all(root.join("many")).expect("create fixture");
    for i in 0..20 {
        std::fs::write(root.join(format!("many/child-{i:02}.txt")), "").expect("create fixture");
    }
    std::fs::create_dir_all(root.join("locked")).expect("create fixture");
    std::fs::write(root.join("locked/inside.txt"), "").expect("create fixture");
    let locked = root.join("locked");
    let mut permissions = std::fs::metadata(&locked).expect("stat").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o000);
    std::fs::set_permissions(&locked, permissions).expect("lock folder");

    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    cx.simulate_keystrokes("cmd-4");
    settle(&view, &mut cx);

    // alpha has one child: the sample is complete and shows it.
    wait_for_selector(&view, &mut cx, "gallery-sample-inner");
    assert!(cx.debug_bounds("gallery-sample-complete").is_some(), "one child is a complete sample");

    // beta is empty.
    cx.simulate_keystrokes("down");
    wait_for_selector(&view, &mut cx, "gallery-sample-empty");

    // many has more children than the sample cap.
    cx.simulate_keystrokes("down down");
    wait_for_selector(&view, &mut cx, "gallery-sample-partial");
    let (shown, partial) =
        pane(&view, &cx).read_with(&cx, |pane, _| pane.gallery_sample_summary()).expect("the folder sample is ready");
    assert_eq!(shown, 12, "the sample shows the capped number of children");
    assert!(partial, "more children exist than the sample read");

    // A folder whose root cannot be listed is a distinct state.
    cx.simulate_keystrokes("up");
    wait_for_selector(&view, &mut cx, "gallery-sample-error");

    let mut permissions = std::fs::metadata(&locked).expect("stat").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o700);
    std::fs::set_permissions(&locked, permissions).expect("unlock folder");
}

#[gpui::test]
fn gallery_folder_sample_respects_cloud_eligibility(cx: &mut TestAppContext) {
    let root = fixture("gallery-cloud-folder");
    let alpha = root.join("alpha");
    let options = WindowOptions::default();
    let (view, mut cx) = open_with_before(cx, &root, options, move |cx| {
        crate::cloud_status::set_test_status(cx, alpha, crow_fs::CloudStatus::NotDownloaded);
    });
    cx.simulate_keystrokes("cmd-4");
    settle(&view, &mut cx);
    wait_for_selector(&view, &mut cx, "gallery-sample-unavailable");
    assert!(cx.debug_bounds("gallery-sample-inner").is_none(), "a placeholder folder is not enumerated");
}

#[gpui::test]
fn gallery_selection_transitions_keep_the_pair_in_rail_order(cx: &mut TestAppContext) {
    let root = fixture("gallery-transitions");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    cx.simulate_keystrokes("cmd-4 cmd-shift-p");
    settle(&view, &mut cx);

    // Three selected: one preview for the cursor.
    cx.simulate_keystrokes("cmd-a");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("gallery-cell-alpha").is_some());
    assert!(cx.debug_bounds("gallery-cell-beta").is_none(), "three or more follows the cursor");

    // Remove notes from the selection: alpha and beta compare, in rail order.
    let notes = cx.debug_bounds("gallery-row-notes.txt").expect("notes row");
    cx.simulate_click(notes.center(), gpui::Modifiers { platform: true, ..Default::default() });
    settle(&view, &mut cx);
    let alpha = cx.debug_bounds("gallery-cell-alpha").expect("alpha cell");
    let beta = cx.debug_bounds("gallery-cell-beta").expect("beta cell");
    assert!(alpha.left() < beta.left(), "the pair follows rail order");

    // One selected: back to a single preview, then the pair again.
    let beta_row = cx.debug_bounds("gallery-row-beta").expect("beta row");
    cx.simulate_click(beta_row.center(), gpui::Modifiers { platform: true, ..Default::default() });
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("gallery-cell-alpha").is_some());
    assert!(cx.debug_bounds("gallery-cell-beta").is_none());
    cx.simulate_click(beta_row.center(), gpui::Modifiers { platform: true, ..Default::default() });
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("gallery-cell-beta").is_some());
}

#[gpui::test]
fn gallery_home_end_and_horizontal_arrows_move_the_rail(cx: &mut TestAppContext) {
    let root = fixture("gallery-keys");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-4");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("end");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
    cx.simulate_keystrokes("home");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));
    cx.simulate_keystrokes("right down left up");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "Left and Right are row-motion aliases");
}

#[gpui::test]
fn gallery_uses_finder_cmd_4_in_the_vim_layer(cx: &mut TestAppContext) {
    let root = fixture("gallery-vim");
    let (view, mut cx) = open(cx, &root);
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("cmd-4");
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, _| p.mode()), ViewMode::Gallery);
    cx.simulate_keystrokes("j");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"), "j moves the rail");
}

#[gpui::test]
fn gallery_compares_two_entries_side_by_side_or_stacked(cx: &mut TestAppContext) {
    let root = fixture("gallery-compare");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    cx.simulate_keystrokes("cmd-4 cmd-shift-p");
    settle(&view, &mut cx);
    let beta = cx.debug_bounds("gallery-row-beta").expect("beta row");
    cx.simulate_click(beta.center(), gpui::Modifiers { platform: true, ..Default::default() });
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.selected_paths(cx).len()), 2);
    let alpha = cx.debug_bounds("gallery-cell-alpha").expect("left cell");
    let beta = cx.debug_bounds("gallery-cell-beta").expect("right cell");
    assert_eq!(alpha.top(), beta.top(), "a wide window puts the pair side by side");
    assert!(alpha.right() <= beta.left(), "{alpha:?} {beta:?}");
}

#[gpui::test]
fn gallery_stacks_a_pair_in_a_narrow_window(cx: &mut TestAppContext) {
    let root = fixture("gallery-compare-narrow");
    let (view, mut cx) = open_sized(cx, &root, 640., 800.);
    cx.simulate_keystrokes("cmd-4 cmd-shift-p");
    settle(&view, &mut cx);
    let beta = cx.debug_bounds("gallery-row-beta").expect("beta row");
    cx.simulate_click(beta.center(), gpui::Modifiers { platform: true, ..Default::default() });
    settle(&view, &mut cx);
    let alpha = cx.debug_bounds("gallery-cell-alpha").expect("first cell");
    let beta = cx.debug_bounds("gallery-cell-beta").expect("second cell");
    assert!(alpha.bottom() <= beta.top(), "a narrow window stacks the pair: {alpha:?} {beta:?}");
    cx.simulate_keystrokes("cmd-i");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("info-body").is_some());
    let alpha = cx.debug_bounds("gallery-cell-alpha").expect("first cell with Info open");
    assert!(alpha.size.width >= px(120.), "Info leaves room for the preview: {alpha:?}");
}

#[gpui::test]
fn gallery_preserves_the_sidebar_edge_with_info_open(cx: &mut TestAppContext) {
    let root = fixture("gallery-sidebar-edge");
    for (width, preferred) in [(640., 210), (760., 350), (760., 470)] {
        let (view, mut cx) = open_sized(cx, &root, width, 500.);
        write_config(
            &view,
            &mut cx,
            "settings.toml",
            &format!("motion = \"off\"\n[window]\nsidebar_width = {preferred}\n"),
        );
        cx.simulate_keystrokes("cmd-i");
        settle(&view, &mut cx);
        let edge = cx.debug_bounds("toolbar").unwrap().left();
        assert_eq!(edge, px(preferred as f32));
        let search = cx.debug_bounds("toolbar-search").unwrap();
        assert!(search.right() <= px(width), "Search fits in List: {search:?}");
        let path_edge = cx.debug_bounds("path-bar").unwrap().left();
        cx.simulate_keystrokes("cmd-4");
        settle(&view, &mut cx);
        assert_eq!(cx.debug_bounds("toolbar").unwrap().left(), edge);
        assert_eq!(cx.debug_bounds("path-bar").unwrap().left(), path_edge);
        assert_eq!(cx.debug_bounds("toolbar-search"), Some(search), "Gallery keeps Search in the same place");
        let rail = cx.debug_bounds("gallery-rail").unwrap();
        let preview = cx.debug_bounds("gallery-preview").unwrap();
        assert_eq!(rail.left(), edge);
        assert!(rail.right() <= preview.left());
        assert!(preview.right() <= cx.debug_bounds("info-body").unwrap().left());
        cx.simulate_keystrokes("cmd-2");
        settle(&view, &mut cx);
        assert_eq!(cx.debug_bounds("toolbar").unwrap().left(), edge);
    }
}

#[gpui::test]
fn gallery_rows_use_the_rail_width_and_scroll_to_home_and_end(cx: &mut TestAppContext) {
    let root = fixture("gallery-rail-width");
    for i in 0..100 {
        std::fs::write(root.join(format!("file-{i:03}.txt")), "").unwrap();
    }
    let (view, mut cx) = open_sized(cx, &root, 1280., 520.);
    cx.simulate_keystrokes("cmd-4");
    settle(&view, &mut cx);
    let rail = cx.debug_bounds("gallery-rail").expect("rail");
    let beta = cx.debug_bounds("gallery-row-beta").expect("beta row");
    let name = cx.debug_bounds("gallery-row-name-beta").expect("beta name");
    assert!(beta.left() >= rail.left() + px(8.));
    assert!(beta.right() >= rail.right() - px(10.), "row fills the rail between the gutters");
    assert!(name.left() >= beta.left() + px(38.), "filename leaves room for the inset thumbnail");
    cx.simulate_click(gpui::point(rail.right() - px(12.), beta.center().y), gpui::Modifiers::default());
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"));
    cx.simulate_keystrokes("end");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("gallery-row-notes.txt").is_some());
    cx.simulate_keystrokes("home");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("gallery-row-alpha").is_some());
}

#[gpui::test]
fn folder_view_motion_matches_visible_paths_and_keeps_keys_live(cx: &mut TestAppContext) {
    let root = fixture("view-morph");
    for i in 0..100 {
        std::fs::write(root.join(format!("file-{i:03}.txt")), "").unwrap();
    }
    let (view, mut cx) = open_sized(cx, &root, 840., 500.);
    set_motion(&mut cx, "full");
    let old = cx.debug_bounds("row-alpha").expect("alpha in list");
    let old_fill = cx.debug_bounds("glide").expect("the visible selection before the change");
    cx.simulate_keystrokes("cmd-3");
    let p = pane(&view, &cx);
    let tracked = p.read_with(&cx, |pane, _| pane.view_motion_origin(&root.join("alpha"))).expect("visible match");
    assert_eq!(tracked, old_fill);
    assert!(p.read_with(&cx, |pane, _| pane.view_motion_origin(&root.join("file-099.txt"))).is_none());
    let row = cx.debug_bounds("column-0-row-alpha").expect("the destination is interactive immediately");
    assert!(row.top() < old.top(), "the column hitbox is already in its final place");
    let selection = cx.update(|window, cx| {
        let shade = crate::style::active_selection(&cx.global::<Ui>().theme).into();
        let top = row.top().scale(window.scale_factor());
        let width = row.size.width.scale(window.scale_factor());
        window
            .painted_quads()
            .iter()
            .any(|quad| quad.background == shade && quad.bounds.top() > top && quad.bounds.size.width > width)
    });
    assert!(selection, "the selection is painted between the two layouts");

    cx.simulate_keystrokes("cmd-2 cmd-3 cmd-2 down");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"));
    assert_eq!(p.read_with(&cx, |pane, _| pane.mode()), ViewMode::List);
    let persisted = crow_core::load_views(&config_dir(&cx), &crow_core::home()).unwrap();
    assert_eq!(persisted.resolve(&root).view.0, ViewMode::List);
}

#[gpui::test]
fn opening_a_child_column_reveals_its_body_in_the_existing_slot(cx: &mut TestAppContext) {
    let root = fixture("column-reveal");
    let (view, mut cx) = open_sized(cx, &root, 1280., 700.);
    set_motion(&mut cx, "full");
    cx.simulate_keystrokes("cmd-3 down down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
    let parent = cx.debug_bounds("column-0").expect("parent column");
    cx.simulate_keystrokes("up");
    let child = cx.debug_bounds("column-1").expect("the child has its final width");
    let body = cx.debug_bounds("column-reveal-content-1").expect("the child starts its reveal");
    assert_eq!(cx.debug_bounds("column-0"), Some(parent));
    assert!(body.left() < child.left() && body.left() >= child.left() - px(8.));
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"));
}

#[gpui::test]
fn band_drag_starts_the_move_but_toolbar_controls_do_not(cx: &mut TestAppContext) {
    let root = fixture("band-drag");
    let (_view, mut cx) = open(cx, &root);
    let drag = cx.debug_bounds("band-drag").expect("the band's drag surface");
    // The right end of the title's box is empty band, not the title text.
    let empty = gpui::point(drag.right() - px(24.), drag.center().y);
    cx.simulate_mouse_down(empty, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_up(empty, gpui::MouseButton::Left, gpui::Modifiers::default());
    let moves = |cx: &mut VisualTestContext| {
        effect_calls(cx).into_iter().filter(|call| matches!(call, crate::effects::Call::StartWindowMove)).count()
    };
    assert_eq!(moves(&mut cx), 1, "a press on the band's empty area starts the window move");

    let back = cx.debug_bounds("back").expect("Back");
    cx.simulate_mouse_down(back.center(), gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_up(back.center(), gpui::MouseButton::Left, gpui::Modifiers::default());
    assert_eq!(moves(&mut cx), 0, "a press on a toolbar button never moves the window");

    // A double-click is the system's titlebar action (zoom, minimize or nothing).
    cx.simulate_event(gpui::MouseDownEvent {
        button: gpui::MouseButton::Left,
        position: empty,
        modifiers: gpui::Modifiers::default(),
        click_count: 2,
        first_mouse: false,
    });
    let doubled = effect_calls(&mut cx)
        .into_iter()
        .filter(|call| matches!(call, crate::effects::Call::TitlebarDoubleClick))
        .count();
    assert_eq!(doubled, 1, "a double-click on the band asks for the titlebar action");
}

#[gpui::test]
fn back_button_tooltip_names_the_folder(cx: &mut TestAppContext) {
    let root = fixture("back-tooltip");
    let executor = cx.executor();
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    let back = view.read_with(&cx, |w, cx| {
        w.pane().read(cx).back_target().and_then(|location| location.as_folder()).map(Path::to_path_buf)
    });
    assert_eq!(back.as_deref(), Some(&*root), "Back points at the folder we came from");

    let bounds = cx.debug_bounds("back").expect("the back button is laid out");
    cx.simulate_mouse_move(bounds.center(), None, gpui::Modifiers::default());
    executor.advance_clock(std::time::Duration::from_millis(600));
    cx.run_until_parked();
    cx.simulate_mouse_move(bounds.center(), None, gpui::Modifiers::default());
    assert!(cx.debug_bounds("tooltip").is_some(), "the tooltip is drawn after the 500 ms delay");
}

#[gpui::test]
fn path_bar_segments_navigate_as_history_steps(cx: &mut TestAppContext) {
    let root = fixture("path-bar");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));

    // The bar ends in the selected item, so its first segment is `/`'s own entry.
    let bounds = cx.debug_bounds("path-segment-0").expect("path bar segment is laid out");
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), PathBuf::from("/"), "clicking a segment opens that folder");
    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"), "and it left a history step to go back to");
}

/// The bar's data for the current frame.
fn bar_state(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) -> BarState {
    let window = cx.update(|_, cx| cx.windows()[0]);
    cx.update_window(window, |_, window, cx| view.read(cx).bar_state(window, cx)).expect("read the bar")
}

fn primary_text(state: &BarState) -> String {
    match &state.primary {
        Primary::Pending(text) => (*text).to_owned(),
        Primary::Message(text) => text.to_string(),
        Primary::Running(running) => format!("{} — {}", running.label, running.detail),
        Primary::Hints(_) => String::new(),
    }
}

fn hint_labels(state: &BarState) -> Vec<String> {
    match &state.primary {
        Primary::Hints(hints) => hints.iter().map(|hint| hint.label.to_owned()).collect(),
        _ => Vec::new(),
    }
}

fn hint_keys(state: &BarState) -> Vec<String> {
    match &state.primary {
        Primary::Hints(hints) => hints.iter().map(|hint| hint.keys.to_string()).collect(),
        _ => Vec::new(),
    }
}

#[gpui::test]
fn hints_follow_focus(cx: &mut TestAppContext) {
    let root = fixture("bar-hints-focus");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));

    let state = bar_state(&view, &mut cx);
    assert_eq!(hint_labels(&state), ["filter"], "⌘F and ⌘K live on the toolbar");
    assert_eq!(hint_keys(&state), ["/"]);

    cx.simulate_keystrokes("/");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert_eq!(hint_labels(&state), ["to matches", "clear", "search deeper"]);
    assert_eq!(hint_keys(&state), ["↩", "esc", "⌘F"]);

    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert_eq!(hint_labels(&state), ["groups", "to list", "reorder", "remove"]);
    assert_eq!(hint_keys(&state), ["⌥↑↓", "⇥→", "⌥⌘↑↓", "⌘⌫"]);

    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("a");
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert_eq!(hint_labels(&state), ["open", "reveal", "Quick Look"]);
    assert_eq!(hint_keys(&state), ["↩", "⌘R", "Space"]);
}

#[gpui::test]
fn sidebar_hints_at_1280_show_groups_and_the_right_arrow(cx: &mut TestAppContext) {
    let root = fixture("bar-hints-sidebar-1280");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);

    let state = bar_state(&view, &mut cx);
    assert_eq!(hint_labels(&state), ["groups", "to list", "reorder", "remove"]);
    assert_eq!(hint_keys(&state), ["⌥↑↓", "⇥→", "⌥⌘↑↓", "⌘⌫"]);
}

#[gpui::test]
fn vim_layer_hints_use_the_vim_context(cx: &mut TestAppContext) {
    let root = fixture("bar-hints-vim");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));
    use_vim(&view, &mut cx);

    let state = bar_state(&view, &mut cx);
    assert_eq!(hint_labels(&state), ["filter"]);
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert_eq!(hint_labels(&state), ["groups", "to list", "reorder", "remove"]);
    assert_eq!(hint_keys(&state), ["⌥↑↓", "⇥l", "⌥⌘↑↓", "⌘⌫"], "the Vim layer's l opens the list");

    cx.simulate_keystrokes("tab m");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert!(matches!(state.primary, Primary::Pending(_)), "the mark prompt replaces hints");
    assert!(hint_labels(&state).is_empty());
}

#[gpui::test]
fn idle_hints_retire_after_three_uses(cx: &mut TestAppContext) {
    let root = fixture("bar-hints-retire");
    let (view, mut cx) = open(cx, &root);
    for _ in 0..3 {
        cx.simulate_keystrokes("/");
        cx.simulate_keystrokes("escape");
        settle(&view, &mut cx);
    }
    let state = bar_state(&view, &mut cx);
    assert!(hint_labels(&state).is_empty(), "the used hint retired");

    cx.simulate_keystrokes("/");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert_eq!(hint_labels(&state), ["to matches", "clear", "search deeper"], "focus hints never retire");
}

#[gpui::test]
fn retired_hints_stay_retired_after_reload(cx: &mut TestAppContext) {
    let root = fixture("bar-hints-reload");
    let (view, mut cx) = open(cx, &root);
    for _ in 0..3 {
        cx.simulate_keystrokes("/");
        cx.simulate_keystrokes("escape");
        settle(&view, &mut cx);
    }
    cx.update(|_, cx| crate::usage::reload_from_disk(cx));
    write_config(&view, &mut cx, "settings.toml", "theme = \"system\"\n");
    let state = bar_state(&view, &mut cx);
    assert!(hint_labels(&state).is_empty(), "the count came back from usage.json");
}

#[gpui::test]
fn hints_always_never_retire(cx: &mut TestAppContext) {
    let root = fixture("bar-hints-always");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "settings.toml", "hints = \"always\"\n");
    for _ in 0..3 {
        cx.simulate_keystrokes("/");
        cx.simulate_keystrokes("escape");
        settle(&view, &mut cx);
    }
    let state = bar_state(&view, &mut cx);
    assert_eq!(hint_labels(&state), ["filter"]);
}

#[gpui::test]
fn hints_off_hides_every_hint(cx: &mut TestAppContext) {
    let root = fixture("bar-hints-off");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "settings.toml", "keymap = \"vim\"\nhints = \"off\"\n");
    let state = bar_state(&view, &mut cx);
    assert!(hint_labels(&state).is_empty());

    cx.simulate_keystrokes("m");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert!(matches!(state.primary, Primary::Pending(_)), "the mark prompt is not a hint");
}

#[gpui::test]
fn error_drops_hints(cx: &mut TestAppContext) {
    let root = fixture("bar-hints-error");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "views.toml", "[defaults]\nsort = \"colour\"\n");
    let state = bar_state(&view, &mut cx);
    assert!(hint_labels(&state).is_empty(), "no hints beside the error token");
    assert!(state.error.is_some());
}

#[gpui::test]
fn overlay_hides_hints(cx: &mut TestAppContext) {
    let root = fixture("bar-hints-overlay");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);
    assert!(hint_labels(&bar_state(&view, &mut cx)).is_empty());
}

/// Install a running operation in the app-wide coordinator.
fn inject_running(cx: &mut VisualTestContext) {
    cx.update(|_, cx| {
        crate::operations::test_active_in(
            cx,
            Request::Trash { paths: std::sync::Arc::from([PathBuf::from("/tmp/crow-bar")]) },
            crate::operations::JobPhase::Running,
            crow_fs::ops::Progress { done_items: 1, total_items: 2, total_bytes: 0, ..Default::default() },
        );
        cx.refresh_windows();
    });
    cx.run_until_parked();
}

/// Clear the synthesized operation between checks.
fn clear_running(cx: &mut VisualTestContext) {
    cx.update(|_, cx| crate::operations::test_clear(cx));
}

#[gpui::test]
fn cancel_button_sets_the_cancel_flag(cx: &mut TestAppContext) {
    let root = fixture("bar-cancel-click");
    let (_view, mut cx) = open(cx, &root);
    inject_running(&mut cx);
    let bounds = cx.debug_bounds("bar-cancel").expect("the Cancel button is laid out");
    let progress = cx.debug_bounds("bar-progress").expect("the progress line is laid out");
    assert!(progress.size.width > gpui::px(0.), "some progress is drawn");
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(cx.read(|cx| cx.global::<Operations>().active.is_none()), "the click asked the operation to stop");
    let logged = cx.read(|cx| cx.global::<Operations>().log.iter().any(|entry| entry.cancelled));
    assert!(logged, "the stop reaches the Activity log");

    clear_running(&mut cx);
}

#[gpui::test]
fn escape_cancels_from_the_list(cx: &mut TestAppContext) {
    let root = fixture("bar-cancel-escape");
    let (_view, mut cx) = open(cx, &root);
    inject_running(&mut cx);
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.read(|cx| cx.global::<Operations>().active.is_none()), "Escape stops the operation");

    clear_running(&mut cx);
}

#[gpui::test]
fn the_bar_names_the_queue_and_opens_activity(cx: &mut TestAppContext) {
    let root = fixture("bar-queue");
    let (view, mut cx) = open(cx, &root);
    inject_running(&mut cx);
    cx.cx.update(|cx| {
        crate::operations::enqueue(copy_request(&[root.join("notes.txt")], root.join("beta")), None, cx);
    });
    cx.run_until_parked();
    let state = bar_state(&view, &mut cx);
    let Primary::Running(running) = &state.primary else { panic!("progress is primary") };
    assert!(running.detail.contains("1 waiting"), "{}", running.detail);
    cx.cx.update(|cx| {
        cx.global_mut::<Operations>().active.as_mut().unwrap().phase = crate::operations::JobPhase::AwaitingConflict;
        cx.refresh_windows();
    });
    cx.simulate_resize(size(px(760.), px(640.)));
    cx.run_until_parked();
    let cancel = cx.debug_bounds("bar-cancel").expect("Cancel remains available");
    let transient = cx.debug_bounds("bar-transient").expect("the operation status region");
    assert!(cancel.right() <= transient.right(), "the cancel button fits at the 760 point minimum width");
    let bounds = cx.debug_bounds("bar-activity").expect("the bar offers Activity");
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    assert!(view.read_with(&cx, |this, cx| this.activity_open(cx)), "the affordance opens Activity");
    clear_running(&mut cx);
}

/// Activity is a tab of the right sidebar, so it shows in every view; ⌥⌘L shows it and pressing it again changes nothing.
#[gpui::test]
fn activity_is_a_right_sidebar_tab_in_every_view(cx: &mut TestAppContext) {
    use crate::info_pane::InfoTab;
    let root = fixture("activity-tab");
    let (view, mut cx) = open(cx, &root);
    let tab = |view: &Entity<CrowWindow>, cx: &VisualTestContext| view.read_with(cx, |w, cx| w.info.read(cx).tab());
    for (keys, name) in [("cmd-1", "Icons"), ("cmd-2", "List"), ("cmd-3", "Columns"), ("cmd-4", "Gallery")] {
        cx.simulate_keystrokes(keys);
        settle(&view, &mut cx);
        cx.simulate_keystrokes("alt-cmd-l");
        settle(&view, &mut cx);
        assert!(view.read_with(&cx, |w, cx| w.activity_open(cx)), "{name}: ⌥⌘L opens Activity");
        assert_eq!(tab(&view, &cx), InfoTab::Activity, "{name}");
        assert!(cx.debug_bounds("activity").is_some(), "{name}: the list is drawn in the sidebar");
        assert!(cx.debug_bounds("info-tab-activity").is_some(), "{name}: the tab is in the strip");
        let found = violations(&view, &mut cx);
        assert!(found.is_empty(), "{name}: {found:?}");
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(&cx, |w, cx| w.activity_open(cx)), "{name}: Esc leaves it open and returns to the list");
        cx.simulate_keystrokes("alt-cmd-l");
        settle(&view, &mut cx);
        assert!(view.read_with(&cx, |w, cx| w.activity_open(cx)), "{name}: ⌥⌘L again keeps it open");
        assert_eq!(tab(&view, &cx), InfoTab::Activity, "{name}: and on Activity");
        cx.simulate_keystrokes("alt-cmd-p");
        settle(&view, &mut cx);
        assert_ne!(tab(&view, &cx), InfoTab::Activity, "{name}: another tab");
        cx.simulate_keystrokes("alt-cmd-l");
        settle(&view, &mut cx);
        assert_eq!(tab(&view, &cx), InfoTab::Activity, "{name}: ⌥⌘L from another tab switches back");
        cx.simulate_keystrokes("shift-cmd-p");
        settle(&view, &mut cx);
        assert!(!view.read_with(&cx, |w, cx| w.activity_open(cx)), "{name}: ⇧⌘P hides the sidebar");
    }
}

#[gpui::test]
fn activity_tab_joins_the_cycle_and_the_palette(cx: &mut TestAppContext) {
    use crate::info_pane::InfoTab;
    let root = fixture("activity-cycle");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-2");
    // The first press opens a hidden column; each later one steps to the next tab.
    let presses = if view.read_with(&cx, |w, cx| w.info.read(cx).visible()) { 2 } else { 3 };
    for _ in 0..presses {
        cx.simulate_keystrokes("alt-cmd-p");
    }
    settle(&view, &mut cx);
    let tab = view.read_with(&cx, |w, cx| w.info.read(cx).tab());
    assert_eq!(tab, InfoTab::Activity, "Preview, Info, then Activity");
    let tab_button = cx.debug_bounds("info-tab-preview").expect("the strip is drawn");
    cx.simulate_click(tab_button.center(), gpui::Modifiers::default());
    assert!(!view.read_with(&cx, |w, cx| w.activity_open(cx)), "clicking Preview leaves Activity");
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">activity");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, cx| w.activity_open(cx)), "the palette opens it");
}

#[gpui::test]
fn a_planning_head_shows_an_indeterminate_bar(cx: &mut TestAppContext) {
    let root = fixture("bar-planning");
    let (view, mut cx) = open(cx, &root);
    cx.cx.update(|cx| {
        crate::operations::test_active_in(
            cx,
            copy_request(&[root.join("notes.txt")], root.join("beta")),
            crate::operations::JobPhase::Planning,
            crow_fs::ops::Progress::default(),
        );
    });
    cx.run_until_parked();
    let state = bar_state(&view, &mut cx);
    let Primary::Running(running) = &state.primary else { panic!("progress is primary") };
    assert!(running.indeterminate, "planning has no totals yet");
    assert_eq!(running.detail.as_ref(), "Planning…");
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let progress = cx.debug_bounds("bar-progress").expect("the indeterminate segment is drawn");
    assert!(progress.size.width > gpui::px(0.));
    clear_running(&mut cx);
}

#[gpui::test]
fn fuzz_generator_uses_the_live_keymap_and_screen(cx: &mut TestAppContext) {
    use crate::fuzz::{Step, StepGen, state};
    let root = fixture("fuzz-generator");
    let (view, mut cx) = open(cx, &root);
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let state = state(&view, &mut cx);
    assert!(!state.all_keys.is_empty(), "the live keymap has bindings");
    assert!(state.all_keys.iter().any(|key| key == "cmd-k" || key == "space"), "{:?}", state.all_keys);
    assert!(state.selectors.iter().any(|selector| selector == "row-notes.txt"), "{:?}", state.selectors);
    assert!(!state.active_keys.is_empty(), "the list's context resolves bindings");

    let mut generator = StepGen::new(1);
    let steps: Vec<_> = (0..200).map(|_| generator.next(&state)).collect();
    assert!(steps.iter().any(|step| matches!(step, Step::Click(_))), "the generator clicks rows");
    assert!(steps.iter().any(|step| matches!(step, Step::Keys(_))), "and presses keys");
}

#[gpui::test]
fn config_error_token_opens_the_broken_file(cx: &mut TestAppContext) {
    let root = fixture("bar-error-open");
    let (view, mut cx) = open(cx, &root);
    effect_calls(&mut cx);
    write_config(&view, &mut cx, "sidebar.toml", "[[group]\n");

    let state = bar_state(&view, &mut cx);
    let error = state.error.expect("the broken sidebar shows a token");
    assert!(error.text.starts_with("sidebar.toml"), "{}", error.text);
    assert!(error.text.contains("line "), "the parser's line is shown: {}", error.text);
    let file = error.file.expect("a config token can be opened");
    assert!(file.ends_with("sidebar.toml"), "{}", file.display());

    let bounds = cx.debug_bounds("bar-error-open").expect("the Open button is laid out");
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    let opened: Vec<_> =
        effect_calls(&mut cx).into_iter().filter(|call| matches!(call, crate::effects::Call::OpenConfig(_))).collect();
    assert_eq!(opened, [crate::effects::Call::OpenConfig(file)]);
}

#[gpui::test]
fn bar_error_expires_and_a_click_dismisses_it(cx: &mut TestAppContext) {
    let root = fixture("bar-error-dismiss");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| crate::operations::message("Couldn't copy “a”: disk full", true, cx));
    assert!(bar_state(&view, &mut cx).error.is_some(), "an error shows at once");

    // Left alone, it goes after ERROR_LIFETIME; the bar gets its hints back.
    cx.executor().advance_clock(crate::operations::ERROR_LIFETIME - std::time::Duration::from_secs(1));
    cx.run_until_parked();
    assert!(bar_state(&view, &mut cx).error.is_some(), "still readable before the lifetime is up");
    cx.executor().advance_clock(std::time::Duration::from_secs(2));
    cx.run_until_parked();
    assert!(bar_state(&view, &mut cx).error.is_none(), "the error expired");

    // A click dismisses sooner, and a newer error shows again.
    cx.update(|window, cx| {
        crate::operations::message("Couldn't move “b”: read-only", true, cx);
        window.refresh();
    });
    cx.run_until_parked();
    let pill = cx.debug_bounds("bar-error").expect("the pill is laid out");
    cx.simulate_click(pill.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(bar_state(&view, &mut cx).error.is_none(), "a click dismissed it");
    assert!(cx.debug_bounds("bar-error").is_none());
    cx.update(|_, cx| crate::operations::message("Couldn't move “c”: read-only", true, cx));
    assert!(bar_state(&view, &mut cx).error.is_some(), "the next error is not swallowed");
}

#[gpui::test]
fn open_button_does_not_dismiss_the_config_error(cx: &mut TestAppContext) {
    let root = fixture("bar-error-open-keeps");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", "[[group]\n");
    let bounds = cx.debug_bounds("bar-error-open").expect("Open");
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(bar_state(&view, &mut cx).error.is_some(), "Open leaves the error in place");
}

#[gpui::test]
fn file_effects_are_recorded_not_run(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("effects-file");
    let (view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "row-notes.txt");
    effect_calls(&mut cx);

    cx.simulate_keystrokes("cmd-down");
    let calls = effect_calls(&mut cx);
    assert!(calls.contains(&Call::OpenPath(root.join("notes.txt"))), "{calls:?}");

    cx.simulate_keystrokes("space");
    let calls = effect_calls(&mut cx);
    assert!(calls.contains(&Call::SetQuickLookKeyHandler), "{calls:?}");
    assert!(calls.contains(&Call::ToggleQuickLook(root.join("notes.txt"))), "{calls:?}");

    // Moving the cursor follows it in an open panel; the recorder sees that too.
    click_selector(&mut cx, "row-notes.txt");
    let calls = effect_calls(&mut cx);
    assert!(calls.contains(&Call::UpdateQuickLook(root.join("notes.txt"))), "{calls:?}");

    // Show in Finder is a menu/palette command, not a key.
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">show in finder");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    let calls = effect_calls(&mut cx);
    assert!(calls.contains(&Call::RevealInFinder(vec![root.join("notes.txt")])), "{calls:?}");
}

#[gpui::test]
fn open_with_several_files_selected_opens_them_all(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("effects-open-many");
    std::fs::write(root.join("other.txt"), "x\n").unwrap();
    std::fs::write(root.join("third.txt"), "x\n").unwrap();
    let (_view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "row-notes.txt");
    cx.simulate_keystrokes("shift-down shift-down");
    effect_calls(&mut cx);
    cx.simulate_keystrokes("cmd-down");
    let opened: Vec<_> = effect_calls(&mut cx)
        .into_iter()
        .filter_map(|call| if let Call::OpenPath(path) = call { Some(path) } else { None })
        .collect();
    assert_eq!(opened, [root.join("notes.txt"), root.join("other.txt"), root.join("third.txt")]);
}

#[gpui::test]
fn search_results_drive_an_open_quick_look_panel(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("search-quick-look");
    std::fs::write(root.join("note-a.txt"), "x\n").unwrap();
    std::fs::write(root.join("note-b.txt"), "x\n").unwrap();
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("note");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("space");
    let calls = effect_calls(&mut cx);
    assert!(calls.contains(&Call::SetQuickLookKeyHandler), "the panel's arrows come back: {calls:?}");
    assert!(calls.iter().any(|call| matches!(call, Call::ToggleQuickLook(_))), "{calls:?}");
    cx.simulate_keystrokes("down");
    let calls = effect_calls(&mut cx);
    assert!(
        calls.iter().any(|call| matches!(call, Call::UpdateQuickLook(_))),
        "↓ in the results updates it: {calls:?}"
    );
}

#[gpui::test]
fn copy_records_the_pasteboard_write(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("effects-copy");
    let (_view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "row-notes.txt");
    effect_calls(&mut cx);
    cx.simulate_keystrokes("cmd-c");
    let calls = effect_calls(&mut cx);
    assert!(calls.contains(&Call::WriteFileUrls(vec![root.join("notes.txt")])), "{calls:?}");
}

/// H4 batch 6 critique: above 1000 paths the system pasteboard write blocks the
/// main thread for seconds and 100k items wedge the pasteboard server. Crow's
/// own clipboard still holds every path, and the status says it is Crow only.
#[gpui::test]
fn a_huge_copy_keeps_the_clipboard_in_crow(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("copy-cap");
    for i in 0..1001 {
        std::fs::write(root.join(format!("file-{i:04}.txt")), "").expect("create fixture");
    }
    let (_view, mut cx) = open(cx, &root);
    effect_calls(&mut cx);
    cx.simulate_keystrokes("cmd-a cmd-c");
    let calls = effect_calls(&mut cx);
    assert!(
        !calls.iter().any(|call| matches!(call, Call::WriteFileUrls(..))),
        "the system pasteboard is skipped: {calls:?}"
    );
    let clipboard = cx.read(|cx| cx.global::<Operations>().clipboard.as_ref().map(|clip| clip.paths.len()));
    // The fixture's alpha, beta and notes.txt plus the 1001 files above.
    assert_eq!(clipboard, Some(1004), "Crow's clipboard holds every path");
    let (paths, cut) = cx.read(crate::operations::pasteboard_paths);
    assert_eq!(paths.len(), 1004, "a paste uses Crow's clipboard");
    assert!(!cut, "a copy does not move");
    let message = cx.read(|cx| cx.global::<Operations>().message.clone());
    assert_eq!(message.map(|(text, _)| text.to_string()).as_deref(), Some("Copied 1004 items (Crow only)"));
}

#[gpui::test]
fn cut_items_get_the_shared_dashed_outline_in_icons_and_gallery(cx: &mut TestAppContext) {
    let root = fixture("cut-outline-views");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-1");
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, _| pane.mode()), ViewMode::Icons);
    cx.simulate_keystrokes("cmd-c");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("tile-cut-outline-alpha").is_none(), "a copy is not outlined");
    cx.simulate_keystrokes("cmd-x");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("tile-cut-outline-alpha").is_some(), "the cut tile is outlined");
    assert!(cx.debug_bounds("tile-cut-outline-beta").is_none(), "an uncut tile is not");
    assert!(cx.debug_bounds("drop-outline").is_none(), "the cut mark is not the drop outline");

    cx.simulate_keystrokes("cmd-4");
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, _| pane.mode()), ViewMode::Gallery);
    assert!(cx.debug_bounds("gallery-cut-outline-alpha").is_some(), "the cut rail row is outlined");
    assert!(cx.debug_bounds("gallery-cut-outline-beta").is_none(), "an uncut rail row is not");
    assert!(cx.debug_bounds("drop-outline").is_none(), "the cut mark is not the drop outline");
    cx.simulate_keystrokes("cmd-c");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("gallery-cut-outline-alpha").is_none(), "a new copy clears the outline");
}

#[gpui::test]
fn copy_flashes_and_cut_is_marked(cx: &mut TestAppContext) {
    let root = fixture("copy-feedback");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-c");
    let (flash, cut, marked) = cx.read(|cx| {
        let clipboard = cx.global::<Operations>().clipboard.as_ref().expect("clipboard");
        (clipboard.flash, clipboard.cut, clipboard.marked)
    });
    assert!(flash.is_some(), "a copy starts a flash");
    assert!(!cut && !marked, "a copy is not marked");
    assert!(cx.debug_bounds("flash-alpha").is_some(), "the copied row flashes");
    let first = flash.expect("flash");
    // Step the motion clock past COPY_FADE.
    cx.executor().advance_clock(Duration::from_millis(crow_core::motion::ms::COPY_FADE + 1));
    pane(&view, &cx).update(&mut cx, |_, cx| cx.notify());
    cx.update(|window, cx| window.simulate_next_frame(cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("flash-alpha").is_none(), "the flash is one pulse");
    cx.simulate_keystrokes("cmd-x");
    let (flash, cut, marked) = cx.read(|cx| {
        let clipboard = cx.global::<Operations>().clipboard.as_ref().expect("clipboard");
        (clipboard.flash, clipboard.cut, clipboard.marked)
    });
    assert!(flash.is_none() && cut && marked, "a cut is marked without a flash");
    assert!(cx.debug_bounds("cut-outline-alpha").is_some(), "the cut row is outlined");
    assert!(cx.debug_bounds("cut-outline-beta").is_none(), "an uncut row is not");
    cx.executor().advance_clock(Duration::from_millis(2));
    cx.simulate_keystrokes("cmd-c");
    let (flash, cut, marked) = cx.read(|cx| {
        let clipboard = cx.global::<Operations>().clipboard.as_ref().expect("clipboard");
        (clipboard.flash, clipboard.cut, clipboard.marked)
    });
    assert!(flash.is_some_and(|flash| flash > first), "a new copy starts a new flash");
    assert!(!cut && !marked, "the new copy replaces the cut");
    assert!(cx.debug_bounds("cut-outline-alpha").is_none(), "the outline is gone");
}

#[gpui::test]
fn escape_undo_and_paste_clear_the_cut_mark(cx: &mut TestAppContext) {
    let root = fixture("cut-mark-clear");
    let (_view, mut cx) = open(cx, &root);
    let state = |cx: &VisualTestContext| {
        cx.read(|cx| cx.global::<Operations>().clipboard.as_ref().map(|clipboard| (clipboard.cut, clipboard.marked)))
    };
    cx.simulate_keystrokes("cmd-x");
    assert_eq!(state(&cx), Some((true, true)));
    cx.simulate_keystrokes("escape");
    assert_eq!(state(&cx), Some((true, false)), "Escape clears the mark, keeps the cut");
    cx.simulate_keystrokes("down cmd-x");
    assert_eq!(state(&cx), Some((true, true)), "a new cut marks again");
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(state(&cx), Some((true, false)), "undo clears the mark");
    cx.simulate_keystrokes("cmd-x cmd-v");
    assert_eq!(state(&cx), None, "a cut paste consumes the clipboard");
}

#[gpui::test]
fn search_results_flash_and_mark_with_the_clipboard(cx: &mut TestAppContext) {
    let root = fixture("search-copy-feedback");
    std::fs::write(root.join("needle.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("tab cmd-c");
    assert!(cx.debug_bounds("search-flash-0").is_some(), "the result row flashes");
    cx.simulate_keystrokes("cmd-x");
    let state =
        cx.read(|cx| cx.global::<Operations>().clipboard.as_ref().map(|clipboard| (clipboard.cut, clipboard.marked)));
    assert_eq!(state, Some((true, true)), "the result row is marked");
    assert!(cx.debug_bounds("search-cut-outline-0").is_some(), "the result row is outlined");
}

#[gpui::test]
fn trash_records_its_sound(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("effects-sound");
    let (view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "row-notes.txt");
    effect_calls(&mut cx);
    cx.simulate_keystrokes("cmd-backspace");
    settle(&view, &mut cx);
    let calls = effect_calls(&mut cx);
    assert!(calls.iter().any(|call| matches!(call, Call::PlaySound(..))), "{calls:?}");
}

#[gpui::test]
fn sidebar_favorites_and_recent_use_the_board_icons(cx: &mut TestAppContext) {
    let root = fixture("sidebar-line-icons");
    let (view, mut cx) = open(cx, &root);
    write_config(
        &view,
        &mut cx,
        "sidebar.toml",
        &favorites_toml(&[&root.join("alpha")]).replace("show = false", "show = true"),
    );
    cx.simulate_keystrokes("down cmd-down");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("sidebar-folder-icon-1").is_some(), "the default outline style draws a line folder");
    assert!(cx.debug_bounds("sidebar-native-icon-1").is_none(), "not Finder's colored icon");
    assert!(cx.debug_bounds("sidebar-clock-icon-3").is_some(), "Recent's clock is a line icon");

    write_config(&view, &mut cx, "settings.toml", "icon_style = \"finder\"\n");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("sidebar-native-icon-1").is_some(), "the Finder style keeps Finder's own icon");
    assert!(cx.debug_bounds("sidebar-folder-icon-1").is_none(), "not the line folder");
}

#[gpui::test]
fn sidebar_favorites_use_a_pack_unless_they_have_their_own_icon(cx: &mut TestAppContext) {
    const GLYPH: &str =
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 4h16v16H4z"/></svg>"#;
    let root = fixture("sidebar-pack-icons");
    let alpha = root.join("alpha");
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), |cx| {
        let config = cx.global::<Ui>().config_dir.clone();
        let home = cx.global::<Ui>().home.clone();
        let pack = config.join("icon-packs/sample");
        std::fs::create_dir_all(&pack).expect("pack dir");
        std::fs::write(pack.join("pack.toml"), "api = 1\n[folder_name]\nalpha = { icon = \"alpha.svg\" }\n")
            .expect("pack");
        std::fs::write(pack.join("alpha.svg"), GLYPH).expect("glyph");
        std::fs::write(config.join("settings.toml"), "icon_pack = \"sample\"\n").expect("settings");
        crate::ui::reload_config(cx);
        let snapshot = crate::icon_packs::load_catalog(&config, &home).expect("catalog");
        cx.global_mut::<crate::icon_packs::IconPacks>().install_for_tests(snapshot);
    });
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&alpha]));
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("sidebar-pack-icon-1").is_some(), "the favorite uses the pack's folder glyph");
    assert!(cx.debug_bounds("sidebar-native-icon-1").is_none(), "the native icon is replaced");

    let own = favorites_toml(&[&alpha]).replace("{ path =", "{ icon = \"★\", path =");
    write_config(&view, &mut cx, "sidebar.toml", &own);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("sidebar-pack-icon-1").is_none(), "a favorite's own icon wins");
}

#[gpui::test]
fn sidebar_tag_and_saved_query_rows_keep_their_glyphs_under_a_generic_folder_pack(cx: &mut TestAppContext) {
    const GLYPH: &str =
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 4h16v16H4z"/></svg>"#;
    let root = fixture("sidebar-pack-virtual");
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), |cx| {
        let config = cx.global::<Ui>().config_dir.clone();
        let home = cx.global::<Ui>().home.clone();
        let pack = config.join("icon-packs/sample");
        std::fs::create_dir_all(&pack).expect("pack dir");
        std::fs::write(pack.join("pack.toml"), "api = 1\n[generic]\nfolder = { icon = \"folder.svg\" }\n")
            .expect("pack");
        std::fs::write(pack.join("folder.svg"), GLYPH).expect("glyph");
        std::fs::write(config.join("settings.toml"), "icon_pack = \"sample\"\n").expect("settings");
        crate::ui::reload_config(cx);
        let snapshot = crate::icon_packs::load_catalog(&config, &home).expect("catalog");
        cx.global_mut::<crate::icon_packs::IconPacks>().install_for_tests(snapshot);
    });
    write_config(
        &view,
        &mut cx,
        "sidebar.toml",
        &format!(
            "pinned_tags = [\"Work\"]\n[[group]]\nname = \"Favorites\"\nitems = [{{ path = \"{}\" }}]\n[recent]\nshow = false\n[sections]\norder = [\"tags\", \"saved-queries\"]\n",
            root.display()
        ),
    );
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        &saved_queries_toml(&[("pdfs", "PDFs", &root.display().to_string(), Some("pdf"))]),
    );
    settle(&view, &mut cx);
    let mut count = |name: &str| {
        (0..20).filter(|i| cx.debug_bounds(Box::leak(format!("sidebar-{name}-{i}").into_boxed_str())).is_some()).count()
    };
    assert_eq!(count("pack-icon"), 1, "only the favorite takes the pack's generic folder");
    assert_eq!(count("line-icon"), 1, "the pinned tag keeps its tag glyph");
    assert_eq!(count("folder-icon"), 1, "the saved query keeps its own glyph");
}

#[gpui::test]
fn columns_give_names_room_without_changing_width_on_selection(cx: &mut TestAppContext) {
    let root = fixture("columns-room");
    std::fs::write(root.join("report with a long descriptive filename.pdf"), "").expect("create fixture");
    for width in [640., 1380.] {
        let (view, mut cx) = open_sized(cx, &root, width, 800.);
        cx.simulate_keystrokes("cmd-3 cmd-i");
        settle(&view, &mut cx);
        let first = cx.debug_bounds("column-0").expect("first column");
        let second = cx.debug_bounds("column-1").expect("the selected folder's column");
        let name = cx.debug_bounds("column-0-row-name-report with a long descriptive filename.pdf").expect("name");
        let info = cx.debug_bounds("preview-column").expect("Info");
        assert_eq!(first.size.width, second.size.width);
        assert!(info.size.width >= px(300.));
        if width == 640. {
            assert_eq!(first.size.width, px(196.), "narrow columns keep their minimum width");
        } else {
            assert!(name.size.width >= px(300.), "the wide filename has room to read");
            let strip = cx.debug_bounds("columns").expect("strip");
            assert!(info.right() <= strip.right(), "two wide columns and Info fit");
        }

        cx.simulate_keystrokes("down down");
        settle(&view, &mut cx);
        assert!(cx.debug_bounds("column-1").is_none(), "a file has no child column");
        assert_eq!(cx.debug_bounds("column-0").unwrap().size.width, first.size.width);
        cx.simulate_keystrokes("cmd-i");
        settle(&view, &mut cx);
        assert_eq!(cx.debug_bounds("column-0").unwrap().size.width, first.size.width);
    }
}

#[gpui::test]
fn preview_shows_numbered_syntax_lines(cx: &mut TestAppContext) {
    let root = fixture("preview-syntax");
    std::fs::write(root.join("code.rs"), "pub fn main() {\n    let n = 42; // note\n}\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("code.rs"));
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview-code").is_some(), "the code box");
    assert!(cx.debug_bounds("preview-code-line-0").is_some(), "the gutter is laid out");
    assert!(cx.debug_bounds("preview-code-line-2").is_some(), "every line of the file is numbered");
}

#[gpui::test]
fn open_terminal_opens_the_selected_folder_or_its_parent(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("open-terminal");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<Ui>().settings.terminal = "iTerm".into());
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "a folder row");
    effect_calls(&mut cx);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">open terminal");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(
        effect_calls(&mut cx).contains(&Call::OpenTerminal("iTerm".into(), root.join("alpha"))),
        "a folder opens itself in the configured terminal"
    );

    cx.simulate_keystrokes("down down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">open terminal");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(
        effect_calls(&mut cx).contains(&Call::OpenTerminal("iTerm".into(), root.to_path_buf())),
        "a file opens its parent folder"
    );
}

#[gpui::test]
fn open_terminal_failure_shows_the_status_line(cx: &mut TestAppContext) {
    let root = fixture("open-terminal-fail");
    let (_view, mut cx) = open(cx, &root);
    cx.update(|_, cx| {
        crate::effects::recording(cx).expect("recording effects").set_open_error(Some("no such app".into()));
    });
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">open terminal");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let message = cx.read(|cx| cx.global::<crate::operations::Operations>().message.clone());
    assert!(
        message.as_ref().is_some_and(|(text, error)| *error && text.contains("no such app")),
        "the failure reaches the status line: {message:?}"
    );
}

/// The titles of the last context menu built, `"—"` for a separator, with `(off)` after a dimmed line.
fn last_menu_titles(cx: &mut VisualTestContext) -> Vec<String> {
    use crow_macos::ContextMenuEntry;
    let entries = effect_calls(cx)
        .into_iter()
        .rev()
        .find_map(|call| match call {
            crate::effects::Call::ContextMenu(entries) => Some(entries),
            _ => None,
        })
        .expect("a context menu was built");
    entries
        .into_iter()
        .map(|entry| match entry {
            ContextMenuEntry::Separator => "—".to_owned(),
            ContextMenuEntry::Item { title, enabled: true, .. } => title,
            ContextMenuEntry::Item { title, .. } => format!("{title} (off)"),
            ContextMenuEntry::Submenu { title, lines } => {
                let lines: Vec<_> = lines
                    .into_iter()
                    .map(|(line, checked)| format!("{}{line}", if checked { "✓ " } else { "" }))
                    .collect();
                format!("{title} ▸ {}", lines.join(" | "))
            }
        })
        .collect()
}

/// Right-click a path-bar segment: the menu of the folder it names.
#[gpui::test]
fn path_segments_open_the_menu_of_their_folder(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("path-segment-menu");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<Ui>().settings.terminal = "Ghostty".into());
    // The last segment is the cursor item (alpha); the one before is the folder shown.
    let shown = bar_state(&view, &mut cx).path.parts.len() - 2;
    let parent = root.parent().expect("the fixture has a parent").to_path_buf();
    let script = |cx: &mut VisualTestContext, choice: Option<usize>| {
        cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").set_context_menu_choice(choice));
    };
    let segment = |cx: &mut VisualTestContext, i: usize| {
        cx.debug_bounds(Box::leak(format!("path-segment-{i}").into_boxed_str()) as &'static str)
            .expect("the segment is laid out")
            .center()
    };

    // An ancestor: no New Folder (it would land in the folder shown), Open is live.
    script(&mut cx, None);
    effect_calls(&mut cx);
    let at = segment(&mut cx, shown - 1);
    right_click(&mut cx, at);
    let titles = last_menu_titles(&mut cx);
    assert_eq!(
        titles,
        ["Open", "Open in New Tab", "—", "Copy Path", "Show in Finder", "Open Terminal Here", "—", "Add to Sidebar"],
        "{titles:?}"
    );
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.current_dir(cx)), root, "opening a menu goes nowhere");

    // The shown folder: its New Folder, New File and Paste, and Open dimmed.
    let at = segment(&mut cx, shown);
    right_click(&mut cx, at);
    let titles = last_menu_titles(&mut cx);
    assert!(titles.contains(&"New Folder".to_owned()) && titles.contains(&"Open (off)".to_owned()), "{titles:?}");

    // Choosing runs on the segment's folder, not the shown one.
    script(&mut cx, Some(5));
    effect_calls(&mut cx);
    let at = segment(&mut cx, shown - 1);
    right_click(&mut cx, at);
    assert!(
        effect_calls(&mut cx).contains(&Call::OpenTerminal("Ghostty".into(), parent.clone())),
        "Open Terminal Here uses the ancestor"
    );
    script(&mut cx, Some(1));
    let at = segment(&mut cx, shown - 1);
    right_click(&mut cx, at);
    settle(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |w, _| w.tabs.len()), 2, "Open in New Tab");
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.current_dir(cx)), parent);
    script(&mut cx, Some(0));
    // The new tab shows its folder with nothing selected: the last segment is the folder.
    let shown = bar_state(&view, &mut cx).path.parts.len() - 1;
    let at = segment(&mut cx, shown - 1);
    right_click(&mut cx, at);
    settle(&view, &mut cx);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |p, cx| p.current_dir(cx)),
        parent.parent().expect("a grandparent").to_path_buf(),
        "Open goes to the segment's folder"
    );
    cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").clear_context_menu_choice());
}

#[gpui::test]
fn terminal_menu_follows_the_selection(cx: &mut TestAppContext) {
    use crow_macos::ContextMenuEntry;
    let root = fixture("terminal-menu");
    let (view, mut cx) = open(cx, &root);
    let enabled = |cx: &mut VisualTestContext| {
        let entries = effect_calls(cx)
            .into_iter()
            .rev()
            .find_map(|call| match call {
                crate::effects::Call::ContextMenu(entries) => Some(entries),
                _ => None,
            })
            .expect("a context menu was built");
        entries.into_iter().find_map(|entry| match entry {
            ContextMenuEntry::Item { title, enabled, .. } if title == "Open Terminal Here" => Some(enabled),
            _ => None,
        })
    };
    let alpha = row_center(&mut cx, "row-alpha");
    right_click(&mut cx, alpha);
    assert_eq!(enabled(&mut cx), Some(true), "one folder row enables it");

    let pane = pane(&view, &cx);
    pane.update_in(&mut cx, |p, window, cx| p.choose_context_item(None, window, cx));
    cx.simulate_keystrokes("shift-down");
    assert_eq!(selected_names(&view, &cx), ["alpha", "beta"]);
    let beta = row_center(&mut cx, "row-beta");
    right_click(&mut cx, beta);
    assert_eq!(enabled(&mut cx), Some(false), "a multi-selection has no single here");
}

// The palette calls the pane directly; the context menus and the menu bar dispatch
// `OpenTerminal`, so these go through the action the way a click does.
#[gpui::test]
fn open_terminal_from_the_row_menu_opens_that_folder(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("terminal-row-menu");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<Ui>().settings.terminal = "Ghostty".into());
    let beta = row_center(&mut cx, "row-beta");
    right_click(&mut cx, beta);
    effect_calls(&mut cx);
    choose(&view, &mut cx, CommandId::OpenTerminal);
    assert!(
        effect_calls(&mut cx).contains(&Call::OpenTerminal("Ghostty".into(), root.join("beta"))),
        "the folder row the menu was opened for"
    );

    let notes = row_center(&mut cx, "row-notes.txt");
    right_click(&mut cx, notes);
    choose(&view, &mut cx, CommandId::OpenTerminal);
    assert!(
        effect_calls(&mut cx).contains(&Call::OpenTerminal("Ghostty".into(), root.to_path_buf())),
        "a file row opens its parent folder"
    );
}

#[gpui::test]
fn open_terminal_from_the_empty_space_menu_opens_the_shown_folder(cx: &mut TestAppContext) {
    use crate::context_menu::MenuKind;
    use crate::effects::Call;
    let root = fixture("terminal-folder-menu");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<Ui>().settings.terminal = "Ghostty".into());
    let empty = below_rows(&mut cx, "row-notes.txt");
    right_click(&mut cx, empty);
    assert_eq!(open_menu(&view, &cx), Some(MenuKind::Folder));
    effect_calls(&mut cx);
    choose(&view, &mut cx, CommandId::OpenTerminal);
    assert!(
        effect_calls(&mut cx).contains(&Call::OpenTerminal("Ghostty".into(), root.to_path_buf())),
        "empty space opens the shown folder"
    );
}

#[gpui::test]
fn open_terminal_from_the_file_menu_opens_the_selected_folder(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("terminal-file-menu");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| {
        crate::menus::init_for_tests(cx);
        cx.global_mut::<Ui>().settings.terminal = "Ghostty".into();
    });
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));
    effect_calls(&mut cx);
    dispatch_menu("File", "Open Terminal Here", &mut cx);
    assert!(
        effect_calls(&mut cx).contains(&Call::OpenTerminal("Ghostty".into(), root.join("alpha"))),
        "File > Open Terminal Here opens the selected folder"
    );
}

/// A menu-bar or context-menu line dispatches its action, so a list command the
/// palette runs directly still needs a handler on the list's focus path.
#[gpui::test]
fn every_list_menu_command_has_a_handler_in_the_list(cx: &mut TestAppContext) {
    use crate::keys::KeyScope;
    let root = fixture("list-menu-handlers");
    let (_view, mut cx) = open(cx, &root);
    let missing: Vec<_> = crate::palette::COMMANDS
        .iter()
        .filter(|command| command.scope == KeyScope::List && command.menu.is_some())
        // The iCloud commands have a handler only while the selection offers them.
        .filter(|command| {
            !matches!(command.id, CommandId::DownloadNow | CommandId::RemoveDownload | CommandId::KeepDownloaded)
        })
        .filter(|command| !action_available(command.action, &mut cx))
        .map(|command| command.id)
        .collect();
    assert!(missing.is_empty(), "list menu commands with no handler: {missing:?}");
}

#[gpui::test]
fn context_menu_records_entries_and_runs_a_scripted_choice(cx: &mut TestAppContext) {
    use crate::context_menu::{MenuKind, slots};
    use crate::effects::Call;
    use crate::palette::CommandId;
    let root = fixture("effects-menu");
    let (view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "row-notes.txt");
    let ix = slots(MenuKind::Items)
        .iter()
        .position(|slot| *slot == Some(CommandId::MoveToTrash))
        .expect("the trash line is in the menu");
    cx.update(|_, cx| {
        crate::effects::recording(cx).expect("recording effects").set_context_menu_choice(Some(ix));
    });
    effect_calls(&mut cx);
    let at = row_center(&mut cx, "row-notes.txt");
    right_click(&mut cx, at);
    cx.run_until_parked();
    settle(&view, &mut cx);
    assert!(!root.join("notes.txt").exists(), "the scripted menu choice ran");
    let calls = effect_calls(&mut cx);
    assert!(
        calls.iter().any(|call| matches!(call, Call::ContextMenu(entries) if entries.iter().any(|entry| {
            matches!(entry, crow_macos::ContextMenuEntry::Item { title, .. } if title == "Move to Trash")
        }))),
        "{calls:?}"
    );
    cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").clear_context_menu_choice());
}

#[gpui::test]
fn a_folder_row_in_a_repository_can_review_its_git_changes_from_its_context_menu(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("context-git-review");
    let output = std::process::Command::new("git").arg("-C").arg(&root.path).args(["init", "-q"]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| crate::git::set_enabled_for_test(cx, true));
    let dir = root.to_path_buf();
    let mut ready = false;
    for _ in 0..300 {
        cx.update(|_, cx| crate::git::poll(cx));
        settle(&view, &mut cx);
        ready = cx.update(|_, cx| crate::git::snapshot_for_folder(cx, &dir).is_some());
        if ready {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(ready, "the repository was scanned");
    let git_line = |calls: &[Call]| {
        calls.iter().find_map(|call| {
            match call {
            Call::ContextMenu(entries) => entries.iter().position(|entry| {
                matches!(entry, crow_macos::ContextMenuEntry::Item { title, .. } if title == "Review Git Changes…")
            }),
            _ => None,
        }
        })
    };

    // A file row has no Git line.
    effect_calls(&mut cx);
    let at = row_center(&mut cx, "row-notes.txt");
    right_click(&mut cx, at);
    cx.run_until_parked();
    assert_eq!(git_line(&effect_calls(&mut cx)), None, "files do not offer a folder review");
    pane(&view, &cx).update_in(&mut cx, |p, window, cx| p.choose_context_item(None, window, cx));

    // The folder row does, and choosing it opens the review for that folder.
    let at = row_center(&mut cx, "row-alpha");
    right_click(&mut cx, at);
    cx.run_until_parked();
    let ix = git_line(&effect_calls(&mut cx)).expect("the folder row offers Review Git Changes…");
    pane(&view, &cx).update_in(&mut cx, |p, window, cx| p.choose_context_item(Some(ix), window, cx));
    cx.run_until_parked();
    let folder = view.read_with(&cx, |w, _| w.git_review.as_ref().map(|review| review.folder().to_path_buf()));
    assert_eq!(folder, Some(root.join("alpha")), "the review is for the clicked folder");
}

#[gpui::test]
fn fixing_the_file_clears_the_token(cx: &mut TestAppContext) {
    let root = fixture("bar-error-fixed");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", "[[group]\n");
    assert!(bar_state(&view, &mut cx).error.is_some());

    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[]));
    let state = bar_state(&view, &mut cx);
    assert!(state.error.is_none(), "fixing the file removes the token");
    assert_eq!(hint_labels(&state), ["filter"], "hints come back");
}

#[gpui::test]
fn pane_error_has_no_open_button(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt;
    let root = fixture("bar-error-pane");
    let locked = root.join("locked");
    std::fs::create_dir_all(&locked).expect("create folder");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("lock folder");
    let (view, mut cx) = open(cx, &root);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.navigate(locked.clone(), cx));
    settle(&view, &mut cx);

    let state = bar_state(&view, &mut cx);
    let error = state.error.expect("the pane's error shows");
    assert!(error.file.is_none(), "a folder error has nothing to open");
    assert!(cx.debug_bounds("bar-error-open").is_none());

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("unlock folder");
}

#[gpui::test]
fn narrow_window_drops_hints_before_the_path(cx: &mut TestAppContext) {
    let root = fixture("bar-narrow");
    let (view, mut cx) = open(cx, &root);
    let last_segment =
        |state: &BarState| -> &'static str { format!("path-segment-{}", state.path.parts.len() - 1).leak() };

    // Shrink step by step: the middle folds first, then the hint goes; the first and
    // last segments stay on screen throughout.
    let (mut folded_with_hint, mut hint_gone) = (false, false);
    for width in (380..=1200).rev().step_by(20) {
        cx.simulate_resize(gpui::size(px(width as f32), px(500.)));
        cx.run_until_parked();
        let state = bar_state(&view, &mut cx);
        let hints = hint_labels(&state);
        folded_with_hint |= state.path.hidden.is_some() && !hints.is_empty();
        if hints.is_empty() {
            hint_gone = true;
            assert!(state.path.hidden.is_some(), "at {width}: the hint only goes once the path has folded");
        } else {
            assert!(!hint_gone, "at {width}: a dropped hint stays dropped while narrowing");
        }
        assert!(cx.debug_bounds("path-segment-0").is_some(), "at {width}: the first segment stays");
        let tail = cx.debug_bounds(last_segment(&state)).expect("the last segment is drawn");
        assert!(tail.right() <= px(width as f32), "at {width}: the last segment is on screen: {tail:?}");
    }
    assert!(folded_with_hint, "the path folds before the hint is dropped");
    assert!(hint_gone, "a narrow window drops the hint");
    assert!(cx.debug_bounds("path-folded").is_some(), "the fold is drawn as …");

    cx.simulate_resize(gpui::size(px(3000.), px(800.)));
    cx.run_until_parked();
    let state = bar_state(&view, &mut cx);
    assert_eq!(hint_labels(&state), ["filter"], "wide again shows the hint");
    assert_eq!(state.path.hidden, None, "and the whole path");
}

#[gpui::test]
fn error_and_progress_leave_the_path_its_ends(cx: &mut TestAppContext) {
    let root = fixture("bar-squeeze");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_resize(gpui::size(px(700.), px(500.)));
    cx.update(|_, cx| {
        crate::operations::test_active_in(
            cx,
            Request::Copy {
                paths: std::sync::Arc::from([PathBuf::from("/tmp/crow-a")]),
                into: PathBuf::from("/tmp/crow-b"),
            },
            crate::operations::JobPhase::Running,
            crow_fs::ops::Progress { done_bytes: 1, total_bytes: 4, ..Default::default() },
        );
    });
    let dir = config_dir(&cx);
    std::fs::write(dir.join("views.toml"), "[defaults]\nsort = \"a colour that does not exist at all\"\n")
        .expect("break views.toml");
    cx.update(|_, cx| crate::ui::reload_config(cx));
    cx.run_until_parked();
    let state = bar_state(&view, &mut cx);
    let max = state.transient_max.expect("the transient slot is capped");
    assert!(max < px(700.), "{max:?}");
    let last: &'static str = format!("path-segment-{}", state.path.parts.len() - 1).leak();
    let first = cx.debug_bounds("path-segment-0").expect("the first segment is drawn");
    let tail = cx.debug_bounds(last).expect("the last segment is drawn");
    assert!(first.size.width > px(14.), "the first segment keeps its icon: {first:?}");
    assert!(tail.size.width > px(20.), "the last segment keeps its room: {tail:?}");
    let counts = cx.debug_bounds("bar-cancel").expect("Cancel is drawn");
    assert!(counts.right() <= px(700.), "the transient stays inside the window: {counts:?}");
    clear_running(&mut cx);
}

#[gpui::test]
fn counts_name_the_focused_folder(cx: &mut TestAppContext) {
    let root = fixture("bar-counts-columns");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3 right");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert_eq!(state.count.text.as_ref(), "1 item");
    assert_eq!(state.count.spoken.as_ref(), "1 item in alpha", "the focused column's folder");
}

#[gpui::test]
fn counts_show_filter_and_selection(cx: &mut TestAppContext) {
    let root = fixture("bar-counts-filter");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("no");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert_eq!(state.count.text.as_ref(), "3 items", "the field says \"1 of 3\"; the bar keeps the folder's count");

    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("cmd-a");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert_eq!(state.count.text.as_ref(), "3 selected · 6 bytes", "folders add no bytes");
    let folder = crate::style::display_name(&root);
    assert_eq!(state.count.spoken.as_ref(), format!("3 of 3 selected in {folder}, 6 bytes"));
}

#[gpui::test]
fn one_item_is_singular(cx: &mut TestAppContext) {
    let root = fixture("bar-singular");
    std::fs::create_dir_all(root.join("solo")).expect("create folder");
    std::fs::write(root.join("solo/only.txt"), "").expect("create file");
    let (view, mut cx) = open(cx, &root.join("solo"));
    let state = bar_state(&view, &mut cx);
    assert_eq!(state.count.text.as_ref(), "1 item");
    assert_eq!(state.count.spoken.as_ref(), "1 item in solo");
}

#[gpui::test]
fn message_does_not_hide_the_count(cx: &mut TestAppContext) {
    let root = fixture("bar-message");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| {
        operations::message("Copied 1 item", false, cx);
    });
    cx.simulate_keystrokes("down");
    let state = bar_state(&view, &mut cx);
    assert_eq!(primary_text(&state), "Copied 1 item");
    assert_eq!(state.count.text.as_ref(), "3 items");
}

#[gpui::test]
fn info_messages_expire_but_errors_stay(cx: &mut TestAppContext) {
    let root = fixture("bar-message-expire");
    let (_view, mut cx) = open(cx, &root);
    cx.update(|_, cx| operations::message("Copied 1 item", false, cx));
    let executor = cx.executor();
    executor.advance_clock(std::time::Duration::from_secs(6));
    cx.run_until_parked();
    assert!(cx.read(|cx| cx.global::<Operations>().message.is_none()), "an info message retires");

    cx.update(|_, cx| operations::message("Can't open x", true, cx));
    executor.advance_clock(std::time::Duration::from_secs(6));
    cx.run_until_parked();
    assert!(cx.read(|cx| cx.global::<Operations>().message.is_some()), "an error waits for something else");
}

#[gpui::test]
fn copy_and_missing_mark_messages_retire(cx: &mut TestAppContext) {
    let root = fixture("bar-message-copy");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-c");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert!(primary_text(&state).starts_with("Copied"), "{}", primary_text(&state));
    let executor = cx.executor();
    executor.advance_clock(std::time::Duration::from_secs(6));
    cx.run_until_parked();
    assert!(cx.read(|cx| cx.global::<Operations>().message.is_none()), "the copy message retires");

    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("' q");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert_eq!(primary_text(&state), "No mark q");
    assert!(state.error.is_none(), "a missing mark is not an error token");
    executor.advance_clock(std::time::Duration::from_secs(6));
    cx.run_until_parked();
    assert!(cx.read(|cx| cx.global::<Operations>().message.is_none()), "and it retires too");
}

#[gpui::test]
fn option_arrows_move_by_word_in_text_fields(cx: &mut TestAppContext) {
    let root = fixture("text-word-moves");
    let (view, mut cx) = open(cx, &root);
    let filter = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, cx| p.filter_text(cx)).unwrap_or_default();
    cx.simulate_keystrokes("/");
    cx.simulate_input("m5-fix.md");
    cx.simulate_keystrokes("alt-left alt-left");
    cx.simulate_input("X");
    assert_eq!(filter(&cx), "m5-Xfix.md", "⌥← twice lands before \"fix\"");

    cx.simulate_keystrokes("alt-right");
    cx.simulate_input("Y");
    assert_eq!(filter(&cx), "m5-XfixY.md", "⌥→ goes to the end of the word");

    cx.simulate_keystrokes("alt-backspace");
    assert_eq!(filter(&cx), "m5-.md", "⌥⌫ deletes back to the word start");

    cx.simulate_keystrokes("cmd-left alt-shift-right");
    cx.simulate_input("z");
    assert_eq!(filter(&cx), "z-.md", "⌥⇧→ selects the word");
}

#[gpui::test]
fn caret_blinks_in_text_fields(cx: &mut TestAppContext) {
    let root = fixture("caret-blink");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);
    let input = view.read_with(&cx, |w, _| w.palette.as_ref().expect("the palette is open").input.clone());
    assert!(input.read_with(&cx, |input, _| input.caret_visible()), "visible while the field has focus");

    let executor = cx.executor();
    executor.advance_clock(std::time::Duration::from_millis(600));
    cx.run_until_parked();
    assert!(!input.read_with(&cx, |input, _| input.caret_visible()), "the caret goes off after 500 ms");
    executor.advance_clock(std::time::Duration::from_millis(600));
    cx.run_until_parked();
    assert!(input.read_with(&cx, |input, _| input.caret_visible()), "and back on after another 500 ms");

    cx.simulate_input("a");
    assert!(input.read_with(&cx, |input, _| input.caret_visible()), "typing shows the caret at once");

    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    executor.advance_clock(std::time::Duration::from_millis(600));
    cx.run_until_parked();
    assert!(!input.read_with(&cx, |input, _| input.caret_visible()), "no caret without focus");
}

#[gpui::test]
fn navigating_clears_an_operation_error(cx: &mut TestAppContext) {
    let root = fixture("bar-message-nav");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| operations::message("Can't open x", true, cx));
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    assert!(cx.read(|cx| cx.global::<Operations>().message.is_none()), "navigation drops the old message");
}

#[gpui::test]
fn error_and_running_operation_show_together(cx: &mut TestAppContext) {
    let root = fixture("bar-error-running");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| {
        crate::operations::test_active_in(
            cx,
            Request::Copy {
                paths: std::sync::Arc::from([PathBuf::from("/tmp/crow-a")]),
                into: PathBuf::from("/tmp/crow-b"),
            },
            crate::operations::JobPhase::Running,
            crow_fs::ops::Progress { total_items: 1, total_bytes: 1, ..Default::default() },
        );
    });
    let dir = config_dir(&cx);
    std::fs::write(dir.join("views.toml"), "[defaults]\nsort = \"colour\"\n").expect("break views.toml");
    cx.update(|_, cx| crate::ui::reload_config(cx));
    cx.run_until_parked();

    let state = bar_state(&view, &mut cx);
    assert!(matches!(state.primary, Primary::Running(_)), "progress stays primary");
    let error = state.error.expect("the config error is its own token");
    assert!(error.file.as_ref().is_some_and(|f| f.ends_with("views.toml")));
    assert!(error.text.starts_with("views.toml"), "{}", error.text);

    clear_running(&mut cx);
    settle(&view, &mut cx);
}

/// The in-memory count for an action name.
fn key_uses(cx: &VisualTestContext, key: &str) -> u32 {
    cx.read(|cx| crate::usage::count_key(key, cx))
}

/// Wait for the background save and the count it wrote to `usage.json`.
fn saved_uses(cx: &mut VisualTestContext, key: &str, expected: u32) -> u32 {
    let path = cx.read(|cx| cx.global::<Ui>().state_dir.join(crow_core::USAGE_FILE));
    let mut saved = 0;
    for _ in 0..200 {
        cx.run_until_parked();
        saved = crow_core::Usage::load(&path).count(key);
        if saved == expected {
            return saved;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    saved
}

#[gpui::test]
fn pressing_slash_counts_filter_uses(cx: &mut TestAppContext) {
    let root = fixture("usage-filter");
    let (view, mut cx) = open(cx, &root);
    for _ in 0..3 {
        cx.simulate_keystrokes("/");
        cx.simulate_keystrokes("escape");
        settle(&view, &mut cx);
    }
    let key = StartFilter.name();
    assert_eq!(key_uses(&cx, key), 3, "each / counted once");
    assert_eq!(saved_uses(&mut cx, key, 3), 3, "and survived to disk");
}

#[gpui::test]
fn palette_and_dispatch_count_too(cx: &mut TestAppContext) {
    let root = fixture("usage-palette");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">filter");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(pane(&view, &cx).read_with(&cx, |p, _| p.is_filtering()), "the palette opened the filter");
    cx.simulate_keystrokes("escape");

    cx.dispatch_action(ShowSearch);
    settle(&view, &mut cx);
    cx.simulate_keystrokes("escape");

    assert_eq!(key_uses(&cx, ShowCommandPalette.name()), 1, "Cmd-K counted");
    assert_eq!(key_uses(&cx, StartFilter.name()), 1, "the palette run counted");
    assert_eq!(key_uses(&cx, ShowSearch.name()), 1, "a dispatched action counted");
}

#[gpui::test]
fn refocusing_an_open_filter_does_not_count(cx: &mut TestAppContext) {
    let root = fixture("usage-refocus");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    settle(&view, &mut cx);
    let before = key_uses(&cx, StartFilter.name());
    assert_eq!(before, 1);
    cx.dispatch_action(StartFilter);
    settle(&view, &mut cx);
    assert_eq!(key_uses(&cx, StartFilter.name()), before, "focusing the open field is not a new use");
}

#[gpui::test]
fn rules_apply_live_and_name_their_layer(cx: &mut TestAppContext) {
    let root = fixture("rules");
    let (view, mut cx) = open(cx, &root);
    let sort = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.sort());
    assert_eq!(sort(&cx).key, crow_fs::SortKey::Name);

    let rules = format!("{}\n[[rule]]\npath = \"{}\"\nsort = \"size\"\n", crow_core::DEFAULT_VIEWS, root.display());
    write_config(&view, &mut cx, "views.toml", &rules);
    assert_eq!(sort(&cx).key, crow_fs::SortKey::Size, "an edited views.toml applies to the open folder");
    assert!(!sort(&cx).ascending, "sizes start largest first");

    let spoken = cx.update(|window, cx| {
        let _ = window;
        let w = view.read(cx);
        let ui = cx.global::<Ui>();
        ui.views.resolve(&w.pane().read(cx).current_dir(cx)).sort.1.to_string()
    });
    assert_eq!(spoken, format!("rule \"{}\" in views.toml", root.display()));

    // A broken file keeps the last good settings and says why.
    write_config(&view, &mut cx, "views.toml", "[defaults]\nsort = \"colour\"\n");
    assert_eq!(sort(&cx).key, crow_fs::SortKey::Size);
    let error = cx.update(|_, cx| cx.global::<Ui>().config_error());
    assert!(error.is_some_and(|e| e.contains("colour")));
}

fn use_vim(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) {
    write_config(view, cx, "settings.toml", "keymap = \"vim\"\n");
}

#[gpui::test]
fn vim_layer_moves_opens_and_goes_up(cx: &mut TestAppContext) {
    let root = fixture("vim");
    let (view, mut cx) = open(cx, &root);
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("j");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"));
    cx.simulate_keystrokes("shift-g");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
    cx.simulate_keystrokes("g g");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));
    cx.simulate_keystrokes("n");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "letters don't select by name");
    cx.simulate_keystrokes("l");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "l expands the folder first");
    cx.simulate_keystrokes("l");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"), "l again goes into it");
    cx.simulate_keystrokes("h");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "h selects where you came from");
}

#[gpui::test]
fn vim_marks_set_favorites_and_jump(cx: &mut TestAppContext) {
    let root = fixture("marks");
    let (view, mut cx) = open(cx, &root.join("alpha"));
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[]));
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("m");
    assert!(pane(&view, &cx).read_with(&cx, |p, _| p.pending_hint().is_some()), "m waits for a letter");
    cx.simulate_keystrokes("j");
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [root.join("alpha")], "the folder became a favorite with mark j");
    let text = std::fs::read_to_string(config_dir(&cx).join("sidebar.toml")).unwrap();
    assert!(text.contains("key = \"j\""), "{text}");

    cx.simulate_keystrokes("h");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root);
    cx.simulate_keystrokes("' j");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"), "'j jumps to the mark");
    cx.simulate_keystrokes("' q");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"), "an unknown mark goes nowhere");
}

/// A per-test theme index, installed on the `Ui` so tests never mutate
/// process-wide environment variables or share one temporary folder.
fn theme_index(cx: &mut VisualTestContext) -> TestRoot {
    let root = TestRoot::new("crow-app-theme-index-");
    let dir = root.join("themes");
    std::fs::create_dir_all(dir.join("schemes")).unwrap();
    let base = include_str!("../../../crow-theme/tests-data/firebox.json");
    std::fs::write(dir.join("schemes/firebox.json"), base).unwrap();
    let light = base.replace("\"dark\"", "\"light\"").replace("FireBox", "Paper").replace("#111111", "#fafafa");
    std::fs::write(dir.join("schemes/paper.json"), light).unwrap();
    std::fs::write(dir.join("defaults.json"), r#"{"dark":"firebox","light":"paper"}"#).unwrap();
    let state = root.join("state");
    cx.update(|_, cx| {
        let ui = cx.global_mut::<Ui>();
        ui.themes_dir = dir;
        ui.themes_state_dir = state;
        crate::ui::reload_theme(cx);
    });
    // The reload reads the theme in the background.
    cx.run_until_parked();
    root
}

fn wait_for_search(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) {
    for _ in 0..400 {
        cx.run_until_parked();
        let busy = view.read_with(cx, |w, cx| w.search.as_ref().is_some_and(|search| search.read(cx).is_searching()));
        if !busy {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("search never finished");
}

/// Wait until the search preview for `path` has loaded.
fn wait_for_preview(view: &Entity<CrowWindow>, cx: &mut VisualTestContext, path: &Path) {
    for _ in 0..400 {
        cx.run_until_parked();
        let loaded = view.read_with(cx, |w, cx| w.search.as_ref().and_then(|search| search.read(cx).preview_path()));
        if loaded.as_deref() == Some(path) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("preview for {} never loaded", path.display());
}

/// Wait until `selector` is painted, for a background sample or preview.
fn wait_for_selector(_view: &Entity<CrowWindow>, cx: &mut VisualTestContext, selector: &'static str) {
    for _ in 0..400 {
        cx.run_until_parked();
        if cx.debug_bounds(selector).is_some() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("{selector} never appeared");
}

/// Click the element with this debug selector, failing if it is not on screen.
fn click_selector(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is on screen"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
}

#[gpui::test]
fn search_empty_offers_search_home(cx: &mut TestAppContext) {
    let root = corpus_fixture("search-empty-home");
    let (view, mut cx) = open(cx, &root.join("backup"));
    // Home is the corpus, so the widened walk stays off the developer's folder.
    cx.update(|_, cx| {
        cx.global_mut::<crate::ui::Ui>().home = root.to_path_buf();
    });
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("savegame");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert_eq!(search.read_with(&cx, |search, _| search.result_count()), 0, "savegame is a sibling");
    assert!(cx.debug_bounds("search-empty-home").is_some(), "the empty state offers Search Home");
    assert!(cx.debug_bounds("search-empty-everything").is_none(), "no exclusion skip in backup/");

    click_selector(&mut cx, "search-empty-home");
    wait_for_search(&view, &mut cx);
    assert_eq!(search.read_with(&cx, |search, _| search.scope()), crate::search::Scope::Home);
}

#[gpui::test]
fn search_empty_offers_all_match(cx: &mut TestAppContext) {
    let root = corpus_fixture("search-empty-all-match");
    let (view, mut cx) = open(cx, &root.join("backup"));
    cx.simulate_keystrokes("cmd-f");
    finish_motion(&view, &mut cx);
    click_selector(&mut cx, "search-match-names");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert_eq!(search.read_with(&cx, |search, _| search.result_count()), 0, "no file is named needle");
    assert!(cx.debug_bounds("search-empty-all-match").is_some(), "the empty state offers contents too");

    click_selector(&mut cx, "search-empty-all-match");
    wait_for_search(&view, &mut cx);
    assert_eq!(search.read_with(&cx, |search, _| search.matching()), crate::search::Match::All);
    assert!(search.read_with(&cx, |search, _| search.result_count()) > 0, "the contents match");
}

#[gpui::test]
fn search_panel_streams_names_and_contents(cx: &mut TestAppContext) {
    let root = fixture("search");
    std::fs::write(root.join("notes.txt"), "needle here\n").expect("create fixture");
    std::fs::write(root.join("alpha/needle.txt"), "nothing\n").expect("create fixture");
    std::fs::write(root.join("beta/other.txt"), "needle in beta\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);

    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert_eq!(search.read_with(&cx, |search, _| search.scope()), crate::search::Scope::Folder);
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);

    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(paths.contains(&root.join("notes.txt")), "{paths:?}");
    assert!(paths.contains(&root.join("alpha/needle.txt")), "{paths:?}");
    assert!(paths.contains(&root.join("beta/other.txt")), "contents are searched too: {paths:?}");
    assert_eq!(
        search.read_with(&cx, |search, _| search.result_content(&root.join("beta/other.txt"))),
        Some((1, "needle in beta".to_owned()))
    );
}

#[gpui::test]
fn search_columns_resize_by_their_dividers(app: &mut TestAppContext) {
    let root = fixture("search-columns");
    std::fs::write(root.join("alpha/needle.txt"), "nothing\n").expect("create fixture");
    let (view, mut cx) = open_sized(app, &root, 1280., 800.);
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    settle(&view, &mut cx);
    let modifiers = gpui::Modifiers::default();
    // Press a divider, move by dx, release; returns how far the divider itself moved.
    let drag = |cx: &mut VisualTestContext, divider: &'static str, dx: f32| {
        let start = cx.debug_bounds(divider).expect("divider").center();
        let end = start + gpui::point(px(dx), px(0.));
        cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
        cx.simulate_mouse_move(end, Some(gpui::MouseButton::Left), modifiers);
        cx.simulate_mouse_up(end, gpui::MouseButton::Left, modifiers);
        settle(&view, cx);
        cx.debug_bounds(divider).expect("divider").center().x - start.x
    };
    let width = |cx: &mut VisualTestContext, id: &'static str| cx.debug_bounds(id).expect("header cell").size.width;
    let aligned = |cx: &mut VisualTestContext| {
        let header = cx.debug_bounds("search-column-1").expect("Folder header");
        let cell = cx.debug_bounds("search-folder-0").expect("Folder cell");
        assert_eq!((header.origin.x, header.size.width), (cell.origin.x, cell.size.width), "header and rows agree");
        header.size.width
    };
    assert_eq!(aligned(&mut cx), px(180.));
    let name = width(&mut cx, "search-column-0");

    assert_eq!(drag(&mut cx, "search-resize-1", 40.), px(40.), "the divider follows the pointer");
    assert_eq!(aligned(&mut cx), px(220.), "Folder widens");
    assert_eq!(width(&mut cx, "search-column-2"), px(70.), "and the rightmost column, Modified, gives the same");
    assert_eq!(width(&mut cx, "search-column-0"), name, "Name stays");
    assert_eq!(drag(&mut cx, "search-resize-1", 500.), px(0.), "Modified is at its minimum");
    assert_eq!(drag(&mut cx, "search-resize-1", -60.), px(-60.), "and the divider comes back at once");
    assert_eq!(width(&mut cx, "search-column-2"), px(130.));
    assert_eq!(drag(&mut cx, "search-resize-0", 30.), px(30.), "Name's divider trades with Folder");
    assert_eq!(aligned(&mut cx), px(130.));

    // A drag that leaves the results (over the preview) keeps following the pointer.
    assert_eq!(drag(&mut cx, "search-resize-0", -2000.), px(140.) - (name + px(30.)), "to Name's minimum");
    assert_eq!(width(&mut cx, "search-column-0"), px(140.));
    assert_eq!(width(&mut cx, "search-column-2"), px(130.), "Modified does not move");
    let folder = aligned(&mut cx);

    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "Escape closes the search");
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens again");
    assert_eq!(
        search.read_with(&cx, |search, _| search.column_width_for_test("folder")),
        Some(f32::from(folder)),
        "the next search keeps the widths"
    );

    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    cx.simulate_resize(size(px(640.), px(500.)));
    settle(&view, &mut cx);
    aligned(&mut cx);
}

#[gpui::test]
fn search_corpus_matrix(cx: &mut TestAppContext) {
    let root = corpus_fixture("search-corpus-matrix");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("backup");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");

    let (exclude, home) = cx.update(|_, cx| {
        let ui = cx.global::<crate::ui::Ui>();
        (ui.exclude.clone(), ui.home.clone())
    });
    let rules = Arc::new(RuleSet::from_config(&exclude, &home).expect("default exclusion rules"));
    let mut failures = Vec::new();
    for query_text in ["backup", "needle"] {
        for hidden_on in [false, true] {
            for everything in [false, true] {
                for (mode, selector) in [
                    (crate::search::Match::All, "search-match-all"),
                    (crate::search::Match::Names, "search-match-names"),
                    (crate::search::Match::Contents, "search-match-contents"),
                ] {
                    if view.read_with(&cx, |w, _| w.show_hidden) != hidden_on {
                        cx.simulate_keystrokes("cmd-shift-.");
                    }
                    if search.read_with(&cx, |search, _| search.everything()) != everything {
                        click_selector(&mut cx, "search-skip-switch");
                    }
                    click_selector(&mut cx, selector);
                    // Cmd-F again selects the old query, so typing replaces it.
                    cx.simulate_keystrokes("cmd-f");
                    cx.simulate_input(query_text);
                    wait_for_search(&view, &mut cx);
                    let (paths, footer, skipped) = search.read_with(&cx, |search, _| {
                        (search.result_paths(), search.footer_summary_text(), search.skipped_count())
                    });

                    let (names, contents) = match mode {
                        crate::search::Match::All => (Some(query_text.to_owned()), Some(query_text.to_owned())),
                        crate::search::Match::Names => (Some(query_text.to_owned()), None),
                        crate::search::Match::Contents => (None, Some(query_text.to_owned())),
                    };
                    let query = Query {
                        names,
                        contents,
                        enter_hidden_folders: hidden_on,
                        include_hidden: true,
                        rules: rules.clone(),
                        everything,
                        read_gate: None,
                        predicates: crow_search::Predicates::default(),
                        tag_reader: None,
                    };
                    let control = Control::new();
                    let mut hits = Vec::new();
                    let summary = crow_search::search(&root, &query, |batch| hits.extend(batch), &control);
                    assert!(summary.error.is_none(), "{query_text}: the engine failed: {:?}", summary.error);

                    let engine_paths: BTreeSet<PathBuf> = hits.iter().map(|hit| hit.path.clone()).collect();
                    let paths: BTreeSet<PathBuf> = paths.into_iter().collect();
                    let hit_count: usize = hits
                        .iter()
                        .map(|hit| {
                            1 + match hit.kind {
                                HitKind::Content { more, .. } => more as usize,
                                HitKind::Name { .. } | HitKind::Metadata { .. } => 0,
                            }
                        })
                        .sum();
                    let files = engine_paths.len();
                    let expected_footer = if hit_count == 0 {
                        "No results".to_owned()
                    } else {
                        let results =
                            if hit_count == 1 { "1 result".to_owned() } else { format!("{hit_count} results") };
                        if hit_count > files {
                            let files = if files == 1 { "1 file".to_owned() } else { format!("{files} files") };
                            format!("{results} in {files}")
                        } else {
                            results
                        }
                    };

                    let run = format!("{query_text:?}, hidden {hidden_on}, everything {everything}, mode {mode:?}");
                    if paths != engine_paths {
                        failures.push(format!(
                            "{run}: app paths differ from the engine\n  app only: {:?}\n  engine only: {:?}",
                            paths.difference(&engine_paths).collect::<Vec<_>>(),
                            engine_paths.difference(&paths).collect::<Vec<_>>()
                        ));
                    }
                    if footer != expected_footer {
                        failures.push(format!("{run}: footer {footer:?}, expected {expected_footer:?}"));
                    }
                    if skipped != summary.skipped.len() {
                        failures
                            .push(format!("{run}: app skipped {skipped}, engine skipped {}", summary.skipped.len()));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "the corpus matrix failed:\n{}", failures.join("\n"));
}

#[gpui::test]
fn search_scope_controls_fit_with_a_long_folder_name(cx: &mut TestAppContext) {
    let root = corpus_fixture("search-scope-with-a-long-folder-name");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("backup");
    wait_for_search(&view, &mut cx);

    for (width, all_sets) in [(1280., false), (640., false), (640., true)] {
        if all_sets {
            cx.update(|_, cx| {
                let ui = cx.global_mut::<crate::ui::Ui>();
                ui.exclude.dependencies.enabled = Some(true);
                ui.exclude.media.enabled = Some(true);
                ui.exclude.hidden.enabled = Some(true);
                ui.exclude.system.enabled = Some(true);
                ui.exclude_generation += 1;
            });
        }
        cx.simulate_resize(size(px(width), px(800.)));
        cx.run_until_parked();
        let bar = cx.debug_bounds("search-scope-bar").expect("scope bar");
        for selector in ["search-scope-folder", "search-scope-home", "search-scope-this-mac", "search-skip-switch"] {
            let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector} at {width}"));
            assert!(bounds.left() >= bar.left() && bounds.right() <= bar.right(), "{selector} at {width}: {bounds:?}");
        }
        let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
        let before = search.read_with(&cx, |search, _| search.everything());
        click_selector(&mut cx, "search-skip-switch");
        assert_ne!(search.read_with(&cx, |search, _| search.everything()), before);
    }
}

#[gpui::test]
fn search_scope_buttons_switch_scope(cx: &mut TestAppContext) {
    let root = fixture("search-scope");
    std::fs::write(root.join("notes.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");

    // The Folder segment names the folder and speaks its full path.
    let folder = search.read_with(&cx, |search, _| search.folder().to_path_buf());
    let folder_label = cx
        .update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec())
        .into_iter()
        .find(|element| element.selector.as_deref() == Some("search-scope-folder"))
        .and_then(|element| element.label)
        .unwrap_or_default();
    assert!(
        folder_label.starts_with(&format!("Search in {}, ", crate::style::display_name(&folder))),
        "{folder_label}"
    );
    assert!(folder_label.ends_with(&folder.display().to_string()), "{folder_label}");

    // Empty query: switching scope starts no walk, Home or Spotlight.
    click_selector(&mut cx, "search-scope-home");
    settle(&view, &mut cx);
    assert_eq!(search.read_with(&cx, |search, _| search.scope()), crate::search::Scope::Home);

    click_selector(&mut cx, "search-scope-this-mac");
    settle(&view, &mut cx);
    assert_eq!(search.read_with(&cx, |search, _| search.scope()), crate::search::Scope::ThisMac);

    click_selector(&mut cx, "search-scope-folder");
    settle(&view, &mut cx);
    assert_eq!(search.read_with(&cx, |search, _| search.scope()), crate::search::Scope::Folder);

    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(paths.contains(&root.join("notes.txt")), "{paths:?}");
}

#[gpui::test]
fn search_home_key_switches_scope(cx: &mut TestAppContext) {
    let root = fixture("search-home-key");
    std::fs::write(root.join("needle.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    // Home is the fixture, so ⇧⌘H never walks the developer's home folder.
    cx.update(|_, cx| {
        cx.global_mut::<crate::ui::Ui>().home = root.to_path_buf();
    });

    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert_eq!(search.read_with(&cx, |search, _| search.scope()), crate::search::Scope::Folder);

    // From the field: the scope changes and the field keeps focus.
    cx.simulate_keystrokes("cmd-shift-h");
    settle(&view, &mut cx);
    assert_eq!(search.read_with(&cx, |search, _| search.scope()), crate::search::Scope::Home);
    assert!(search_input_focused(&view, &mut cx), "focus stays in the field");

    // From the results: the same key changes the scope without selecting a row.
    click_selector(&mut cx, "search-scope-folder");
    settle(&view, &mut cx);
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("down");
    assert!(search_results_focused(&view, &mut cx), "↓ enters the results");
    cx.simulate_keystrokes("cmd-shift-h");
    wait_for_search(&view, &mut cx);
    assert_eq!(search.read_with(&cx, |search, _| search.scope()), crate::search::Scope::Home);
}

#[gpui::test]
fn search_everything_turns_the_rules_off(cx: &mut TestAppContext) {
    let root = fixture("search-rules");
    std::fs::create_dir_all(root.join("node_modules/pkg")).expect("create fixture");
    std::fs::write(root.join("node_modules/pkg/needle.txt"), "needle\n").expect("create fixture");
    std::fs::write(root.join("outside.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);

    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(paths.contains(&root.join("outside.txt")));
    assert!(!paths.iter().any(|path| path.ends_with("node_modules/pkg/needle.txt")), "{paths:?}");
    assert!(search.read_with(&cx, |search, _| search.skipped_count()) > 0);

    cx.simulate_keystrokes("cmd-shift-a");
    wait_for_search(&view, &mut cx);
    assert!(search.read_with(&cx, |search, _| search.everything()));
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(paths.contains(&root.join("node_modules/pkg/needle.txt")), "{paths:?}");
    assert_eq!(search.read_with(&cx, |search, _| search.skipped_count()), 0);
}

#[gpui::test]
fn search_finds_dot_names_with_hidden_off(cx: &mut TestAppContext) {
    let root = corpus_fixture("search-hidden-off");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-shift-.");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_keystrokes("cmd-shift-m");
    cx.simulate_input("backup");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(paths.contains(&root.join(".backup.txt")), "{paths:?}");
    assert!(paths.contains(&root.join(".backup_excludes")), "{paths:?}");
    assert!(paths.contains(&root.join(".backup")), "the dot folder's own name: {paths:?}");
    assert!(!paths.contains(&root.join(".backup/.backup-inside.txt")), "not descended: {paths:?}");
    let index = paths.iter().position(|path| path == &root.join(".backup.txt")).expect("the dot file");
    let label = search.read_with(&cx, |search, _| search.row_label(index)).expect("a row");
    assert!(label.contains(", hidden"), "{label}");
    let skipped = search.read_with(&cx, |search, _| search.skipped_paths());
    assert!(skipped.contains(&root.join(".backup")), "the skipped list says why: {skipped:?}");
}

#[gpui::test]
fn search_everything_enters_hidden_folders(cx: &mut TestAppContext) {
    let root = corpus_fixture("search-hidden-everything");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-shift-.");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_keystrokes("cmd-shift-m");
    cx.simulate_input("backup");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(!paths.contains(&root.join(".backup/.backup-inside.txt")), "{paths:?}");

    cx.simulate_keystrokes("cmd-shift-a");
    wait_for_search(&view, &mut cx);
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(paths.contains(&root.join(".backup/.backup-inside.txt")), "{paths:?}");
    assert!(!search.read_with(&cx, |search, _| search.skipped_paths()).contains(&root.join(".backup")));
}

#[gpui::test]
fn search_row_aria_reads_line(cx: &mut TestAppContext) {
    let root = fixture("search-aria");
    std::fs::write(root.join("other.txt"), "needle in beta\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    let index = paths.iter().position(|path| path.ends_with("other.txt")).expect("content hit");
    let label = search.read_with(&cx, |search, _| search.row_label(index)).expect("a row");
    assert!(label.starts_with("other.txt, in "), "{label}");
    assert!(label.ends_with(", line 1: needle in beta"), "{label}");
}

#[gpui::test]
fn search_preview_follows_the_selection(cx: &mut TestAppContext) {
    let root = fixture("search-preview");
    std::fs::write(root.join("a-notes.txt"), "alpha\n").expect("create fixture");
    std::fs::write(root.join("b-notes.txt"), "beta\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(paths.len() >= 2, "{paths:?}");
    wait_for_preview(&view, &mut cx, &paths[0]);

    cx.simulate_keystrokes("tab");
    cx.simulate_keystrokes("down");
    wait_for_preview(&view, &mut cx, &paths[1]);
    assert_eq!(search.read_with(&cx, |search, _| search.cursor()), 1);
}

#[gpui::test]
fn search_preview_shows_in_column_view(cx: &mut TestAppContext) {
    let root = fixture("search-preview-columns");
    std::fs::write(root.join("notes.txt"), "hello\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    let path = search.read_with(&cx, |search, _| search.result_paths()).first().cloned().expect("a result");
    wait_for_preview(&view, &mut cx, &path);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview").is_some(), "the preview pane is on screen");
}

#[gpui::test]
fn search_preview_shows_the_hit_line(cx: &mut TestAppContext) {
    let root = fixture("search-preview-hit");
    let mut body = String::new();
    for n in 1..=100 {
        body.push_str(if n == 80 { "needle on line 80\n" } else { "filler\n" });
    }
    std::fs::write(root.join("deep.txt"), body).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    wait_for_preview(&view, &mut cx, &root.join("deep.txt"));
    let (hit, text) = search.read_with(&cx, |search, _| search.preview_excerpt()).expect("an excerpt");
    assert_eq!(hit, 80);
    assert!(text.lines().any(|line| line == "needle on line 80"), "{text}");
}

#[gpui::test]
fn search_results_vim_j_k_move_the_cursor(cx: &mut TestAppContext) {
    let root = fixture("search-vim-results");
    std::fs::write(root.join("notes-a.txt"), "alpha\n").expect("create fixture");
    std::fs::write(root.join("notes-b.txt"), "beta\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert!(search.read_with(&cx, |search, _| search.result_paths()).len() >= 2);
    cx.simulate_keystrokes("tab");
    assert_eq!(search.read_with(&cx, |search, _| search.cursor()), 0);
    cx.simulate_keystrokes("j");
    assert_eq!(search.read_with(&cx, |search, _| search.cursor()), 1);
    cx.simulate_keystrokes("k");
    assert_eq!(search.read_with(&cx, |search, _| search.cursor()), 0);
}

#[gpui::test]
fn search_name_hits_outrank_content_hits(cx: &mut TestAppContext) {
    let root = fixture("search-order");
    std::fs::write(root.join("m5-notes.md"), "nothing\n").expect("create fixture");
    std::fs::write(root.join("deep.txt"), "m5 lives here\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("m5");
    wait_for_search(&view, &mut cx);
    let paths = view.read_with(&cx, |w, cx| w.search.as_ref().expect("search").read(cx).result_paths());
    assert_eq!(paths.first().and_then(|path| path.file_name()), Some("m5-notes.md".as_ref()), "{paths:?}");
    assert!(paths.iter().any(|path| path.ends_with("deep.txt")), "{paths:?}");
}

#[gpui::test]
fn search_selects_the_best_first_row_until_the_user_moves(cx: &mut TestAppContext) {
    let root = fixture("search-selection");
    // Name hits live outside the walked root, so the real "qqzz" search finds nothing.
    let outside = root.parent().expect("temp parent").join(format!("crow-qqzz-{}", std::process::id()));
    std::fs::create_dir_all(&outside).expect("create fixture");
    let name_path = outside.join("qqzz-zebra.txt");
    std::fs::write(&name_path, "nothing\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    cx.simulate_input("qqzz");
    wait_for_search(&view, &mut cx);
    let hit = |path: PathBuf, kind: HitKind, score| Hit {
        path,
        is_dir: false,
        hidden: false,
        score,
        kind,
        modified: None,
        size: 0,
    };

    // The walker found a content hit first; the name hit arrives in a later batch.
    let content = hit(
        root.join("notes.txt"),
        HitKind::Content { line: 1, text: "qqzz lives here".to_owned(), ranges: test_ranges(0, 4), more: 0 },
        0,
    );
    search.update(&mut cx, |search, cx| search.add_test_hits(vec![content], cx));
    assert_eq!(
        search.read_with(&cx, |search, _| search.selected_entry()).map(|(path, _)| path),
        Some(root.join("notes.txt"))
    );

    let name = hit(name_path.clone(), HitKind::Name { ranges: test_ranges(0, 4) }, 100);
    search.update(&mut cx, |search, cx| search.add_test_hits(vec![name], cx));
    wait_for_preview(&view, &mut cx, &name_path);
    assert_eq!(search.read_with(&cx, |search, _| search.cursor()), 0);
    assert_eq!(search.read_with(&cx, |search, _| search.selected_entry()).map(|(path, _)| path), Some(name_path));
}

#[gpui::test]
fn search_keeps_the_users_row_when_better_rows_arrive(cx: &mut TestAppContext) {
    let root = fixture("search-selection-moved");
    let outside = root.parent().expect("temp parent").join(format!("crow-qqzz-moved-{}", std::process::id()));
    std::fs::create_dir_all(&outside).expect("create fixture");
    let first_path = outside.join("qqzz-zebra.txt");
    let better_path = outside.join("qqzz-better.txt");
    std::fs::write(&first_path, "nothing\n").expect("create fixture");
    std::fs::write(&better_path, "nothing\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    cx.simulate_input("qqzz");
    wait_for_search(&view, &mut cx);
    let hit = |path: PathBuf, kind: HitKind, score| Hit {
        path,
        is_dir: false,
        hidden: false,
        score,
        kind,
        modified: None,
        size: 0,
    };
    let first = hit(first_path, HitKind::Name { ranges: test_ranges(0, 4) }, 100);
    let content = hit(
        root.join("notes.txt"),
        HitKind::Content { line: 1, text: "qqzz lives here".to_owned(), ranges: test_ranges(0, 4), more: 0 },
        0,
    );
    search.update(&mut cx, |search, cx| search.add_test_hits(vec![content, first], cx));
    settle(&view, &mut cx);

    cx.simulate_keystrokes("tab");
    cx.simulate_keystrokes("down");
    assert_eq!(search.read_with(&cx, |search, _| search.cursor()), 1);
    assert_eq!(
        search.read_with(&cx, |search, _| search.selected_entry()).map(|(path, _)| path),
        Some(root.join("notes.txt"))
    );

    let better = hit(better_path, HitKind::Name { ranges: test_ranges(0, 4) }, 200);
    search.update(&mut cx, |search, cx| search.add_test_hits(vec![better], cx));
    assert_eq!(search.read_with(&cx, |search, _| search.cursor()), 2, "the user's row moved down");
    assert_eq!(
        search.read_with(&cx, |search, _| search.selected_entry()).map(|(path, _)| path),
        Some(root.join("notes.txt"))
    );
}

#[gpui::test]
fn search_contiguous_name_hits_come_before_contents_and_weak_names(cx: &mut TestAppContext) {
    let root = fixture("search-weak-names");
    let outside = TestRoot::new("crow-qqzz-order-");
    std::fs::create_dir_all(&outside).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    cx.simulate_input("qqzz");
    wait_for_search(&view, &mut cx);
    let strong = outside.join("qqzz-zebra.txt");
    let weak = outside.join("q-a-q-b-z-c-z.txt");
    let content = root.join("notes.txt");
    let hit = |path: PathBuf, kind: HitKind, score| Hit {
        path,
        is_dir: false,
        hidden: false,
        score,
        kind,
        modified: None,
        size: 0,
    };
    search.update(&mut cx, |search, cx| {
        search.add_test_hits(
            vec![
                hit(
                    content.clone(),
                    HitKind::Content {
                        line: 1,
                        text: "qqzz lives here".to_owned(),
                        ranges: test_ranges(0, 4),
                        more: 0,
                    },
                    0,
                ),
                hit(weak.clone(), HitKind::Name { ranges: vec![0..1, 2..3, 4..6, 7..8] }, 80),
                hit(strong.clone(), HitKind::Name { ranges: test_ranges(0, 4) }, 100),
            ],
            cx,
        );
    });
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert_eq!(paths, [strong, content, weak]);
}

/// Open search on a fixture that finds nothing for `qqzz`, ready for synthetic hits.
fn open_search(
    name: &str,
    cx: &mut TestAppContext,
) -> (PathBuf, Entity<CrowWindow>, Entity<crate::search::SearchView>, VisualTestContext) {
    let root = fixture(name);
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    cx.simulate_input("qqzz");
    wait_for_search(&view, &mut cx);
    (root.to_path_buf(), view, search, cx)
}

fn fill_other_rows(search: &Entity<crate::search::SearchView>, root: &Path, cx: &mut VisualTestContext) {
    let hits: Vec<Hit> = (0..MAX_OTHER_ROWS).map(|i| content_hit(root.join(format!("content-{i:05}.txt")))).collect();
    search.update(cx, |search, cx| search.add_test_hits(hits, cx));
}

#[gpui::test]
fn strong_name_after_the_cap_is_kept(cx: &mut TestAppContext) {
    let (root, _view, search, mut cx) = open_search("search-cap-strong", cx);
    fill_other_rows(&search, &root, &mut cx);
    assert!(search.read_with(&cx, |s, _| s.contents_stopped()), "filling the other budget stops contents");
    assert!(!search.read_with(&cx, |s, _| s.control_cancelled()), "names keep the walk alive");

    let strong = root.join("qqzz-exact.txt");
    search.update(&mut cx, |search, cx| search.add_test_hits(vec![strong_hit(strong.clone())], cx));
    assert_eq!(search.read_with(&cx, |s, _| s.result_count()), MAX_OTHER_ROWS + 1);
    assert_eq!(
        search.read_with(&cx, |s, _| s.result_paths().first().cloned()),
        Some(strong),
        "the strong row is first"
    );
    assert!(search.read_with(&cx, |s, _| s.contents_stopped()));
    assert!(!search.read_with(&cx, |s, _| s.control_cancelled()), "names keep the walk alive");
}

#[gpui::test]
fn weak_hits_after_the_cap_are_counted(cx: &mut TestAppContext) {
    let (root, _view, search, mut cx) = open_search("search-cap-weak", cx);
    fill_other_rows(&search, &root, &mut cx);
    let strong = root.join("qqzz-exact.txt");
    search.update(&mut cx, |search, cx| search.add_test_hits(vec![strong_hit(strong)], cx));

    let mut hits = Vec::new();
    for i in 0..5 {
        hits.push(weak_hit(root.join(format!("weak-{i}.txt"))));
        hits.push(content_hit(root.join(format!("late-content-{i}.txt"))));
    }
    search.update(&mut cx, |search, cx| search.add_test_hits(hits, cx));
    assert_eq!(search.read_with(&cx, |s, _| s.result_count()), MAX_OTHER_ROWS + 1, "no new rows fit");
    assert_eq!(search.read_with(&cx, |s, _| s.dropped()), 10);

    // Rejected rows must not hide a later strong name in the same engine batch.
    let late_strong = root.join("qqzz-late.txt");
    let hits = vec![content_hit(root.join("rejected-again.txt")), strong_hit(late_strong.clone())];
    search.update(&mut cx, |search, cx| search.add_test_hits(hits, cx));
    assert_eq!(search.read_with(&cx, |s, _| s.result_count()), MAX_OTHER_ROWS + 2, "only the strong name fits");
    assert!(search.read_with(&cx, |s, _| s.result_paths().contains(&late_strong)));
    assert_eq!(search.read_with(&cx, |s, _| s.dropped()), 11);
}

#[gpui::test]
fn strong_names_cap_cancels(cx: &mut TestAppContext) {
    let (root, _view, search, mut cx) = open_search("search-cap-strong-only", cx);
    let hits: Vec<Hit> = (0..=MAX_STRONG_ROWS).map(|i| strong_hit(root.join(format!("qqzz-{i:05}.txt")))).collect();
    search.update(&mut cx, |search, cx| search.add_test_hits(hits, cx));
    assert!(search.read_with(&cx, |s, _| s.names_capped()));
    assert!(search.read_with(&cx, |s, _| s.control_cancelled()), "filling the strong budget cancels the walk");
    assert_eq!(search.read_with(&cx, |s, _| s.result_count()), MAX_STRONG_ROWS);
    assert_eq!(search.read_with(&cx, |s, _| s.dropped()), 0);
}

#[gpui::test]
fn contents_only_cap_cancels(cx: &mut TestAppContext) {
    let (root, view, search, mut cx) = open_search("search-cap-contents", cx);
    search.update(&mut cx, |search, cx| search.set_match(crate::search::Match::Contents, cx));
    wait_for_search(&view, &mut cx);
    assert_eq!(search.read_with(&cx, |s, _| s.effective_match()), crate::search::Match::Contents);

    let hits: Vec<Hit> = (0..=MAX_OTHER_ROWS).map(|i| content_hit(root.join(format!("content-{i:05}.txt")))).collect();
    search.update(&mut cx, |search, cx| search.add_test_hits(hits, cx));
    assert!(search.read_with(&cx, |s, _| s.contents_stopped()));
    assert!(search.read_with(&cx, |s, _| s.control_cancelled()), "nothing more can be shown");
    assert_eq!(search.read_with(&cx, |s, _| s.dropped()), 1);
    assert_eq!(search.read_with(&cx, |s, _| s.result_count()), MAX_OTHER_ROWS);
}

#[gpui::test]
fn late_strong_name_keeps_the_cursor_row(cx: &mut TestAppContext) {
    let (root, _view, search, mut cx) = open_search("search-late-strong-selection", cx);
    let contents: Vec<Hit> = (0..30).map(|i| content_hit(root.join(format!("content-{i:02}.txt")))).collect();
    search.update(&mut cx, |search, cx| search.add_test_hits(contents, cx));
    cx.simulate_keystrokes("tab");
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("down");
    let selected = root.join("content-02.txt");
    assert_eq!(search.read_with(&cx, |s, _| s.cursor()), 2);
    assert_eq!(search.read_with(&cx, |s, _| s.selected_entry()).map(|(path, _)| path), Some(selected.clone()));

    let strong: Vec<Hit> = (0..5).map(|i| strong_hit(root.join(format!("qqzz-{i}.txt")))).collect();
    search.update(&mut cx, |search, cx| search.add_test_hits(strong, cx));
    assert_eq!(search.read_with(&cx, |s, _| s.cursor()), 7, "the row moved right with its new index");
    assert_eq!(
        search.read_with(&cx, |s, _| s.selected_entry()).map(|(path, _)| path),
        Some(selected),
        "the selected path does not move"
    );
}

#[gpui::test]
fn search_footer_counts_hits_and_files(cx: &mut TestAppContext) {
    let root = fixture("search-footer");
    std::fs::write(root.join("a.txt"), "needle\nx\nneedle\nneedle\n").expect("create fixture");
    std::fs::write(root.join("b.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert_eq!(search.read_with(&cx, |search, _| search.hit_count()), 4);
    assert_eq!(search.read_with(&cx, |search, _| search.result_paths().len()), 2);
    assert_eq!(search.read_with(&cx, |search, _| search.footer_summary_text()), "4 results in 2 files");
    assert!(cx.debug_bounds("search-footer").is_some());
}

#[gpui::test]
fn search_starts_in_the_configured_match_mode(cx: &mut TestAppContext) {
    let root = fixture("search-default-match");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| {
        crate::ui::set_setting(crate::ui::SettingChange::SearchMatch(crow_core::SearchMatch::Names), cx);
    });
    cx.simulate_keystrokes("cmd-f");
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert_eq!(search.read_with(&cx, |search, _| search.matching()), crate::search::Match::Names);
    cx.simulate_keystrokes("escape");
    cx.update(|_, cx| {
        crate::ui::set_setting(crate::ui::SettingChange::SearchMatch(crow_core::SearchMatch::Contents), cx);
    });
    cx.simulate_keystrokes("cmd-f");
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert_eq!(search.read_with(&cx, |search, _| search.matching()), crate::search::Match::Contents);
}

#[gpui::test]
fn search_hidden_setting_updates_an_open_search(cx: &mut TestAppContext) {
    let root = corpus_fixture("search-hidden-setting");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-shift-.");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_keystrokes("cmd-shift-m");
    cx.simulate_input("backup");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert!(
        search.read_with(&cx, |search, _| search.result_paths()).contains(&root.join(".backup.txt")),
        "the default includes dot names with Show Hidden Files off"
    );

    cx.update(|_, cx| crate::ui::set_setting(crate::ui::SettingChange::SearchIncludesHidden(false), cx));
    view.update(&mut cx, |window, cx| window.set_search_includes_hidden(false, cx));
    wait_for_search(&view, &mut cx);
    assert!(
        !search.read_with(&cx, |search, _| search.result_paths()).contains(&root.join(".backup.txt")),
        "turning the setting off leaves dot names out"
    );
    assert!(!search.read_with(&cx, |search, _| search.skipped_paths()).contains(&root.join(".backup")));
    cx.simulate_keystrokes("cmd-shift-a");
    wait_for_search(&view, &mut cx);
    assert!(
        !search.read_with(&cx, |search, _| search.result_paths()).contains(&root.join(".backup.txt")),
        "Search everything must not undo the hidden setting"
    );

    cx.update(|_, cx| crate::ui::set_setting(crate::ui::SettingChange::SearchIncludesHidden(true), cx));
    view.update(&mut cx, |window, cx| window.set_search_includes_hidden(true, cx));
    wait_for_search(&view, &mut cx);
    assert!(
        search.read_with(&cx, |search, _| search.result_paths()).contains(&root.join(".backup.txt")),
        "turning it back on finds them again"
    );
}

#[gpui::test]
fn search_skipped_link_opens_the_list_and_escape_closes_it_first(cx: &mut TestAppContext) {
    let root = fixture("search-skipped");
    std::fs::create_dir_all(root.join("node_modules/pkg")).expect("create fixture");
    std::fs::write(root.join("node_modules/pkg/needle.txt"), "needle\n").expect("create fixture");
    std::fs::write(root.join("outside.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert!(search.read_with(&cx, |search, _| search.skipped_count()) > 0);

    click_selector(&mut cx, "search-skipped-link");
    settle(&view, &mut cx);
    assert!(search.read_with(&cx, |search, _| search.skipped_open()));
    assert!(cx.debug_bounds("search-skipped-row-0").is_some());

    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_some()), "Esc closed the list, not search");
    assert!(!search.read_with(&cx, |search, _| search.skipped_open()));

    click_selector(&mut cx, "search-skipped-link");
    settle(&view, &mut cx);
    click_selector(&mut cx, "search-skipped-close");
    settle(&view, &mut cx);
    assert!(!search.read_with(&cx, |search, _| search.skipped_open()));
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "the next Esc closes search");
}

#[gpui::test]
fn search_skipped_list_groups_reasons(cx: &mut TestAppContext) {
    let root = corpus_fixture("search-skipped-groups");
    let (view, mut cx) = open(cx, &root);
    // Show Hidden Files off: dot folders are listed as skipped, not walked.
    cx.simulate_keystrokes("cmd-shift-.");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("backup");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");

    let groups = search.read_with(&cx, |search, _| search.skipped_groups());
    let headings: Vec<&str> = groups.iter().map(|(heading, _)| *heading).collect();
    assert_eq!(&headings[..3], ["Excluded", "Hidden folders", "Packages"], "{headings:?}");
    let excluded = &groups[0].1;
    for name in [".git", "build", "dist", "node_modules", "target"] {
        assert!(excluded.contains(&root.join(name)), "{name} in {excluded:?}");
    }
    assert_eq!(groups[1].1, [root.join(".backup")]);
    assert_eq!(groups[2].1, [root.join("CrowBackup.app")]);
    if std::fs::read_dir(root.join("unreadable")).is_err() {
        assert_eq!(groups[3].0, "Couldn't read");
        assert_eq!(groups[3].1, [root.join("unreadable")]);
    } else {
        assert_eq!(groups.len(), 3, "root can read the unreadable folder");
    }

    click_selector(&mut cx, "search-skipped-link");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("search-skipped-header-excluded").is_some(), "the list paints its groups");
    assert!(cx.debug_bounds("search-skipped-row-0").is_some());
}

#[gpui::test]
fn search_skipped_privacy_opens_settings(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt;
    let root = fixture("search-privacy");
    std::fs::create_dir_all(root.join("unreadable")).expect("create fixture");
    std::fs::write(root.join("unreadable/secret.txt"), "hello\n").expect("create fixture");
    let folder = root.join("unreadable");
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");
    if std::fs::read_dir(&folder).is_ok() {
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).expect("restore mode");
        println!("read_dir succeeded on mode 000 (running as root?); skipping the privacy check");
        return;
    }

    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("hello");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert_eq!(search.read_with(&cx, |search, _| search.skipped_groups()), [("Couldn't read", vec![folder.clone()])]);

    click_selector(&mut cx, "search-skipped-link");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("search-skipped-privacy").is_some(), "the unreadable group offers Full Disk Access");
    click_selector(&mut cx, "search-skipped-privacy");
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles")
    );
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).expect("restore mode");
}

#[gpui::test]
fn search_invalid_regex_shows_the_error(cx: &mut TestAppContext) {
    let root = fixture("search-error");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("/(/");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    let error = search.read_with(&cx, |search, _| search.error_text()).expect("an error");
    assert_eq!(error, "Invalid pattern: unclosed group");
    assert!(!error.contains('\n'), "{error}");
    assert!(search.read_with(&cx, |search, _| search.result_paths().is_empty()));
    let footer = search.read_with(&cx, |search, _| search.footer_summary_text());
    assert_eq!(footer, "Invalid pattern: unclosed group");
}

#[gpui::test]
fn search_switch_flips_rules(cx: &mut TestAppContext) {
    let root = fixture("search-switch");
    std::fs::create_dir_all(root.join("node_modules/pkg")).expect("create fixture");
    std::fs::write(root.join("node_modules/pkg/needle.txt"), "needle\n").expect("create fixture");
    std::fs::write(root.join("outside.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert!(!search.read_with(&cx, |search, _| search.everything()));

    click_selector(&mut cx, "search-skip-switch");
    wait_for_search(&view, &mut cx);
    assert!(search.read_with(&cx, |search, _| search.everything()));
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(paths.contains(&root.join("node_modules/pkg/needle.txt")), "{paths:?}");

    click_selector(&mut cx, "search-skip-switch");
    wait_for_search(&view, &mut cx);
    assert!(!search.read_with(&cx, |search, _| search.everything()));
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(!paths.iter().any(|path| path.ends_with("node_modules/pkg/needle.txt")), "{paths:?}");
}

#[gpui::test]
fn search_switch_hidden_for_this_mac(cx: &mut TestAppContext) {
    let root = fixture("search-switch-spotlight");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("search-skip-switch").is_some());
    click_selector(&mut cx, "search-scope-this-mac");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("search-skip-switch").is_none());
}

#[gpui::test]
fn search_shift_cmd_a_from_toolbar_field_flips_rules(cx: &mut TestAppContext) {
    let root = fixture("search-switch-key");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    focus_search_input(&view, &mut cx);
    cx.simulate_keystrokes("cmd-shift-a");
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert!(search.read_with(&cx, |search, _| search.everything()));
}

#[gpui::test]
fn search_opened_with_everything_shows_switch_off(cx: &mut TestAppContext) {
    let root = fixture("search-open-everything");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-shift-a");
    settle(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert!(search.read_with(&cx, |search, _| search.everything()));
    assert!(cx.debug_bounds("search-skip-switch").is_some());
}

#[gpui::test]
fn search_shift_cmd_m_cycles_the_match_mode(cx: &mut TestAppContext) {
    let root = fixture("search-cycle");
    std::fs::write(root.join("needle.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    focus_search_input(&view, &mut cx);
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    focus_search_input(&view, &mut cx);

    cx.simulate_keystrokes("cmd-shift-m");
    assert_eq!(search.read_with(&cx, |search, _| search.matching()), crate::search::Match::Names);
    focus_search_input(&view, &mut cx);
    cx.simulate_keystrokes("cmd-shift-m");
    assert_eq!(search.read_with(&cx, |search, _| search.matching()), crate::search::Match::Contents);
    focus_search_input(&view, &mut cx);
    cx.simulate_keystrokes("cmd-shift-m");
    assert_eq!(search.read_with(&cx, |search, _| search.matching()), crate::search::Match::All);
}

#[gpui::test]
fn search_idle_shows_for_empty_query(cx: &mut TestAppContext) {
    let root = fixture("search-idle-again");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    cx.simulate_input("x");
    wait_for_search(&view, &mut cx);
    assert!(cx.debug_bounds("search-idle").is_none());
    cx.simulate_keystrokes("backspace");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("search-idle").is_some(), "an empty query shows the quiet hint");
}

#[gpui::test]
fn search_field_flags_a_regular_expression_only_when_slashes_wrap_it(cx: &mut TestAppContext) {
    let root = fixture("search-regex-badge");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    cx.simulate_input("fn");
    wait_for_search(&view, &mut cx);
    assert!(cx.debug_bounds("search-regex").is_none(), "a plain query has no badge");
    cx.simulate_input("/");
    cx.simulate_keystrokes("home");
    cx.simulate_input("/");
    wait_for_search(&view, &mut cx);
    assert!(cx.debug_bounds("search-regex").is_some(), "/fn/ is a regular expression");
}

#[gpui::test]
fn search_field_click_opens_search_with_focus_in_the_field(cx: &mut TestAppContext) {
    let root = fixture("toolbar-search-click");
    std::fs::write(root.join("notes.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "toolbar-search");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_some()), "the field opens search");
    focus_search_input(&view, &mut cx);
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let paths = view.read_with(&cx, |w, cx| w.search.as_ref().expect("search").read(cx).result_paths());
    assert!(paths.contains(&root.join("notes.txt")), "{paths:?}");
}

#[gpui::test]
fn cmd_f_focuses_the_field_when_search_is_open(cx: &mut TestAppContext) {
    let root = fixture("toolbar-cmd-f");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    let focus = view.read_with(&cx, |w, cx| w.search.as_ref().expect("search").read(cx).input_focus_handle(cx));
    assert!(!cx.update(|window, _| focus.is_focused(window)), "tab moved focus to the results");
    cx.simulate_keystrokes("cmd-f");
    focus_search_input(&view, &mut cx);
    cx.simulate_input("x");
    let query = view.read_with(&cx, |w, cx| w.search.as_ref().expect("search").read(cx).query_text(cx));
    assert_eq!(query, "x", "the whole query was selected");
}

#[gpui::test]
fn escape_in_the_field_closes_search_and_restores_pane_focus(cx: &mut TestAppContext) {
    let root = fixture("search-close");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    cx.simulate_keystrokes("escape");
    assert!(view.read_with(&cx, |w, _| w.search.is_none()));
    cx.simulate_keystrokes("n");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "type-to-select proves the pane has focus");
}

#[gpui::test]
fn done_button_closes_search(cx: &mut TestAppContext) {
    let root = fixture("search-done");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    click_selector(&mut cx, "search-done");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_none()));
    cx.simulate_keystrokes("n");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
}

#[gpui::test]
fn vim_letters_type_into_the_band_field(cx: &mut TestAppContext) {
    let root = fixture("search-vim");
    let (view, mut cx) = open(cx, &root);
    let before = (dir(&view, &cx), selected(&view, &cx));
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_keystrokes("j k / -");
    let query = view.read_with(&cx, |w, cx| w.search.as_ref().expect("search").read(cx).query_text(cx));
    assert_eq!(query, "jk/-");
    assert_eq!((dir(&view, &cx), selected(&view, &cx)), before, "no Vim motion reached the pane");
}

#[gpui::test]
fn go_to_button_opens_the_palette(cx: &mut TestAppContext) {
    let root = fixture("toolbar-go-to");
    let (view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "toolbar-go-to");
    settle(&view, &mut cx);
    let focus = view.read_with(&cx, |w, cx| w.palette.as_ref().expect("palette opens").input.read(cx).focus_handle(cx));
    assert!(cx.update(|window, _| focus.is_focused(window)), "focus is in the palette field");
    cx.simulate_keystrokes("escape");
    assert!(view.read_with(&cx, |w, _| w.palette.is_none()));
    cx.simulate_keystrokes("n");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "the pane has focus again");
}

#[gpui::test]
fn go_to_button_is_hidden_while_searching(cx: &mut TestAppContext) {
    let root = fixture("toolbar-search-band");
    let (_view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    assert!(cx.debug_bounds("toolbar-go-to").is_none());
    assert!(cx.debug_bounds("toolbar-search").is_none());
    assert!(cx.debug_bounds("search-field").is_some(), "the band's own field is there instead");
}

#[gpui::test]
fn match_names_and_contents_change_the_results(cx: &mut TestAppContext) {
    let root = fixture("search-match");
    std::fs::write(root.join("alpha/needle.txt"), "nothing\n").expect("create fixture");
    std::fs::write(root.join("beta/other.txt"), "needle in beta\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    let has = |cx: &VisualTestContext, path: &Path| {
        search.read_with(cx, |search, _| search.result_paths().iter().any(|p| p == path))
    };
    let (name_hit, content_hit) = (root.join("alpha/needle.txt"), root.join("beta/other.txt"));
    assert!(has(&cx, &name_hit) && has(&cx, &content_hit), "All searches names and contents");

    click_selector(&mut cx, "search-match-names");
    wait_for_search(&view, &mut cx);
    assert!(has(&cx, &name_hit), "the name hit stays");
    assert!(!has(&cx, &content_hit), "no file is read, so the content hit is gone");
    focus_search_input(&view, &mut cx);

    click_selector(&mut cx, "search-match-contents");
    wait_for_search(&view, &mut cx);
    assert!(!has(&cx, &name_hit), "name-only hits are dropped");
    assert!(has(&cx, &content_hit));
    focus_search_input(&view, &mut cx);

    click_selector(&mut cx, "search-match-all");
    wait_for_search(&view, &mut cx);
    assert!(has(&cx, &name_hit) && has(&cx, &content_hit));
    focus_search_input(&view, &mut cx);
}

#[gpui::test]
fn spotlight_scope_disables_the_match_control(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("search-match-spotlight");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    click_selector(&mut cx, "search-match-contents");
    wait_for_search(&view, &mut cx);
    assert_eq!(search.read_with(&cx, |search, _| search.effective_match()), crate::search::Match::Contents);

    effect_calls(&mut cx);
    click_selector(&mut cx, "search-scope-this-mac");
    wait_for_search(&view, &mut cx);
    let calls = effect_calls(&mut cx);
    assert!(calls.iter().any(|call| matches!(call, Call::Spotlight(query) if query == "notes")), "{calls:?}");
    assert_eq!(
        search.read_with(&cx, |search, _| search.effective_match()),
        crate::search::Match::Names,
        "Spotlight searches names only"
    );
    click_selector(&mut cx, "search-match-all");
    assert_eq!(
        search.read_with(&cx, |search, _| search.matching()),
        crate::search::Match::Contents,
        "the stored choice survives, and clicks on Spotlight change nothing"
    );
    click_selector(&mut cx, "search-scope-folder");
    settle(&view, &mut cx);
    assert_eq!(search.read_with(&cx, |search, _| search.effective_match()), crate::search::Match::Contents);
}

#[gpui::test]
fn switching_tabs_closes_search(cx: &mut TestAppContext) {
    let root = fixture("search-tabs");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-t");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("cmd-shift-]");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "switching tabs closes search");
    cx.simulate_keystrokes("n");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "the new tab's pane has focus");
}

#[gpui::test]
fn clicking_the_active_tab_keeps_search_open(cx: &mut TestAppContext) {
    let root = fixture("search-tab-click");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-t");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    let bounds = cx.debug_bounds("tab-1").expect("active tab on screen");
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_some()), "the active tab is not a switch");
    let bounds = cx.debug_bounds("tab-0").expect("other tab on screen");
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "switching tabs closes search");
}

fn sidebar_focused(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) -> bool {
    let focus = view.read_with(cx, |w, cx| w.sidebar.read(cx).focus_handle(cx));
    cx.update(|window, _| focus.is_focused(window))
}

fn search_input_focused(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) -> bool {
    let focus = view.read_with(cx, |w, cx| w.search.as_ref().expect("search open").read(cx).input_focus_handle(cx));
    cx.update(|window, _| focus.is_focused(window))
}

fn search_results_focused(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) -> bool {
    let focus = view.read_with(cx, |w, cx| w.search.as_ref().expect("search open").read(cx).results_focus_handle());
    cx.update(|window, _| focus.is_focused(window))
}

#[gpui::test]
fn search_down_from_field_focuses_results(cx: &mut TestAppContext) {
    let root = fixture("search-down-field");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("a");
    wait_for_search(&view, &mut cx);
    let paths = view.read_with(&cx, |w, cx| {
        let search = w.search.as_ref().expect("search open").read(cx);
        assert!(search.result_count() >= 2, "two name hits: {}", search.result_count());
        search.result_paths()
    });

    cx.simulate_keystrokes("down");
    assert!(search_results_focused(&view, &mut cx), "↓ moves into the results");
    let (cursor, selected) = view.read_with(&cx, |w, cx| {
        let search = w.search.as_ref().expect("search open").read(cx);
        (search.cursor(), search.selected_entry().map(|(path, _)| path))
    });
    assert_eq!(cursor, 0, "row 0 unless the user moved");
    assert_eq!(selected.as_deref(), Some(paths[0].as_path()), "row 0 is selected");

    cx.simulate_keystrokes("down");
    let (cursor, selected) = view.read_with(&cx, |w, cx| {
        let search = w.search.as_ref().expect("search open").read(cx);
        (search.cursor(), search.selected_entry().map(|(path, _)| path))
    });
    assert_eq!(cursor, 1, "↓ again moves on");
    assert_eq!(selected.as_deref(), Some(paths[1].as_path()));
}

#[gpui::test]
fn search_return_in_the_field_moves_to_the_first_result(cx: &mut TestAppContext) {
    let root = fixture("search-return-field");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("alpha");
    wait_for_search(&view, &mut cx);
    let first = view.read_with(&cx, |w, cx| w.search.as_ref().expect("search open").read(cx).result_paths()[0].clone());

    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "Return in the field opens nothing");
    assert!(search_results_focused(&view, &mut cx), "Return moves into the results");
    let selected = view.read_with(&cx, |w, cx| {
        w.search.as_ref().expect("search open").read(cx).selected_entry().map(|(path, _)| path)
    });
    assert_eq!(selected.as_deref(), Some(first.as_path()), "on the first result");

    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"), "Return in the results opens it");
}

#[gpui::test]
fn search_result_menu_lists_its_items_and_runs_them(cx: &mut TestAppContext) {
    use crate::effects::Call;
    use crate::palette::CommandId;
    let root = fixture("search-menu");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search open");
    let path = search.read_with(&cx, |s, _| s.result_paths()[0].clone());
    effect_calls(&mut cx);

    let at = row_center(&mut cx, "search-row-0");
    right_click(&mut cx, at);
    cx.run_until_parked();
    assert_eq!(search.read_with(&cx, |s, _| s.menu()), Some(0), "right-click opens the row's menu");
    let entries: Vec<crow_macos::ContextMenuEntry> = effect_calls(&mut cx)
        .into_iter()
        .find_map(|call| match call {
            Call::ContextMenu(entries) => Some(entries),
            _ => None,
        })
        .expect("the menu was built");
    let titles: Vec<&str> = entries
        .iter()
        .filter_map(|entry| match entry {
            crow_macos::ContextMenuEntry::Item { title, .. } => Some(title.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        titles,
        ["Open", "Reveal in Folder", "Quick Look", "Show Info", "Copy", "Cut", "Copy Path", "Move to Trash"]
    );
    let copy_path = entries
        .iter()
        .find_map(|entry| match entry {
            crow_macos::ContextMenuEntry::Item { title, shortcut, .. } if title == "Copy Path" => {
                Some(shortcut.clone())
            }
            _ => None,
        })
        .expect("Copy Path is in the menu");
    assert_eq!(
        copy_path,
        Some(crow_macos::MenuShortcut { key: "c".into(), cmd: true, shift: false, alt: true, ctrl: false }),
        "Copy Path shows the same ⌥⌘C as the file list"
    );

    // Copy Path writes the row's path.
    let ix = crate::context_menu::search_slots()
        .iter()
        .position(|slot| slot.is_some_and(|(id, _)| id == CommandId::CopyPath))
        .expect("Copy Path is in the menu");
    search.update_in(&mut cx, |search, window, cx| search.choose_menu_item(Some(ix), window, cx));
    cx.run_until_parked();
    assert_eq!(
        cx.read(|cx| crate::effects::recording(cx).and_then(|recorder| recorder.text())),
        Some(path.to_string_lossy().into_owned())
    );

    // Show Info opens the right column on its Info tab.
    let at = row_center(&mut cx, "search-row-0");
    right_click(&mut cx, at);
    cx.run_until_parked();
    let ix = crate::context_menu::search_slots()
        .iter()
        .position(|slot| slot.is_some_and(|(id, _)| id == CommandId::ShowInfo))
        .expect("Show Info is in the menu");
    search.update_in(&mut cx, |search, window, cx| search.choose_menu_item(Some(ix), window, cx));
    settle(&view, &mut cx);
    assert_eq!(
        view.read_with(&cx, |w, cx| w.info.read(cx).tab()),
        crate::info_pane::InfoTab::Info,
        "the search result's Show Info opened the Info tab"
    );

    // Ctrl-click opens it too, and Move to Trash runs once.
    let at = row_center(&mut cx, "search-row-0");
    cx.simulate_click(at, gpui::Modifiers { control: true, ..Default::default() });
    cx.run_until_parked();
    assert_eq!(search.read_with(&cx, |s, _| s.menu()), Some(0), "Ctrl-click opens the menu");
    let ix = crate::context_menu::search_slots()
        .iter()
        .position(|slot| slot.is_some_and(|(id, _)| id == CommandId::MoveToTrash))
        .expect("Move to Trash is in the menu");
    search.update_in(&mut cx, |search, window, cx| search.choose_menu_item(Some(ix), window, cx));
    settle(&view, &mut cx);
    assert!(!root.join("notes.txt").exists(), "the menu's Move to Trash ran once");
}

#[gpui::test]
fn search_result_menu_appends_an_opted_in_plugin_command(cx: &mut TestAppContext) {
    use crate::effects::Call;
    use crow_core::{CommandTarget, Descriptor, DescriptorSource, ExtensionId, ExtensionKind, LocalId, PluginId};
    let root = fixture("search-plugin-menu");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search open");

    let id = ExtensionId::new(PluginId::parse("example.test").unwrap(), LocalId::parse("copy-relative").unwrap());
    let mut descriptor = Descriptor::new(
        ExtensionKind::Command,
        id.clone(),
        "Copy Relative Path".into(),
        DescriptorSource::Function("run".into()),
    );
    descriptor.applies_to = CommandTarget::Selection;
    descriptor.context_menu = true;
    let mut snapshot = crate::plugins::PublishedSurfaces::default();
    snapshot.extensions.insert(
        id,
        crate::plugins::PublishedExtension {
            generation: 7,
            package: "P1B Fixture".into(),
            read_allowed: false,
            descriptor,
        },
    );
    cx.update(|_, cx| {
        cx.global_mut::<crate::plugins::Plugins>().surfaces.publish_rows_for_test(snapshot);
    });

    effect_calls(&mut cx);
    let at = row_center(&mut cx, "search-row-0");
    right_click(&mut cx, at);
    cx.run_until_parked();
    assert!(search.read_with(&cx, |s, _| s.menu()).is_some(), "the row menu opened");
    let entries = effect_calls(&mut cx)
        .into_iter()
        .find_map(|call| match call {
            Call::ContextMenu(entries) => Some(entries),
            _ => None,
        })
        .expect("the menu was built");
    let titles: Vec<&str> = entries
        .iter()
        .filter_map(|entry| match entry {
            crow_macos::ContextMenuEntry::Item { title, .. } => Some(title.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(titles.last(), Some(&"Copy Relative Path"), "{titles:?}");
}

#[gpui::test]
fn shipped_fixture_command_runs_through_the_real_service(cx: &mut TestAppContext) {
    use crate::effects::Call;
    use crow_core::PluginId;
    let root = fixture("plugin-palette");
    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plugins/p1b-fixture");
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), |cx| {
        let config = cx.global::<crate::ui::Ui>().config_dir.clone();
        let plugin = config.join("plugins/p1b-fixture");
        copy_tree(&fixture_dir, &plugin);
        let package = crow_plugin::load_package(&plugin, &crow_plugin::Limits::default()).expect("fixture package");
        crow_plugin::grants::approve(&config.join("plugins.toml"), &package.manifest.id, &package)
            .expect("approve fixture");
        crate::plugins::start_for_tests(cx, config);
    });
    let id = PluginId::parse("example.p1b-fixture").expect("fixture id");
    for _ in 0..400 {
        cx.cx.update(crate::plugins::poll);
        cx.run_until_parked();
        let running = cx.read(|cx| {
            cx.global::<crate::plugins::Plugins>()
                .inventory
                .plugins
                .iter()
                .any(|plugin| plugin.id.as_ref() == Some(&id) && plugin.state == crow_plugin::PluginState::Running)
        });
        if running {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        cx.read(|cx| cx
            .global::<crate::plugins::Plugins>()
            .inventory
            .plugins
            .iter()
            .any(|plugin| { plugin.id.as_ref() == Some(&id) && plugin.state == crow_plugin::PluginState::Running })),
        "the shipped fixture reaches Running"
    );

    let run = |cx: &mut VisualTestContext, saved_context: &crate::plugins::FileCommandContext| {
        effect_calls(cx);
        // Wait for this run's write, not the previous run's text.
        cx.update(|_, cx| {
            let recorder = crate::effects::recording(cx).expect("tests install recording effects");
            recorder.clear_text();
            recorder.take_written();
        });
        cx.simulate_keystrokes("cmd-k");
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.palette.is_some()), "⌘K opens the palette");
        cx.simulate_input(">copy relative");
        cx.run_until_parked();
        let (mode, text) = view.read_with(cx, |view, cx| {
            let palette = view.palette.as_ref().expect("palette");
            (palette.mode, palette.input.read(cx).text().to_owned())
        });
        assert_eq!(mode, crate::window::palette_view::PaletteMode::Commands, "typed > enters command mode: {text:?}");
        assert_eq!(text, "copy relative");
        let names = view.read_with(cx, |view, _| view.palette_row_names());
        assert!(
            names.iter().any(|name| name == "Copy Relative Path"),
            "the fixture command is in the palette: {names:?}"
        );
        let item = view.read_with(cx, |view, _| {
            view.palette.as_ref().and_then(|palette| palette.listing.items.get(palette.cursor)).cloned()
        });
        assert!(
            matches!(item, Some(crate::palette::Item::PluginCommand { .. })),
            "the command row is selected: item={item:?} rows={names:?}"
        );
        let focused =
            view.read_with(cx, |view, cx| view.palette.as_ref().expect("palette").input.read(cx).focus_handle(cx));
        assert!(cx.update(|window, _| focused.is_focused(window)), "the palette field owns the keys");
        let Some(crate::palette::Item::PluginCommand { command, .. }) = item else { panic!("plugin row") };
        let action = crate::actions::PluginCommand { extension: command.extension, generation: command.generation };
        cx.update(|_, cx| crate::plugins::restore_command_context(saved_context.clone(), cx));
        view.update_in(cx, |view, window, cx| view.run_plugin_command(&action, window, cx));
        cx.run_until_parked();
        assert!(cx.update(|window, _| window.is_window_active()), "the test window stays active");
        for _ in 0..400 {
            cx.cx.update(crate::plugins::poll);
            cx.run_until_parked();
            if cx.read(|cx| crate::effects::recording(cx).and_then(|recorder| recorder.text())).as_deref()
                == Some("notes.txt")
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // A duplicate activation would land right behind the first write.
        for _ in 0..30 {
            cx.cx.update(crate::plugins::poll);
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let calls = effect_calls(cx);
        let status = cx.read(|cx| cx.global::<crate::operations::Operations>().message.clone());
        let written = cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").take_written());
        assert_eq!(
            calls.iter().filter(|call| matches!(call, Call::WriteText)).count(),
            1,
            "one command activation writes once: {calls:?}; written={written:?}; status={status:?}"
        );
        assert_eq!(
            cx.read(|cx| crate::effects::recording(cx).and_then(|recorder| recorder.text())).as_deref(),
            Some("notes.txt")
        );
        if view.read_with(cx, |view, _| view.palette.is_some()) {
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
        }
    };

    let commands = cx.read(crate::plugins::command_items);
    assert!(!commands.is_empty(), "the fixture publishes a command: {commands:?}");
    cx.update(|window, _| window.activate_window());
    click_selector(&mut cx, "row-notes.txt");
    settle(&view, &mut cx);
    let saved_context = cx.read(crate::plugins::current_command_context).expect("command context");
    // Drain the fixture's startup hook/refresh before the command ticket exists.
    for _ in 0..30 {
        cx.cx.update(crate::plugins::poll);
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    run(&mut cx, &saved_context);

    use_vim(&view, &mut cx);
    click_selector(&mut cx, "row-notes.txt");
    settle(&view, &mut cx);
    // Switching the layer reloads the settings; let the fixture's hook settle again.
    for _ in 0..30 {
        cx.cx.update(crate::plugins::poll);
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    run(&mut cx, &saved_context);
}

#[gpui::test]
fn right_click_on_a_selected_search_result_makes_it_the_active_row(cx: &mut TestAppContext) {
    let root = fixture("search-menu-active");
    std::fs::write(root.join("a-notes.txt"), "alpha\n").expect("create fixture");
    std::fs::write(root.join("b-notes.txt"), "beta\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search open");
    let paths = search.read_with(&cx, |s, _| s.result_paths());
    assert!(paths.len() >= 2, "{paths:?}");

    // Click the second row, then Cmd-click the first: both selected, and the cursor
    // follows the selection model onto the row just added, as in the list.
    click_selector(&mut cx, "search-row-1");
    wait_for_preview(&view, &mut cx, &paths[1]);
    let at = row_center(&mut cx, "search-row-0");
    cx.simulate_click(at, gpui::Modifiers { platform: true, ..Default::default() });
    cx.run_until_parked();
    assert_eq!(search.read_with(&cx, |s, _| s.cursor()), 0, "Cmd-click moves the cursor to the added row");

    // Right-click the selected second row: it becomes the active row everywhere.
    let at = row_center(&mut cx, "search-row-1");
    right_click(&mut cx, at);
    cx.run_until_parked();
    assert_eq!(search.read_with(&cx, |s, _| s.cursor()), 1, "the menu's row is the cursor");
    wait_for_preview(&view, &mut cx, &paths[1]);
    assert_eq!(
        search.read_with(&cx, |s, _| s.selected_entry()).map(|(path, _)| path),
        Some(paths[1].clone()),
        "the bar names the row the menu will act on"
    );
}

#[gpui::test]
fn search_results_copy_path_key_copies_the_cursor_row(cx: &mut TestAppContext) {
    let root = fixture("search-copy-path-key");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search open");
    let path = search.read_with(&cx, |s, _| s.result_paths()[0].clone());
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("cmd-alt-c");
    cx.run_until_parked();
    assert_eq!(
        cx.read(|cx| crate::effects::recording(cx).and_then(|recorder| recorder.text())),
        Some(path.to_string_lossy().into_owned()),
        "⌥⌘C in the results copies the cursor row's path"
    );
}

#[gpui::test]
fn cmd_backspace_clears_the_search_field(cx: &mut TestAppContext) {
    let root = fixture("search-cmd-backspace");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let query = |cx: &VisualTestContext| {
        view.read_with(cx, |w, cx| w.search.as_ref().expect("search open").read(cx).query_text(cx))
    };
    assert_eq!(query(&cx), "needle");
    cx.simulate_keystrokes("cmd-backspace");
    assert_eq!(query(&cx), "", "Cmd-Backspace clears the field");
    assert!(root.join("notes.txt").exists(), "Cmd-Backspace never trashes a file from the search field");
}

#[gpui::test]
fn search_down_without_results_stays_in_the_field(cx: &mut TestAppContext) {
    let root = fixture("search-down-empty");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("zzzzz");
    wait_for_search(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |w, cx| w.search.as_ref().expect("search open").read(cx).result_count()), 0);
    cx.simulate_keystrokes("down");
    assert!(search_input_focused(&view, &mut cx), "↓ does nothing without results");
}

#[gpui::test]
fn search_up_from_first_row_returns_to_field(cx: &mut TestAppContext) {
    let root = fixture("search-up-field");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("a");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("down");
    assert!(search_results_focused(&view, &mut cx));
    cx.simulate_keystrokes("up");
    assert!(search_input_focused(&view, &mut cx), "↑ on the first row returns to the field");
    assert_eq!(view.read_with(&cx, |w, cx| w.search.as_ref().expect("search open").read(cx).cursor()), 0);

    cx.simulate_keystrokes("down down");
    assert_eq!(view.read_with(&cx, |w, cx| w.search.as_ref().expect("search open").read(cx).cursor()), 1);
    cx.simulate_keystrokes("up");
    assert!(search_results_focused(&view, &mut cx), "↑ below the first row just moves up");
    assert_eq!(view.read_with(&cx, |w, cx| w.search.as_ref().expect("search open").read(cx).cursor()), 0);
}

#[gpui::test]
fn tab_on_an_empty_search_goes_to_the_sidebar_and_esc_still_closes(cx: &mut TestAppContext) {
    let root = fixture("search-empty-tab");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_keystrokes("tab");
    assert!(sidebar_focused(&view, &mut cx), "no results to visit, so Tab goes to the sidebar");
    cx.simulate_keystrokes("tab");
    assert!(search_input_focused(&view, &mut cx), "Tab from the sidebar comes back to the field");
    cx.simulate_keystrokes("tab");
    cx.simulate_keystrokes("escape");
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "Esc in the sidebar closes search");
    cx.simulate_keystrokes("n");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "the pane has focus");
}

#[gpui::test]
fn tab_cycles_field_results_sidebar_while_searching(cx: &mut TestAppContext) {
    let root = fixture("search-tab-cycle");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    assert!(!search_input_focused(&view, &mut cx) && !sidebar_focused(&view, &mut cx), "results");
    cx.simulate_keystrokes("tab");
    assert!(sidebar_focused(&view, &mut cx), "results, then the sidebar");
    cx.simulate_keystrokes("tab");
    assert!(search_input_focused(&view, &mut cx), "the hidden pane is skipped: back to the field");
    cx.simulate_keystrokes("tab tab");
    assert!(sidebar_focused(&view, &mut cx));
    cx.simulate_keystrokes("cmd-f");
    assert!(search_input_focused(&view, &mut cx), "Cmd-F from the sidebar refocuses the field");
    cx.simulate_keystrokes("escape");
    assert!(view.read_with(&cx, |w, _| w.search.is_none()));
}

#[gpui::test]
fn closing_an_overlay_over_search_returns_to_the_field(cx: &mut TestAppContext) {
    let root = fixture("search-overlays");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("alt-cmd-t");
    assert!(view.read_with(&cx, |w, _| w.picker.is_some()), "the theme picker opens over search");
    cx.simulate_keystrokes("escape");
    assert!(view.read_with(&cx, |w, _| w.picker.is_none() && w.search.is_some()));
    assert!(search_input_focused(&view, &mut cx), "focus goes back to the field, not the hidden pane");
    cx.simulate_keystrokes("escape");
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "Esc in the field still closes search");
}

#[gpui::test]
fn results_emptied_under_focus_fall_back_to_the_field(cx: &mut TestAppContext) {
    let root = fixture("search-results-vanish");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    // Rerunning clears the list, so the focused results element leaves the tree.
    click_selector(&mut cx, "search-match-contents");
    settle(&view, &mut cx);
    wait_for_search(&view, &mut cx);
    assert!(search_input_focused(&view, &mut cx), "focus never dies with the list");
    cx.simulate_keystrokes("escape");
    assert!(view.read_with(&cx, |w, _| w.search.is_none()));
}

fn focus_search_input(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) {
    let focus = view.read_with(cx, |w, cx| w.search.as_ref().expect("search open").read(cx).input_focus_handle(cx));
    assert!(cx.update(|window, _| focus.is_focused(window)), "focus is in the search field");
}

#[gpui::test]
fn find_everything_from_the_list_opens_search_with_rules_off(cx: &mut TestAppContext) {
    let root = fixture("find-everything");
    std::fs::create_dir_all(root.join("node_modules/pkg")).expect("create fixture");
    std::fs::write(root.join("node_modules/pkg/needle.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);

    cx.simulate_keystrokes("cmd-shift-a");
    cx.run_until_parked();
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert!(search.read_with(&cx, |search, _| search.everything()), "every rule is off");
    assert_eq!(search.read_with(&cx, |search, _| search.scope()), crate::search::Scope::Folder);
    focus_search_input(&view, &mut cx);

    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(paths.contains(&root.join("node_modules/pkg/needle.txt")), "{paths:?}");
    assert_eq!(search.read_with(&cx, |search, _| search.skipped_count()), 0);
}

#[gpui::test]
fn find_everything_does_nothing_over_the_palette(cx: &mut TestAppContext) {
    let root = fixture("find-everything-palette");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    cx.simulate_keystrokes("cmd-shift-a");
    cx.run_until_parked();
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "search stays closed");
    assert!(view.read_with(&cx, |w, _| w.palette.is_some()), "the palette stays open");
}

#[gpui::test]
fn find_everything_from_the_sidebar_with_search_open(cx: &mut TestAppContext) {
    let root = fixture("find-everything-sidebar");
    std::fs::write(root.join("notes.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert!(!search.read_with(&cx, |search, _| search.everything()));

    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let focus = sidebar.read_with(&cx, |sidebar, cx| sidebar.focus_handle(cx));
    cx.update(|window, cx| window.focus(&focus, cx));
    cx.simulate_keystrokes("cmd-shift-a");
    wait_for_search(&view, &mut cx);
    assert!(search.read_with(&cx, |search, _| search.everything()), "the open search flips its rules");
    focus_search_input(&view, &mut cx);
}

#[gpui::test]
fn open_search_with_a_query_runs_it(cx: &mut TestAppContext) {
    let root = fixture("open-search-query");
    std::fs::write(root.join("notes.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    let window = cx.update(|_, cx| cx.windows()[0]);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.open_search(
                SearchStart { folder: root.to_path_buf(), query: "needle".to_owned(), everything: false },
                window,
                cx,
            );
        });
    })
    .expect("open search with a query");
    wait_for_search(&view, &mut cx);

    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert_eq!(search.read_with(&cx, |search, cx| search.query_text(cx)), "needle");
    assert!(!search.read_with(&cx, |search, _| search.everything()));
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(paths.contains(&root.join("notes.txt")), "{paths:?}");
}

fn menu_action(menu: &str, title: &str, cx: &VisualTestContext) -> Box<dyn gpui::Action> {
    cx.read(|cx| {
        let menus = cx.get_menus().expect("menus are installed");
        menus
            .iter()
            .find(|candidate| candidate.name.as_ref() == menu)
            .and_then(|menu| {
                menu.items.iter().find_map(|item| match item {
                    gpui::OwnedMenuItem::Action { name, action, .. } if name == title => Some(action.boxed_clone()),
                    _ => None,
                })
            })
            .unwrap_or_else(|| panic!("{menu} > {title} exists"))
    })
}

fn dispatch_menu(menu: &str, title: &str, cx: &mut VisualTestContext) {
    let action = menu_action(menu, title, cx);
    let window = cx.update(|_, cx| cx.windows()[0]);
    cx.update_window(window, |_, window, cx| window.dispatch_action(action, cx)).expect("dispatch menu item");
    cx.run_until_parked();
}

#[gpui::test]
fn menu_keys_are_the_finder_keys(cx: &mut TestAppContext) {
    let root = fixture("menu-keys");
    let (_view, cx) = open(cx, &root);
    let checks = [
        (crate::palette::CommandId::ShowSearch, "cmd-f"),
        (crate::palette::CommandId::SearchEverything, "cmd-shift-a"),
        (crate::palette::CommandId::OpenParent, "cmd-up"),
        (crate::palette::CommandId::Undo, "cmd-z"),
        (crate::palette::CommandId::Copy, "cmd-c"),
        (crate::palette::CommandId::ShowCommandPalette, "cmd-k"),
        (crate::palette::CommandId::GoToFolder, "cmd-shift-g"),
        (crate::palette::CommandId::ToggleActivity, "alt-cmd-l"),
    ];
    for (id, expected) in checks {
        let actual = cx.read(|cx| {
            let command = crate::palette::COMMANDS.iter().find(|command| command.id == id).expect("command");
            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            keymap.bindings_for_action(command.action).next().map(|binding| {
                binding
                    .keystrokes()
                    .iter()
                    .map(|keystroke| keystroke.unparse(gpui::OperatingSystem::Mac))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
        });
        assert_eq!(actual.as_deref(), Some(expected), "{id:?} shows its Finder key");
    }
}

#[gpui::test]
fn menu_items_are_enabled_by_focus(cx: &mut TestAppContext) {
    let root = fixture("menu-focus");
    std::fs::write(root.join("notes.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);

    assert!(action_available(&crate::actions::StartFilter, &mut cx), "list: Filter");
    assert!(action_available(&crate::actions::Rename, &mut cx), "list: Rename");
    assert!(action_available(&crate::actions::MoveToTrash, &mut cx), "list: Move to Trash");
    assert!(action_available(&crate::actions::GoBack, &mut cx), "any: Back");

    cx.simulate_keystrokes("tab");
    assert!(!action_available(&crate::actions::StartFilter, &mut cx), "sidebar: no Filter");
    assert!(!action_available(&crate::actions::Rename, &mut cx), "sidebar: no Rename");
    assert!(!action_available(&crate::actions::CopyFiles, &mut cx), "sidebar: no Copy");
    assert!(!action_available(&crate::actions::PasteFiles, &mut cx), "sidebar: no Paste");
    assert!(!action_available(&crate::actions::NewFolder, &mut cx), "sidebar: no New Folder");
    assert!(!action_available(&crate::actions::QuickLook, &mut cx), "sidebar: no Quick Look");
    assert!(action_available(&crate::actions::GoBack, &mut cx), "sidebar: Back stays");
    assert!(action_available(&crate::actions::ShowSearch, &mut cx), "sidebar: Find stays");
    assert!(action_available(&crate::actions::SearchEverything, &mut cx), "sidebar: Find Everything stays");
    assert!(action_available(&crate::actions::Undo, &mut cx), "sidebar: Undo stays");

    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    assert!(action_available(&crate::actions::ShowSearch, &mut cx), "results: Find stays available");
    assert!(action_available(&crate::actions::SearchEverything, &mut cx), "results: Find Everything stays");
    assert!(action_available(&crate::actions::CopyFiles, &mut cx), "results: Copy");
    assert!(action_available(&crate::actions::SelectAll, &mut cx), "results: Select All");
    assert!(action_available(&crate::actions::MoveToTrash, &mut cx), "results: Move to Trash");
    assert!(action_available(&crate::actions::QuickLook, &mut cx), "results: Quick Look");
    assert!(!action_available(&crate::actions::PasteFiles, &mut cx), "results: no Paste");
    assert!(!action_available(&crate::actions::StartFilter, &mut cx), "results: no Filter");
}

#[gpui::test]
fn menu_items_dispatch(cx: &mut TestAppContext) {
    let root = fixture("menu-dispatch");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| crate::menus::init_for_tests(cx));

    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
    dispatch_menu("Go", "Enclosing Folder", &mut cx);
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root);
    dispatch_menu("Go", "Back", &mut cx);
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));

    dispatch_menu("Edit", "Filter This Folder", &mut cx);
    assert!(pane(&view, &cx).read_with(&cx, |p, _| p.is_filtering()), "Filter opens");
    cx.simulate_keystrokes("escape");

    dispatch_menu("Edit", "Find…", &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_some()), "Find opens search");
    cx.simulate_keystrokes("escape");
    dispatch_menu("Go", "Go to…", &mut cx);
    assert!(view.read_with(&cx, |w, _| w.palette.is_some()), "Go to opens the palette");
    cx.simulate_keystrokes("escape");

    let activity = view.read_with(&cx, |w, cx| w.activity_open(cx));
    dispatch_menu("View", "Show Activity", &mut cx);
    assert_ne!(view.read_with(&cx, |w, cx| w.activity_open(cx)), activity, "Show Activity flips");

    dispatch_menu("File", "New Tab", &mut cx);
    assert_eq!(view.read_with(&cx, |w, _| w.tabs.len()), 2, "New Tab opens a tab");
}

#[gpui::test]
fn window_menu_tab_items_switch_tabs(cx: &mut TestAppContext) {
    let root = fixture("menu-tabs");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| crate::menus::init_for_tests(cx));
    cx.simulate_keystrokes("cmd-t");
    settle(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |w, _| w.tabs.len()), 2);

    dispatch_menu("Window", "Show Previous Tab", &mut cx);
    assert_eq!(view.read_with(&cx, |w, _| w.tabs.active_index()), 0);
    dispatch_menu("Window", "Show Next Tab", &mut cx);
    assert_eq!(view.read_with(&cx, |w, _| w.tabs.active_index()), 1);
}

#[gpui::test]
fn help_acknowledgements_opens_the_notices_in_the_text_editor(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("menu-acknowledgements");
    let (_view, mut cx) = open(cx, &root);
    let window = cx.update(|_, cx| cx.windows()[0]);
    cx.update_window(window, |_, window, cx| window.dispatch_action(Box::new(crate::actions::Acknowledgements), cx))
        .expect("dispatch Help item");
    cx.run_until_parked();
    let calls = effect_calls(&mut cx);
    assert!(
        calls.iter().any(|call| matches!(call, Call::OpenText(path) if path.ends_with("THIRD-PARTY-NOTICES.md"))),
        "{calls:?}"
    );
}

#[gpui::test]
fn help_opens_palette_in_command_mode(cx: &mut TestAppContext) {
    let root = fixture("menu-help");
    let (view, mut cx) = open(cx, &root);
    let window = cx.update(|_, cx| cx.windows()[0]);
    cx.update_window(window, |_, window, cx| window.dispatch_action(Box::new(crate::actions::KeyboardShortcuts), cx))
        .expect("dispatch Help item");
    cx.run_until_parked();
    let (mode, text, rows) = view.read_with(&cx, |w, cx| {
        let palette = w.palette.as_ref().expect("palette opens");
        (palette.mode, palette.input.read(cx).text().to_owned(), w.palette_rows())
    });
    assert_eq!(mode, PaletteMode::Commands, "the palette starts in command mode");
    assert_eq!(text, "", "the > lives in the token, not the field");
    assert!(rows.iter().any(|row| row == "New Window"), "command rows: {rows:?}");
}

#[gpui::test]
fn search_results_copy_and_trash_the_selection(cx: &mut TestAppContext) {
    let root = fixture("search-actions");
    std::fs::write(root.join("notes.txt"), "needle\n").expect("create fixture");
    std::fs::write(root.join("alpha/needle.txt"), "needle\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("tab cmd-a cmd-c");

    let copied = cx.read(|cx| cx.global::<Operations>().clipboard.as_ref().map(|clip| clip.paths.clone()));
    let copied = copied.expect("copy filled the clipboard");
    assert!(copied.contains(&root.join("notes.txt")), "{copied:?}");
    assert!(copied.contains(&root.join("alpha/needle.txt")), "{copied:?}");

    cx.simulate_keystrokes("cmd-backspace");
    settle(&view, &mut cx);
    assert!(!root.join("notes.txt").exists(), "trash acted on the results");
    assert!(!root.join("alpha/needle.txt").exists());
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "an operation closes the search");
}

#[gpui::test]
fn search_results_with_a_folder_and_its_contents_trash_without_an_error(cx: &mut TestAppContext) {
    let root = fixture("search-trash-nested");
    std::fs::write(root.join("alpha/alpha-notes.txt"), "x").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("alpha");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("tab cmd-a");
    cx.simulate_keystrokes("cmd-backspace");
    settle(&view, &mut cx);
    assert!(!root.join("alpha").exists(), "the folder went to the trash");
    let state = bar_state(&view, &mut cx);
    assert!(state.error.is_none(), "no error: {:?}", state.error.map(|error| error.text));
}

#[gpui::test]
fn search_result_return_navigates_and_closes(cx: &mut TestAppContext) {
    let root = fixture("search-open");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("alpha");
    wait_for_search(&view, &mut cx);

    cx.simulate_keystrokes("tab");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
    assert!(view.read_with(&cx, |w, _| w.search.is_none()));
}

#[gpui::test]
fn search_result_cmd_r_reveals_the_file(cx: &mut TestAppContext) {
    let root = fixture("search-reveal");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);

    cx.simulate_keystrokes("tab");
    cx.simulate_keystrokes("cmd-r");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.search.is_none()));
    assert_eq!(dir(&view, &cx), root);
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, cx| pane.effects(cx)), [("notes.txt".into(), Fx::Reveal)]);
}

#[gpui::test]
fn command_palette_runs_a_command(cx: &mut TestAppContext) {
    let root = fixture("palette-command");
    std::fs::write(root.join(".secret"), "").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    let count = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, cx| p.item_count(cx));
    assert_eq!(count(&cx), 4, "hidden files show by default");

    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.palette.is_some()));
    cx.simulate_input(">toggle hidden");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);

    assert!(view.read_with(&cx, |w, _| w.palette.is_none()), "Return closes the palette");
    assert_eq!(count(&cx), 3, "the command ran");
}

#[gpui::test]
fn command_palette_goes_to_a_recent_folder(cx: &mut TestAppContext) {
    let root = fixture("palette-go");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
    cx.simulate_keystrokes("cmd-up");
    settle(&view, &mut cx);
    assert!(
        cx.read(|cx| cx.global::<Ui>().palette_recents.contains(&root.join("alpha"))),
        "the visit is in the palette's recent list"
    );

    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input("alpha");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
    assert!(view.read_with(&cx, |w, _| w.palette.is_none()));
}

#[gpui::test]
fn command_palette_cmd_return_opens_a_new_tab(cx: &mut TestAppContext) {
    let root = fixture("palette-tab");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input("beta");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-enter");
    settle(&view, &mut cx);

    assert_eq!(view.read_with(&cx, |w, _| w.tabs.len()), 2);
    assert_eq!(dir(&view, &cx), root.join("beta"));
    assert!(view.read_with(&cx, |w, _| w.palette.is_none()));
}

#[gpui::test]
fn command_palette_keys_follow_the_layer(cx: &mut TestAppContext) {
    let root = fixture("palette-keys");
    let (view, mut cx) = open(cx, &root);
    let copy_keys = |cx: &VisualTestContext| {
        view.read_with(cx, |w, cx| {
                let palette = w.palette.as_ref().expect("palette is open");
                let i = palette
                    .listing
                    .items
                    .iter()
                    .position(|item| matches!(item, Item::Command { command, .. } if command.id == crate::palette::CommandId::Copy))
                    .expect("the Copy row is listed");
                palette.row_keys(i, cx).map(|keys| keys.to_string())
            })
    };
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">copy");
    settle(&view, &mut cx);
    assert_eq!(copy_keys(&cx).as_deref(), Some("⌘C"));
    cx.simulate_keystrokes("escape");

    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">copy");
    settle(&view, &mut cx);
    assert_eq!(copy_keys(&cx).as_deref(), Some("yy"), "the palette follows keymap = vim");
}

#[gpui::test]
fn vim_letters_type_in_every_text_field(cx: &mut TestAppContext) {
    let root = fixture("vim-typing");
    let (view, mut cx) = open(cx, &root);
    use_vim(&view, &mut cx);

    // The palette's input always has focus; j/k must type, not move its cursor.
    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);
    cx.simulate_input("jk");
    let palette =
        view.read_with(&cx, |w, cx| w.palette.as_ref().map(|p| (p.input.read(cx).text().to_owned(), p.cursor)));
    assert_eq!(palette, Some(("jk".to_owned(), 0)), "j and k type in the palette");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);

    // The filter field already excludes the Vim layer via `!Filter`.
    cx.simulate_keystrokes("/");
    cx.simulate_input("jk");
    let filter = pane(&view, &cx).read_with(&cx, |p, cx| p.filter_text(cx));
    assert_eq!(filter.as_deref(), Some("jk"), "j and k type in the filter");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);

    // A rename field sits inside the list's context, so it needs `!TextInput`.
    cx.simulate_keystrokes("g g");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_input("jk");
    let name = pane(&view, &cx).read_with(&cx, |p, cx| p.rename_text(cx));
    assert_eq!(name.as_deref(), Some("jk"), "j and k type in a rename");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);

    // The search field is its own context and never had a Vim binding.
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("jk");
    let query = view.read_with(&cx, |w, cx| w.search.as_ref().map(|s| s.read(cx).query_text(cx)));
    assert_eq!(query.as_deref(), Some("jk"), "j and k type in the search field");
}

#[gpui::test]
fn palette_lists_sections_in_order(cx: &mut TestAppContext) {
    let root = fixture("palette-sections");
    // gamma stays in "In": alpha becomes Recent and beta is a favorite.
    std::fs::create_dir_all(root.join("gamma")).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("beta")]));
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-up");
    settle(&view, &mut cx);

    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert_eq!(rows.first().map(String::as_str), Some("# Recent"), "{rows:?}");
    let favorites = rows.iter().position(|row| row == "# Favorites").expect("a Favorites header");
    let here = rows.iter().position(|row| row.starts_with("# In ")).expect("an In header");
    assert!(favorites < here, "Recent, then Favorites, then In: {rows:?}");
    assert_eq!(rows[here], format!("# In {}", root.file_name().unwrap().to_string_lossy()));
    assert!(rows[1..favorites].iter().any(|row| row.ends_with("/alpha")), "alpha is Recent: {rows:?}");
    assert_eq!(rows.iter().filter(|row| row.ends_with("/beta")).count(), 1, "beta once only: {rows:?}");
    assert!(rows[favorites + 1..here].iter().any(|row| row.ends_with("/beta")), "under Favorites: {rows:?}");
    assert!(rows[here + 1..].iter().any(|row| row.ends_with("/gamma")), "gamma is In: {rows:?}");
}

#[gpui::test]
fn palette_home_row_names_the_account_and_keeps_the_tilde_path(cx: &mut TestAppContext) {
    let root = fixture("palette-home");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);

    let (rows, names) = view.read_with(&cx, |w, _| (w.palette_rows(), w.palette_row_names()));
    let home = rows.iter().position(|row| row == "~").expect("the home row");
    let home_path = cx.read(|cx| cx.global::<Ui>().home.clone());
    let expected = crate::style::display_name(&home_path);
    let expected = if expected.is_empty() { "Home".to_owned() } else { expected };
    assert_eq!(names[home], expected, "the name line is the account's short name");
    assert_ne!(names[home], "~", "the name is not the path");
    assert_eq!(rows[home], "~", "the path line stays ~");
}

#[gpui::test]
fn palette_twins_get_distinct_labels(cx: &mut TestAppContext) {
    let root = fixture("palette-match");
    for side in ["a", "b"] {
        std::fs::create_dir_all(root.join(side).join("twin")).expect("create fixture");
    }
    let (view, mut cx) = open(cx, &root);
    for side in ["a", "b"] {
        let twin = root.join(side).join("twin");
        pane(&view, &cx).update(&mut cx, |pane, cx| pane.navigate(twin, cx));
        settle(&view, &mut cx);
    }
    // Back to root: the folder you are in is left out of the palette.
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.navigate(root.to_path_buf(), cx));
    settle(&view, &mut cx);

    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input("twin");
    settle(&view, &mut cx);
    wait_for_palette_files(&view, &mut cx);
    settle_palette(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert_eq!(rows.len(), 2, "two folders named twin: {rows:?}");
    assert!(rows[0].ends_with("/a/twin") && rows[1].ends_with("/b/twin"), "the paths tell them apart: {rows:?}");
}

#[gpui::test]
fn palette_leaves_out_the_current_folder(cx: &mut TestAppContext) {
    let root = fixture("palette-here");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-up");
    settle(&view, &mut cx);
    assert!(
        cx.read(|cx| cx.global::<Ui>().palette_recents.contains(&root.to_path_buf())),
        "the folder we are in is a recent visit"
    );

    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert_eq!(rows.first().map(String::as_str), Some("# Recent"), "{rows:?}");
    assert!(rows[1].ends_with("/alpha"), "the first row is the folder before this one: {rows:?}");
    let label = crow_core::abbreviate_home(&root, &cx.read(|cx| cx.global::<Ui>().home.clone()));
    assert!(!rows.contains(&label), "the current folder is not a row: {rows:?}");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"), "Cmd-K then Return goes somewhere");
}

#[gpui::test]
fn palette_rows_are_inset_from_the_sheet(cx: &mut TestAppContext) {
    let root = fixture("palette-inset");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);
    let sheet = cx.debug_bounds("sheet-panel").expect("the palette sheet");
    let row = cx.debug_bounds("palette-row-0").expect("the first row");
    assert_eq!(row.left() - sheet.left(), px(PALETTE_LIST_PAD + 1.), "list padding plus the sheet's border");
    assert_eq!(sheet.right() - row.right(), px(PALETTE_LIST_PAD + 1.), "the same on the right");
}

#[gpui::test]
fn palette_header_leaves_room_above_the_first_row(cx: &mut TestAppContext) {
    let root = fixture("palette-header-gap");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);
    let label = cx.debug_bounds("palette-header-label-0").expect("the first header");
    let row = cx.debug_bounds("palette-row-0").expect("the first row");
    assert!(label.bottom() <= row.top(), "the header label sits above the row: {label:?} {row:?}");
    assert!(row.top() - label.bottom() >= px(6.), "room between the label and the row: {label:?} {row:?}");
}

#[gpui::test]
fn palette_count_says_places(cx: &mut TestAppContext) {
    let root = fixture("palette-count");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input("alpha");
    settle(&view, &mut cx);
    let (rows, count) =
        view.read_with(&cx, |w, _| (w.palette_rows(), w.palette.as_ref().map(|p| p.listing.count.to_string())));
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(count.as_deref(), Some("1 place"));
}

#[gpui::test]
fn palette_cursor_skips_headers(cx: &mut TestAppContext) {
    let root = fixture("palette-cursor");
    std::fs::create_dir_all(root.join("gamma")).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("beta")]));
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-up");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);

    // Recent holds alpha (root is where we are, so it is left out): item 1 is
    // the first favorite.
    cx.simulate_keystrokes("down");
    let cursor = view.read_with(&cx, |w, _| {
        let palette = w.palette.as_ref()?;
        match palette.listing.items.get(palette.cursor)? {
            Item::Folder { label, .. } => Some(label.clone()),
            Item::Command { .. } | Item::PluginCommand { .. } => None,
        }
    });
    assert!(cursor.as_deref().is_some_and(|label| label.ends_with("/beta")), "down crossed the header: {cursor:?}");
    cx.simulate_keystrokes("up up up");
    assert_eq!(view.read_with(&cx, |w, _| w.palette.as_ref().map(|p| p.cursor)), Some(0), "up at the top stays");
}

#[gpui::test]
fn palette_gt_becomes_commands_token(cx: &mut TestAppContext) {
    let root = fixture("palette-token");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">");
    settle(&view, &mut cx);
    let (mode, text, count) = view.read_with(&cx, |w, cx| {
        let palette = w.palette.as_ref().expect("palette is open");
        (palette.mode, palette.input.read(cx).text().to_owned(), palette.listing.count.to_string())
    });
    assert_eq!(mode, PaletteMode::Commands, "> switches to commands");
    assert_eq!(text, "", "the > is the token, not text");
    assert!(count.ends_with("commands"), "a command count: {count}");

    cx.simulate_input("hid");
    settle(&view, &mut cx);
    let (first, count) = view.read_with(&cx, |w, _| {
        let palette = w.palette.as_ref().expect("palette is open");
        let first = match &palette.listing.items[0] {
            Item::Command { command, .. } => command.label,
            Item::Folder { .. } | Item::PluginCommand { .. } => "",
        };
        (first, palette.listing.count.to_string())
    });
    assert!(first.contains("Hidden"), "the hidden-files command comes first: {first}");
    let (matches, total) = count.split_once(" of ").expect("m of n");
    assert!(matches.parse::<usize>().is_ok() && total.parse::<usize>().is_ok(), "m of n: {count}");
}

#[gpui::test]
fn palette_backspace_on_empty_query_removes_token(cx: &mut TestAppContext) {
    let root = fixture("palette-token-back");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("backspace");
    settle(&view, &mut cx);
    let (mode, text, rows) = view.read_with(&cx, |w, cx| {
        let palette = w.palette.as_ref().expect("palette is open");
        (palette.mode, palette.input.read(cx).text().to_owned(), w.palette_rows())
    });
    assert_eq!(mode, PaletteMode::Folders);
    assert_eq!(text, "");
    assert!(rows.first().is_some_and(|row| row.starts_with("# ")), "folders are back: {rows:?}");
}

#[gpui::test]
fn palette_backspace_with_text_keeps_token(cx: &mut TestAppContext) {
    let root = fixture("palette-token-text");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">ab");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("left left backspace");
    settle(&view, &mut cx);
    let (mode, text) = view.read_with(&cx, |w, cx| {
        let palette = w.palette.as_ref().expect("palette is open");
        (palette.mode, palette.input.read(cx).text().to_owned())
    });
    assert_eq!(mode, PaletteMode::Commands, "text keeps the token");
    assert_eq!(text, "ab");
}

#[gpui::test]
fn palette_toggle_chip_shows_state(cx: &mut TestAppContext) {
    let root = fixture("palette-toggle");
    let (view, mut cx) = open(cx, &root);
    let state = |cx: &VisualTestContext| {
        view.read_with(cx, |w, cx| {
            let palette = w.palette.as_ref()?;
            palette.listing.items.iter().find_map(|item| match item {
                Item::Command { command, .. } => w.toggle_state(command.id, cx),
                Item::Folder { .. } | Item::PluginCommand { .. } => None,
            })
        })
    };
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">hidden");
    settle(&view, &mut cx);
    assert_eq!(state(&cx), Some(true), "hidden files are on by default");

    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">hidden");
    settle(&view, &mut cx);
    assert_eq!(state(&cx), Some(false), "the command turned them off");
}

#[gpui::test]
fn palette_tab_completes_highlighted_folder(cx: &mut TestAppContext) {
    let root = fixture("palette-tab-complete");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-up");
    settle(&view, &mut cx);

    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input("alpha");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    settle_palette(&view, &mut cx);
    let text = view.read_with(&cx, |w, cx| w.palette.as_ref().unwrap().input.read(cx).text().to_owned());
    assert_eq!(text, format!("{}/alpha/", root.display()), "the highlighted folder and a slash");
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert!(rows.iter().any(|row| row.ends_with("/alpha/inner")), "its subfolders: {rows:?}");

    cx.simulate_input("inn");
    settle_palette(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha/inner"));
}

#[gpui::test]
fn palette_tab_does_nothing_in_command_mode(cx: &mut TestAppContext) {
    let root = fixture("palette-tab-commands");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    let (mode, text, open) = view.read_with(&cx, |w, cx| {
        (
            w.palette.as_ref().map(|p| p.mode),
            w.palette.as_ref().map(|p| p.input.read(cx).text().to_owned()),
            w.palette.is_some(),
        )
    });
    assert_eq!(mode, Some(PaletteMode::Commands));
    assert_eq!(text.as_deref(), Some(""), "Tab did not type anything");
    assert!(open, "the palette stays open");
}

#[gpui::test]
fn palette_path_mode_lists_children_off_main_thread(cx: &mut TestAppContext) {
    let root = fixture("palette-path");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(&format!("{}/", root.display()));
    settle_palette(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert_eq!(rows.len(), 4, "this folder, alpha, beta — no notes.txt: {rows:?}");
    assert!(rows[0].starts_with("# In "), "{rows:?}");
    assert_eq!(rows[1], root.display().to_string(), "the parent itself comes first");
    assert!(rows[2].ends_with("/alpha") && rows[3].ends_with("/beta"), "{rows:?}");
}

#[gpui::test]
fn palette_reveals_a_pasted_file_path_however_it_is_quoted(cx: &mut TestAppContext) {
    let root = fixture("palette-pasted-file");
    std::fs::write(root.join("alpha/inner/My File.txt"), "x").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    let file = root.join("alpha/inner/My File.txt").display().to_string();
    let pasted = [
        file.clone(),
        format!("'{file}'"),
        format!("\"{file}\""),
        format!("  {file} "),
        file.replace(' ', "\\ "),
        format!("file://{}", file.replace(' ', "%20")),
    ];
    for text in pasted {
        pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(root.join("beta"), cx));
        settle(&view, &mut cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_input(&text);
        settle_palette(&view, &mut cx);
        let rows = view.read_with(&cx, |w, _| w.palette_rows());
        assert!(rows.get(1).is_some_and(|row| row.ends_with("/My File.txt")), "{text:?} lists the file: {rows:?}");
        cx.simulate_keystrokes("enter");
        settle(&view, &mut cx);
        assert!(view.read_with(&cx, |w, _| w.palette.is_none()), "{text:?} closes the palette");
        assert_eq!(dir(&view, &cx), root.join("alpha/inner"), "{text:?} goes to the file's folder");
        assert_eq!(selected_names(&view, &cx), ["My File.txt"], "{text:?} selects the file");
    }
}

#[gpui::test]
fn palette_dot_paths_are_relative_to_the_focused_folder(cx: &mut TestAppContext) {
    let root = fixture("palette-dot-paths");
    std::fs::create_dir_all(root.join(".hidden")).expect("create fixture");
    std::fs::write(root.join(".hidden/inside.txt"), "x").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(root.join("alpha"), cx));
    settle(&view, &mut cx);

    // `./inner/` lists the focused folder's child; Return goes there.
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input("./inner/");
    settle_palette(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.palette.as_ref().is_some_and(|p| p.path.is_some())), "a path query");
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert_eq!(
        rows.get(1).map(String::as_str),
        Some(root.join("alpha/inner").display().to_string().as_str()),
        "{rows:?}"
    );
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha/inner"), "Return opens the folder the list showed");

    // `../` and a partial: the sibling matching `be`.
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input("../../be");
    settle_palette(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert!(rows.iter().any(|row| row.ends_with("/beta")), "{rows:?}");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"));

    // A dot name without a slash stays an ordinary query; with a slash it lists the folder.
    pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(root.to_path_buf(), cx));
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(".hid");
    settle_palette(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.palette.as_ref().is_some_and(|p| p.path.is_none())), ".hid is not a path");
    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(".hidden/");
    settle_palette(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert_eq!(rows.get(1).map(String::as_str), Some(root.join(".hidden").display().to_string().as_str()), "{rows:?}");
    cx.simulate_input("ins");
    settle_palette(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert!(rows.iter().any(|row| row.ends_with("/.hidden/inside.txt")), "a partial finds its files: {rows:?}");
}

#[gpui::test]
fn palette_tab_on_a_file_row_completes_its_name_without_a_slash(cx: &mut TestAppContext) {
    let root = fixture("palette-file-tab");
    let (view, mut cx) = open(cx, &root);
    pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(root.join("beta"), cx));
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(&format!("{}/no", root.display()));
    settle_palette(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert_eq!(rows.len(), 2, "the header and notes.txt: {rows:?}");
    cx.simulate_keystrokes("tab");
    settle_palette(&view, &mut cx);
    let text = view.read_with(&cx, |w, cx| w.palette.as_ref().map(|p| p.input.read(cx).text().to_owned()));
    assert_eq!(text, Some(format!("{}/notes.txt", root.display())), "no slash after a file");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root);
    assert_eq!(selected_names(&view, &cx), ["notes.txt"]);
}

#[gpui::test]
fn palette_path_mode_matches_dot_names_without_the_dot(cx: &mut TestAppContext) {
    let root = fixture("palette-path-hidden");
    std::fs::create_dir_all(root.join(".hidden")).expect("create fixture");
    std::fs::create_dir_all(root.join("hidden-visible")).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-shift-.");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(&format!("{}/", root.display()));
    settle_palette(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert!(!rows.iter().any(|row| row.ends_with("/.hidden")), "an empty listing leaves it out: {rows:?}");

    cx.simulate_input("hid");
    settle_palette(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    let visible = rows.iter().position(|row| row.ends_with("/hidden-visible")).expect("a visible match");
    let dot = rows.iter().position(|row| row.ends_with("/.hidden")).expect("the dot name matches");
    assert!(visible < dot, "hidden ranks after visible matches: {rows:?}");
    assert_eq!(view.read_with(&cx, |w, _| w.palette_row_hidden(dot)), Some(true), "the row is marked hidden");

    // Close and reopen so the field starts from the dot partial itself.
    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(&format!("{}/.h", root.display()));
    settle_palette(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert_eq!(
        rows.get(1).map(String::as_str),
        Some(format!("{}/.hidden", root.display()).as_str()),
        "a dot partial puts it first: {rows:?}"
    );

    // With the setting off, a dotless query leaves the dot name out; the
    // explicit dot query above still lists it.
    cx.update(|_, cx| crate::ui::set_setting(crate::ui::SettingChange::SearchIncludesHidden(false), cx));
    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(&format!("{}/hid", root.display()));
    settle_palette(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert!(!rows.iter().any(|row| row.ends_with("/.hidden")), "search does not include hidden: {rows:?}");
    assert!(rows.iter().any(|row| row.ends_with("/hidden-visible")), "visible matches stay: {rows:?}");
}

#[gpui::test]
fn palette_path_mode_fuzzy_matches_files(cx: &mut TestAppContext) {
    let root = corpus_fixture("palette-path-fuzzy");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(&format!("{}/ack", root.display()));
    settle_palette(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert!(rows.iter().any(|row| row.ends_with("/back.txt")), "mid-name match: {rows:?}");
    assert!(rows.iter().any(|row| row.ends_with("/backup.txt")), "mid-name match: {rows:?}");
}

#[gpui::test]
fn palette_typed_query_finds_files_here(cx: &mut TestAppContext) {
    let root = corpus_fixture("palette-files-here");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-shift-.");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input("backup");
    wait_for_palette_files(&view, &mut cx);
    settle_palette(&view, &mut cx);

    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    let header = rows.iter().position(|row| row.starts_with("# Files in ")).expect("a Files in header");
    let folders_first = view
        .read_with(&cx, |w, _| {
            let palette = w.palette.as_ref()?;
            let header = palette
                .listing
                .rows
                .iter()
                .position(|row| matches!(row, Row::Header(text) if text.starts_with("Files in ")))?;
            let file_rows = palette.listing.rows[..header]
                .iter()
                .filter_map(|row| match row {
                    Row::Item(index) => {
                        Some(matches!(palette.listing.items.get(*index)?, Item::Folder { source: Source::File, .. }))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            Some(file_rows)
        })
        .expect("the palette listing");
    assert!(folders_first.iter().all(|is_file| !is_file), "every row above the header is a folder: {rows:?}");

    let visible_folder = rows.iter().position(|row| row.ends_with("/Backups")).expect("a visible folder match");
    let hidden_folder =
        rows.iter().position(|row| row.ends_with("/.backup")).expect("the hidden folder from the current listing");
    assert!(visible_folder < hidden_folder, "the hidden folder comes after visible matches: {rows:?}");
    assert_eq!(view.read_with(&cx, |w, _| w.palette_row_hidden(hidden_folder)), Some(true));

    let file = rows.iter().position(|row| row.ends_with("/backup.txt")).expect("backup.txt is listed");
    let hidden = rows.iter().position(|row| row.ends_with("/.backup.txt")).expect(".backup.txt is listed");
    assert!(header < file, "the file is below the header: {rows:?}");
    assert!(file < hidden, "the visible file comes before the hidden one: {rows:?}");
    assert_eq!(view.read_with(&cx, |w, _| w.palette_row_hidden(hidden)), Some(true));

    let item = view
        .read_with(&cx, |w, _| {
            let palette = w.palette.as_ref()?;
            palette.listing.items.iter().position(|item| {
            matches!(item, Item::Folder { label, source: Source::File, .. } if label.ends_with("/backup.txt"))
        })
        })
        .expect("the file row's index");
    if item > 0 {
        cx.simulate_keystrokes(&vec!["down"; item].join(" "));
    }
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.palette.is_none()), "Return closes the palette");
    assert_eq!(selected_names(&view, &cx), ["backup.txt"], "Return reveals the file in its folder");
}

#[gpui::test]
fn palette_lists_recently_used_commands(cx: &mut TestAppContext) {
    let root = fixture("palette-recent-commands");
    let (view, mut cx) = open(cx, &root);
    for query in ["columns", "gallery"] {
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_input(&format!(">{query}"));
        settle(&view, &mut cx);
        cx.simulate_keystrokes("enter");
        settle(&view, &mut cx);
        cx.simulate_keystrokes("escape");
        settle(&view, &mut cx);
    }

    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">");
    settle(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    let recent = rows.iter().position(|row| row == "# Recently used").expect("a Recently used header");
    let all = rows.iter().position(|row| row == "# All commands").expect("an All commands header");
    assert!(recent < all, "{rows:?}");
    assert_eq!(&rows[recent + 1..all], ["View as Gallery", "View as Columns"], "newest first: {rows:?}");
    let repeated = rows[all + 1..].iter().filter(|row| *row == "View as Gallery" || *row == "View as Columns");
    assert_eq!(repeated.count(), 0, "recent commands are not listed again: {rows:?}");
}

#[gpui::test]
fn palette_recent_commands_survive_relaunch(cx: &mut TestAppContext) {
    let root = fixture("palette-commands-relaunch");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">columns");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);

    let key = crate::palette::CommandId::ViewAsColumns.key();
    let state = cx.update(|_, cx| cx.global::<Ui>().state_dir.clone());
    let file = state.join("palette-commands.json");
    let mut saved = String::new();
    for _ in 0..200 {
        cx.run_until_parked();
        if let Ok(text) = std::fs::read_to_string(&file) {
            saved = text;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(saved.contains(key), "saved with its stable key: {saved:?}");

    // Forget it in memory, then reload the state file as a relaunch would.
    cx.update(|_, cx| cx.global_mut::<Ui>().recent_commands = Default::default());
    cx.update(|_, cx| crate::ui::reload_state_for_tests(cx));
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">");
    settle(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert_eq!(rows.first().map(String::as_str), Some("# Recently used"), "{rows:?}");
    assert_eq!(rows.get(1).map(String::as_str), Some("View as Columns"), "{rows:?}");
}

#[gpui::test]
fn palette_recent_commands_setting_false_hides_and_stops_recording(cx: &mut TestAppContext) {
    let root = fixture("palette-commands-setting");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">columns");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    let state = cx.update(|_, cx| cx.global::<Ui>().state_dir.clone());
    let file = state.join("palette-commands.json");
    let mut before = String::new();
    for _ in 0..200 {
        cx.run_until_parked();
        if let Ok(text) = std::fs::read_to_string(&file) {
            before = text;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!before.is_empty(), "one command is remembered");

    write_config(&view, &mut cx, "settings.toml", "palette_recent_commands = false\n");
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">gallery");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    for _ in 0..20 {
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">");
    settle(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert!(!rows.iter().any(|row| row == "# Recently used"), "the section is hidden: {rows:?}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), before, "nothing new was recorded");

    cx.simulate_keystrokes("escape");
    write_config(&view, &mut cx, "settings.toml", "");
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">");
    settle(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert_eq!(rows.first().map(String::as_str), Some("# Recently used"), "{rows:?}");
    assert_eq!(rows.get(1).map(String::as_str), Some("View as Columns"), "only the earlier run: {rows:?}");
}

/// Press Down until the picker's cursor is on theme `id`.
fn picker_move_to(view: &Entity<CrowWindow>, cx: &mut VisualTestContext, id: &str) {
    let (cursor, target) = view.read_with(cx, |w, _| {
        let choice = &w.picker.as_ref().expect("the picker is open").choice;
        (choice.cursor, (0..choice.entries.len()).find(|i| choice.id(*i) == id).expect("the theme is listed"))
    });
    assert!(target >= cursor, "{id} is above the cursor");
    for _ in cursor..target {
        cx.simulate_keystrokes("down");
    }
}

#[gpui::test]
fn two_quick_theme_previews_end_on_the_second(cx: &mut TestAppContext) {
    let root = fixture("themes-quick");
    let (_view, mut cx) = open(cx, &root);
    let _themes = theme_index(&mut cx);
    // Both reloads start before either reply is applied: the first reply is stale.
    cx.update(|_, cx| {
        crate::theme_choice::preview("paper", cx);
        crate::theme_choice::preview("firebox", cx);
    });
    cx.run_until_parked();
    assert_eq!(cx.read(|cx| cx.global::<Ui>().theme.name.clone()), "FireBox", "the older reply is dropped");
}

#[gpui::test]
fn a_second_config_edit_wins_and_the_reload_waits_for_the_background(cx: &mut TestAppContext) {
    use crow_core::motion::MotionMode;
    let root = fixture("config-two-edits");
    let (_view, mut cx) = open(cx, &root);
    let dir = cx.read(|cx| cx.global::<Ui>().config_dir.clone());
    std::fs::write(dir.join("settings.toml"), "motion = \"low\"\n").unwrap();
    cx.update(|_, cx| crate::ui::reload_config(cx));
    assert_ne!(
        cx.read(|cx| cx.global::<Ui>().settings.motion),
        MotionMode::Low,
        "nothing is read or applied before the background task finishes"
    );
    std::fs::write(dir.join("settings.toml"), "motion = \"full\"\n").unwrap();
    cx.update(|_, cx| crate::ui::reload_config(cx));
    cx.run_until_parked();
    assert_eq!(cx.read(|cx| cx.global::<Ui>().settings.motion), MotionMode::Full, "the second edit is the one applied");
}

#[gpui::test]
fn a_theme_edited_in_settings_toml_applies_through_the_watcher_poll(cx: &mut TestAppContext) {
    let root = fixture("config-theme-edit");
    let (_view, mut cx) = open(cx, &root);
    let _themes = theme_index(&mut cx);
    let dir = cx.read(|cx| cx.global::<Ui>().config_dir.clone());
    std::fs::write(dir.join("settings.toml"), "theme = \"paper\"\n").unwrap();
    cx.update(|_, cx| crate::ui::reload_config(cx));
    cx.run_until_parked();
    assert_eq!(cx.read(|cx| cx.global::<Ui>().theme.name.clone()), "Paper", "the edited theme is applied");
}

#[gpui::test]
fn a_reload_that_read_the_file_before_a_save_cannot_undo_the_save(cx: &mut TestAppContext) {
    let root = fixture("config-save-race");
    let (_view, mut cx) = open(cx, &root);
    let before = cx.read(|cx| cx.global::<Ui>().settings.show_hidden_files);
    cx.update(|_, cx| crate::ui::reload_config(cx));
    cx.update(|_, cx| crate::ui::set_setting(crate::ui::SettingChange::ShowHiddenFiles(!before), cx));
    cx.run_until_parked();
    assert_eq!(
        cx.read(|cx| cx.global::<Ui>().settings.show_hidden_files),
        !before,
        "the older reload's reply is dropped"
    );
}

#[gpui::test]
fn theme_picker_previews_reverts_and_saves(cx: &mut TestAppContext) {
    let root = fixture("themes");
    let (view, mut cx) = open(cx, &root);
    let _themes = theme_index(&mut cx);
    let theme = |cx: &VisualTestContext| cx.read(|cx| cx.global::<Ui>().theme.name.clone());
    let start = theme(&cx);

    cx.simulate_keystrokes("cmd-alt-t");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.picker.is_some()));
    picker_move_to(&view, &mut cx, "paper");
    assert_eq!(theme(&cx), "Paper", "moving the cursor shows the theme");
    cx.simulate_keystrokes("escape");
    assert_eq!(theme(&cx), start, "Escape goes back");

    cx.simulate_keystrokes("cmd-alt-t");
    settle(&view, &mut cx);
    picker_move_to(&view, &mut cx, "paper");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(theme(&cx), "Paper");
    let settings = std::fs::read_to_string(config_dir(&cx).join("settings.toml")).unwrap();
    assert!(settings.contains("theme = \"paper\""), "{settings}");
    assert!(view.read_with(&cx, |w, _| w.picker.is_none()));
}

#[gpui::test]
fn apply_everywhere_writes_the_test_theme_state(cx: &mut TestAppContext) {
    let root = fixture("theme-everywhere");
    let (view, mut cx) = open(cx, &root);
    let themes = theme_index(&mut cx);
    cx.simulate_keystrokes("cmd-alt-t");
    settle(&view, &mut cx);
    picker_move_to(&view, &mut cx, "paper");
    cx.simulate_keystrokes("cmd-enter");
    settle(&view, &mut cx);
    let current = std::fs::read_to_string(themes.join("state/current.json")).expect("the test theme state");
    assert!(current.contains("\"light\": \"paper\""), "{current}");
    assert!(view.read_with(&cx, |w, _| w.picker.is_none()));
    assert_eq!(cx.read(|cx| cx.global::<Ui>().settings.theme.clone()), "system", "Crow follows System");
}

#[gpui::test]
fn without_a_theme_index_the_picker_lists_the_builtins_and_cannot_apply_to_all_apps(cx: &mut TestAppContext) {
    let root = fixture("theme-no-index");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-alt-t");
    settle(&view, &mut cx);
    let (ids, index) = view.read_with(&cx, |w, _| {
        let choice = &w.picker.as_ref().expect("the picker opens").choice;
        ((0..choice.entries.len()).map(|i| choice.id(i)).collect::<Vec<_>>(), choice.index)
    });
    assert_eq!(ids[0], "system");
    assert_eq!(ids.len(), 11, "{ids:?}");
    assert!(ids.contains(&"finder-light".to_owned()) && ids.contains(&"solarized-dark".to_owned()));
    assert!(!index);
    assert!(cx.debug_bounds("theme-everywhere").is_none(), "no Apply to All Apps without an index");
    let state = cx.read(|cx| cx.global::<Ui>().themes_state_dir.clone());
    cx.simulate_keystrokes("cmd-enter");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.picker.is_some()), "the key does nothing");
    assert!(!state.exists(), "nothing was written");
}

#[gpui::test]
fn a_theme_index_created_while_running_shows_in_the_picker(cx: &mut TestAppContext) {
    let root = fixture("theme-index-later");
    let (view, mut cx) = open(cx, &root);
    let _themes = theme_index(&mut cx);
    cx.simulate_keystrokes("cmd-alt-t");
    settle(&view, &mut cx);
    let (has_paper, index) = view.read_with(&cx, |w, _| {
        let choice = &w.picker.as_ref().expect("the picker opens").choice;
        ((0..choice.entries.len()).any(|i| choice.id(i) == "paper"), choice.index)
    });
    assert!(has_paper && index);
    assert!(cx.debug_bounds("theme-everywhere").is_some(), "Apply to All Apps appears with an index");
}

#[gpui::test]
fn system_in_light_appearance_is_finder_light(cx: &mut TestAppContext) {
    let root = fixture("theme-system-light");
    let (_view, mut cx) = open(cx, &root);
    cx.update(|_, cx| {
        let (dir, state) = {
            let ui = cx.global::<Ui>();
            (ui.themes_dir.clone(), ui.themes_state_dir.clone())
        };
        let id = crow_theme::resolve_theme_id(Some("system"), crow_theme::Variant::Light, &dir, &state);
        assert_eq!(id, "finder-light");
    });
}

#[gpui::test]
fn the_translucent_sidebar_is_opt_in_and_follows_the_setting(cx: &mut TestAppContext) {
    let root = fixture("translucent");
    let (_view, mut cx) = open(cx, &root);
    assert!(!cx.read(|cx| cx.global::<Ui>().translucent), "off by default, even for the Finder themes");
    cx.update(|_, cx| crate::ui::set_setting(crate::ui::SettingChange::TranslucentSidebar(true), cx));
    assert!(cx.read(|cx| cx.global::<Ui>().translucent));
    cx.update(|_, cx| crate::ui::set_setting(crate::ui::SettingChange::TranslucentSidebar(false), cx));
    assert!(!cx.read(|cx| cx.global::<Ui>().translucent));
}

#[gpui::test]
fn control_command_s_hides_and_shows_the_sidebar(cx: &mut TestAppContext) {
    let root = fixture("sidebar-toggle");
    let (view, mut cx) = open(cx, &root);
    settle(&view, &mut cx);
    let toolbar = |cx: &mut VisualTestContext| cx.debug_bounds("toolbar").expect("the toolbar is drawn");
    let sidebar = cx.debug_bounds("sidebar").expect("the sidebar shows at first");
    assert_eq!(toolbar(&mut cx).left(), sidebar.right(), "the toolbar sits right of the full-height sidebar");
    cx.simulate_keystrokes("ctrl-cmd-s");
    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("sidebar").is_none(), "the sidebar is gone");
    assert_eq!(toolbar(&mut cx).left(), px(0.), "the toolbar takes the whole width");
    cx.simulate_keystrokes("ctrl-cmd-s");
    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("sidebar").is_some(), "the same key brings it back");
}

#[gpui::test]
fn the_left_sidebar_slides_with_motion_on_and_snaps_with_it_off(cx: &mut TestAppContext) {
    let root = fixture("sidebar-slide");
    let (view, mut cx) = open(cx, &root);
    settle(&view, &mut cx);
    let full = cx.debug_bounds("sidebar").expect("the sidebar shows").right();
    cx.simulate_keystrokes("ctrl-cmd-s");
    let mid = cx.debug_bounds("toolbar").expect("toolbar").left();
    assert!(mid > px(0.) && mid <= full, "the toolbar is still moving left while the sidebar slides: {mid:?}");
    assert!(cx.debug_bounds("sidebar").is_some(), "the sidebar is drawn while it slides");
    finish_motion(&view, &mut cx);
    assert_eq!(cx.debug_bounds("toolbar").expect("toolbar").left(), px(0.), "the slide ends hidden");
    assert!(cx.debug_bounds("sidebar").is_none());

    cx.update(|_, cx| crate::ui::set_setting(crate::ui::SettingChange::Motion(crow_core::motion::MotionMode::Off), cx));
    cx.simulate_keystrokes("ctrl-cmd-s");
    assert_eq!(cx.debug_bounds("toolbar").expect("toolbar").left(), full, "motion off shows it in one frame");
}

#[gpui::test]
fn a_pending_rename_does_not_take_focus_from_an_overlay(cx: &mut TestAppContext) {
    let root = fixture("overlay-focus-rename");
    let (view, mut cx) = open(cx, &root);
    let pane = pane(&view, &cx);
    // A new item's row is not listed yet, so its rename waits for the load —
    // the state ⌘⇧N/⌥⌘N leaves while a big folder reloads.
    let path = root.join("later.txt");
    pane.update(&mut cx, |pane, cx| pane.show_results(vec![path.clone()], true, cx));
    cx.simulate_keystrokes("cmd-k");
    std::fs::write(&path, "x").expect("create the file");
    pane.update(&mut cx, |pane, cx| {
        let folder = pane.test_folder();
        folder.update(cx, |folder, cx| folder.reload(cx));
    });
    settle(&view, &mut cx);
    let palette = cx
        .update(|_, cx| view.read(cx).palette.as_ref().map(|palette| palette.input.read(cx).focus_handle(cx)))
        .expect("the palette opens");
    cx.simulate_keystrokes("down");
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(palette), "focus stays in the palette");
    assert!(violations(&view, &mut cx).is_empty());
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);

    // The theme picker, the other overlay a pending rename raced in the fuzz runs.
    cx.simulate_keystrokes("alt-cmd-t");
    settle(&view, &mut cx);
    let picker = view.read_with(&cx, |w, _| w.picker.as_ref().map(|p| p.focus.clone())).expect("the picker opens");
    let path = root.join("later-2.txt");
    pane.update(&mut cx, |pane, cx| pane.show_results(vec![path.clone()], true, cx));
    std::fs::write(&path, "x").expect("create the file");
    pane.update(&mut cx, |pane, cx| {
        let folder = pane.test_folder();
        folder.update(cx, |folder, cx| folder.reload(cx));
    });
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down");
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(picker), "focus stays in the picker");
    assert!(violations(&view, &mut cx).is_empty());
}

/// Guards the `NoAction` list in `actions.rs`: every key that acts on the
/// window must do nothing while a sheet is open, so a new window binding
/// without a `Sheet` block fails here.
#[gpui::test]
fn sheets_block_every_window_key(cx: &mut TestAppContext) {
    use crate::keys::{KeyScope, context_stack};
    let root = fixture("sheet-keys");
    let (_view, mut cx) = open(cx, &root);
    // App-level keys still work with a sheet open, as in macOS.
    let allowed = ["cmd-m", "cmd-h", "alt-cmd-h", "cmd-q"];
    let leaks = cx.update(|_, cx| {
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let mut leaks = Vec::new();
        for layer in [crow_core::KeymapLayer::Finder, crow_core::KeymapLayer::Vim] {
            let window = context_stack(KeyScope::Window, layer);
            let sheet = context_stack(KeyScope::Sheet, layer);
            for binding in keymap.bindings() {
                let keys = binding.keystrokes().iter().map(|key| key.inner().unparse(gpui::OperatingSystem::Mac));
                let keys = keys.collect::<Vec<_>>().join(" ");
                if allowed.contains(&keys.as_str()) {
                    continue;
                }
                let wins = |stack: &[gpui::KeyContext]| {
                    let (found, _) = keymap.bindings_for_input(binding.keystrokes(), stack);
                    found.first().is_some_and(|found| found.action().partial_eq(binding.action()))
                };
                if wins(&window) && wins(&sheet) {
                    leaks.push(format!("{keys} ({})", binding.action().name()));
                }
            }
        }
        leaks.sort();
        leaks.dedup();
        leaks
    });
    assert!(leaks.is_empty(), "window keys act behind a sheet; add a Sheet NoAction in actions.rs: {leaks:?}");
}

#[gpui::test]
fn tab_stays_in_the_theme_picker(cx: &mut TestAppContext) {
    let root = fixture("picker-tab");
    let (view, mut cx) = open(cx, &root);
    let _themes = theme_index(&mut cx);
    cx.simulate_keystrokes("cmd-alt-t");
    settle(&view, &mut cx);
    let focus = view.read_with(&cx, |w, _| w.picker.as_ref().map(|p| p.focus.clone())).expect("picker open");

    cx.simulate_keystrokes("tab");
    assert!(view.read_with(&cx, |w, _| w.picker.is_some()), "Tab keeps the picker open");
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(focus.clone()), "Tab stays in the picker");

    cx.simulate_keystrokes("shift-tab");
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(focus.clone()), "Shift-Tab stays in the picker");

    // Window-level keys act on the window behind the sheet; they must not here.
    cx.simulate_keystrokes("cmd-shift-[ cmd-t cmd-k");
    assert!(view.read_with(&cx, |w, _| w.picker.is_some()), "the picker stays open");
    assert!(view.read_with(&cx, |w, _| w.palette.is_none()), "Cmd-K does not open the palette behind it");
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(focus), "focus stays in the picker");
    let found = violations(&view, &mut cx);
    assert!(found.is_empty(), "{found:?}");
}

#[gpui::test]
fn parent_selects_where_you_came_from_and_history_works(cx: &mut TestAppContext) {
    let root = fixture("history");
    let (view, mut cx) = open(cx, &root.join("alpha"));

    cx.simulate_keystrokes("cmd-up");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "Going up selects the folder you came from");

    cx.simulate_keystrokes("down cmd-down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"));

    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root);
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"), "Back selects the folder you left");

    cx.simulate_keystrokes("cmd-]");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"));
}

#[gpui::test]
fn tabs_open_next_to_the_active_one_and_close(cx: &mut TestAppContext) {
    let root = fixture("tabs");
    let (view, mut cx) = open(cx, &root);

    cx.simulate_keystrokes("cmd-t");
    settle(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |w, _| w.tabs.len()), 2);
    assert_eq!(dir(&view, &cx), root, "A new tab opens on the current folder");

    cx.simulate_keystrokes("down cmd-down");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-shift-[");
    assert_eq!(dir(&view, &cx), root, "Each tab keeps its own folder");

    cx.simulate_keystrokes("cmd-w");
    assert_eq!(view.read_with(&cx, |w, _| w.tabs.len()), 1);
}

#[gpui::test]
fn same_named_tabs_announce_their_parent_paths(cx: &mut TestAppContext) {
    let root = fixture("tab-parents");
    let first = root.join("first/Shared");
    let second = root.join("second/Shared");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let (view, mut cx) = open(cx, &first);
    view.update_in(&mut cx, |this, window, cx| this.open_tab_at(second.clone(), window, cx));
    settle(&view, &mut cx);

    let elements = cx.update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec());
    for (selector, path) in [("tab-0", &first), ("tab-1", &second)] {
        let tab = elements.iter().find(|element| element.selector.as_deref() == Some(selector)).unwrap();
        assert_eq!(tab.role, Some(Role::Tab));
        let label = format!("Shared, in {}", path.parent().unwrap().display());
        assert_eq!(tab.label.as_deref(), Some(label.as_str()));
    }
    let first_tab = cx.debug_bounds("tab-0").unwrap();
    cx.simulate_click(first_tab.center(), Default::default());
    assert_eq!(dir(&view, &cx), first);
}

#[gpui::test]
fn closing_the_last_window_leaves_the_app_running(app: &mut TestAppContext) {
    let root = fixture("close-resident");
    let (_view, mut cx) = open(app, &root);

    cx.simulate_keystrokes("cmd-w");
    app.run_until_parked();
    assert_eq!(app.update(|cx| cx.windows().len()), 0, "the idle window closes");
}

#[gpui::test]
fn closing_the_last_window_with_work_asks_first(app: &mut TestAppContext) {
    let root = fixture("close-pending");
    let (view, mut cx) = open(app, &root);
    inject_running(&mut cx);

    cx.simulate_keystrokes("cmd-w");
    app.run_until_parked();
    assert_eq!(app.update(|cx| cx.windows().len()), 1, "the window stays open to ask");
    assert!(
        view.read_with(&cx, |w, _| matches!(
            w.sheet,
            Some(Sheet::StopOperation { intent: crate::operations::StopIntent::Close, .. })
        )),
        "the close sheet is up"
    );
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.read(|cx| cx.global::<Operations>().has_active()), "Escape keeps the operation and the window");
    clear_running(&mut cx);
}

#[gpui::test]
fn quitting_with_no_window_opens_one_and_asks(app: &mut TestAppContext) {
    let root = fixture("quit-resident");
    let (_view, mut cx) = open(app, &root);
    app.update(|cx| cx.set_global(LaunchFolder(root.to_path_buf())));

    cx.simulate_keystrokes("cmd-w");
    app.run_until_parked();
    assert_eq!(app.update(|cx| cx.windows().len()), 0);

    // A later request can still be running with no window open (a Dock reopen,
    // say); ⌘Q opens one to ask in.
    app.update(|cx| {
        crate::operations::test_active_in(
            cx,
            Request::Trash { paths: std::sync::Arc::from([PathBuf::from("/tmp/crow-quit")]) },
            crate::operations::JobPhase::Running,
            crow_fs::ops::Progress { done_items: 1, total_items: 2, ..Default::default() },
        );
    });
    app.update(quit);
    app.run_until_parked();
    let handle = app
        .update(|cx| cx.windows().first().and_then(|w| w.downcast::<CrowWindow>()))
        .expect("⌘Q opened a window to ask in");
    let asking =
        handle.update(app, |this, _, _| matches!(this.sheet, Some(Sheet::StopOperation { .. }))).expect("window alive");
    assert!(asking, "the Stop and Quit sheet is up");
    assert!(app.update(|cx| cx.global::<Operations>().has_active()), "nothing is cancelled before the answer");
    app.update(crate::operations::test_clear);
}

#[gpui::test]
fn open_path_opens_a_folder_and_reveals_a_file(cx: &mut TestAppContext) {
    let root = fixture("open-path");
    let (_view, mut cx) = open(cx, &root);

    let folder = root.join("alpha");
    cx.update(|_, cx| open_path(folder.clone(), true, cx));
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| cx.windows().len()), 2);
    let handle = cx.update(|_, cx| cx.windows()[1].downcast::<CrowWindow>().expect("folder window"));
    let mut folder_cx = VisualTestContext::from_window(handle.into(), &cx);
    let folder_view = handle.root(&mut folder_cx).expect("root view");
    settle(&folder_view, &mut folder_cx);
    assert_eq!(dir(&folder_view, &folder_cx), folder);

    let file = root.join("notes.txt");
    cx.update(|_, cx| open_path(file.clone(), false, cx));
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| cx.windows().len()), 3);
    let handle = cx.update(|_, cx| cx.windows()[2].downcast::<CrowWindow>().expect("file window"));
    let mut file_cx = VisualTestContext::from_window(handle.into(), &cx);
    let file_view = handle.root(&mut file_cx).expect("root view");
    settle(&file_view, &mut file_cx);
    assert_eq!(dir(&file_view, &file_cx), root);
    assert_eq!(selected(&file_view, &file_cx).as_deref(), Some("notes.txt"));
}

#[gpui::test]
fn closing_with_other_windows_open_just_closes(app: &mut TestAppContext) {
    let root = fixture("close-free");
    let (_view, mut cx) = open(app, &root);
    cx.simulate_keystrokes("cmd-n");
    cx.run_until_parked();
    assert_eq!(app.update(|cx| cx.windows().len()), 2);
    inject_running(&mut cx);
    // Another window stays open, so the operation keeps going without asking.
    cx.simulate_keystrokes("cmd-w");
    app.run_until_parked();
    assert_eq!(app.update(|cx| cx.windows().len()), 1, "closed without a sheet");
    app.update(crate::operations::test_clear);
}

#[gpui::test]
fn quitting_mid_operation_asks_first(cx: &mut TestAppContext) {
    let root = fixture("quit-guard");
    let (view, mut cx) = open(cx, &root);
    inject_running(&mut cx);
    // Menu, palette and ⌘Q all go through `quit`.
    cx.update(|_, cx| quit(cx));
    cx.run_until_parked();
    assert!(
        view.read_with(&cx, |w, _| matches!(w.sheet, Some(Sheet::StopOperation { .. }))),
        "⌘Q asks while the move runs"
    );
    cx.simulate_keystrokes("escape");
    assert!(cx.read(|cx| cx.global::<Operations>().has_active()), "Escape keeps it running");
    clear_running(&mut cx);
}

#[gpui::test]
fn list_name_column_follows_the_window_width(cx: &mut TestAppContext) {
    let root = fixture("list-width");
    let (_view, mut cx) = open(cx, &root);
    let widths = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        let name = cx.debug_bounds("column-header-0").expect("Name header").size.width;
        let next = cx.debug_bounds("column-header-1").expect("second header").size.width;
        let table = cx.debug_bounds("table-header").expect("header").size.width;
        (name, next, table)
    };
    cx.simulate_resize(gpui::size(px(1400.), px(700.)));
    let (wide_name, wide_next, wide_table) = widths(&mut cx);
    cx.simulate_resize(gpui::size(px(1200.), px(700.)));
    let (narrow_name, narrow_next, narrow_table) = widths(&mut cx);
    assert!(wide_table > narrow_table, "the list got narrower");
    assert_eq!(wide_next, narrow_next, "the other columns keep their widths");
    assert_eq!(wide_name - narrow_name, wide_table - narrow_table, "Name absorbs the whole change");

    // Narrower than every column's minimum: whole columns hide from the right, so no
    // cell runs past the list's edge.
    for width in [900., 760., 640.] {
        cx.simulate_resize(gpui::size(px(width), px(700.)));
        cx.run_until_parked();
        let table = cx.debug_bounds("table-header").expect("header");
        let shown: Vec<_> = (0..6).filter_map(|i| cx.debug_bounds(format!("column-header-{i}").leak())).collect();
        assert!(!shown.is_empty(), "Name always shows");
        for cell in &shown {
            assert!(cell.right() <= table.right() + px(0.5), "at {width}: {cell:?} past {table:?}");
        }
    }
}

#[gpui::test]
fn list_columns_fit_with_preview_open_at_launch(cx: &mut TestAppContext) {
    let root = fixture("preview-list-width");
    let bounds = Bounds::new(point(px(0.), px(0.)), size(px(1200.), px(760.)));
    let options = WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() };
    let (view, mut cx) = open_with_before(cx, &root, options, |cx| {
        let config = &cx.global::<Ui>().config_dir;
        std::fs::write(config.join("settings.toml"), "show_preview = true\n[window]\nsidebar_width = 294\n")
            .expect("write settings");
        std::fs::write(
            config.join("views.toml"),
            "[defaults]\ncolumns = [\"modified\", \"size\", \"kind\", \"added\"]\n",
        )
        .expect("write views");
        ui::reload_config(cx);
    });
    let header = |cx: &mut VisualTestContext, id| cx.debug_bounds(id).expect("column header");
    let name = header(&mut cx, "column-header-0");
    let kind = header(&mut cx, "column-header-3");
    assert!(name.size.width >= px(220.));
    assert!(kind.size.width < px(100.), "Kind gives up room for file names");
    assert_eq!(header(&mut cx, "column-header-4").right(), header(&mut cx, "table-header").right());
    let row_name = cx.debug_bounds("row-name-notes.txt").expect("name cell");
    assert_eq!(row_name.right() + px(8.), name.right(), "the name cell ends at the same divider");

    cx.simulate_keystrokes("cmd-shift-p");

    finish_motion(&view, &mut cx);
    assert!(cx.debug_bounds("preview").is_none());
    assert!(header(&mut cx, "column-header-0").size.width > name.size.width);
    assert!(header(&mut cx, "column-header-3").size.width > kind.size.width);

    cx.simulate_keystrokes("cmd-shift-p");

    finish_motion(&view, &mut cx);
    assert_eq!(header(&mut cx, "column-header-0"), name);
    assert_eq!(header(&mut cx, "column-header-3"), kind);
}

#[gpui::test]
fn hidden_files_toggle_applies_to_every_tab(cx: &mut TestAppContext) {
    let root = fixture("hidden");
    std::fs::write(root.join(".secret"), "").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    let count = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, cx| p.item_count(cx));
    assert_eq!(count(&cx), 4, "hidden files show by default");

    cx.simulate_keystrokes("cmd-t cmd-shift-.");
    settle(&view, &mut cx);
    assert_eq!(count(&cx), 3);
    cx.simulate_keystrokes("cmd-shift-[");
    assert_eq!(count(&cx), 3, "The other tab hides hidden files too");
}

fn selected_names(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> Vec<String> {
    pane(view, cx).read_with(cx, |p, cx| p.selected_names(cx))
}

fn names(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> Vec<String> {
    pane(view, cx).read_with(cx, |p, cx| p.names(cx))
}

#[gpui::test]
fn shift_arrows_extend_and_cmd_a_selects_all(cx: &mut TestAppContext) {
    let root = fixture("multi");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down shift-down");
    assert_eq!(selected_names(&view, &cx), ["beta", "notes.txt"]);
    cx.simulate_keystrokes("shift-up shift-up");
    assert_eq!(selected_names(&view, &cx), ["alpha", "beta"], "the range pivots on where it started");
    cx.simulate_keystrokes("cmd-a");
    assert_eq!(selected_names(&view, &cx), ["alpha", "beta", "notes.txt"]);
    cx.simulate_keystrokes("down");
    assert_eq!(selected_names(&view, &cx), ["beta"], "a plain arrow collapses to one item");
}

#[gpui::test]
fn selection_islands_round_the_ends_and_rule_the_middle(cx: &mut TestAppContext) {
    let root = fixture("islands");
    let (view, mut cx) = open(cx, &root);
    let rows_before =
        ["row-alpha", "row-beta", "row-notes.txt"].map(|selector| cx.debug_bounds(selector).expect("row"));
    // One row: alpha is the first load's selection.
    assert!(cx.debug_bounds("island-top-alpha").is_some());
    assert!(cx.debug_bounds("island-bottom-alpha").is_some());
    assert!(cx.debug_bounds("island-rule-alpha").is_none());
    assert!(cx.debug_bounds("island-top-beta").is_none());

    // Two adjacent rows: one box, one rule.
    cx.simulate_keystrokes("shift-down");
    assert_eq!(selected_names(&view, &cx), ["alpha", "beta"]);
    assert!(cx.debug_bounds("island-top-alpha").is_some());
    assert!(cx.debug_bounds("island-bottom-alpha").is_none(), "alpha continues into beta");
    assert!(cx.debug_bounds("island-top-beta").is_none(), "beta continues alpha's island");
    assert!(cx.debug_bounds("island-bottom-beta").is_some());
    let beta = cx.debug_bounds("row-beta").expect("beta row");
    let rule = cx.debug_bounds("island-rule-beta").expect("one rule inside the island");
    assert!(rule.left() >= beta.left() + px(4.), "the rule is inset on the left: {rule:?} vs {beta:?}");
    assert!(rule.right() <= beta.right() - px(4.), "the rule is inset on the right: {rule:?} vs {beta:?}");
    assert!(cx.debug_bounds("island-rule-notes.txt").is_none());

    // Three adjacent rows: two rules, one box.
    cx.simulate_keystrokes("shift-down");
    assert_eq!(selected_names(&view, &cx), ["alpha", "beta", "notes.txt"]);
    assert!(cx.debug_bounds("island-rule-notes.txt").is_some(), "the second rule");
    assert!(cx.debug_bounds("island-top-notes.txt").is_none());
    assert!(cx.debug_bounds("island-bottom-notes.txt").is_some());

    // Two islands separated by an unselected row: each gets its own box, no rule.
    cx.simulate_keystrokes("escape");
    click_selector(&mut cx, "row-alpha");
    let notes = cx.debug_bounds("row-notes.txt").expect("notes row");
    cx.simulate_click(notes.center(), gpui::Modifiers::command());
    assert_eq!(selected_names(&view, &cx), ["alpha", "notes.txt"]);
    assert!(cx.debug_bounds("island-bottom-alpha").is_some());
    assert!(cx.debug_bounds("island-top-notes.txt").is_some());
    assert!(cx.debug_bounds("island-rule-notes.txt").is_none(), "separate islands have no rule");
    assert!(cx.debug_bounds("island-top-beta").is_none());

    let rows_after = ["row-alpha", "row-beta", "row-notes.txt"].map(|selector| cx.debug_bounds(selector).expect("row"));
    for (before, after) in rows_before.iter().zip(rows_after.iter()) {
        assert_eq!(before.top(), after.top(), "selection never moves a row");
        assert_eq!(after.size.height, px(crate::pane::ROW_HEIGHT), "row height is unchanged");
    }
}

#[gpui::test]
fn typing_selects_by_name_and_space_continues_a_name(cx: &mut TestAppContext) {
    let root = fixture("typeselect");
    std::fs::write(root.join("my file.txt"), "").expect("create fixture");
    std::fs::write(root.join("my_other.txt"), "").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("b e");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"));
    std::thread::sleep(crow_core::TypeSelect::TIMEOUT + std::time::Duration::from_millis(50));
    cx.simulate_keystrokes("m y space f");
    assert_eq!(selected(&view, &cx).as_deref(), Some("my file.txt"), "Space mid-name is part of the name");
}

#[gpui::test]
fn type_select_shows_its_prefix_and_clears(cx: &mut TestAppContext) {
    let root = fixture("typeselect-bar");
    let executor = cx.executor();
    let (view, mut cx) = open(cx, &root);

    cx.simulate_keystrokes("n o");
    assert_eq!(bar_state(&view, &mut cx).type_select.as_deref(), Some("no"), "the bar shows what was typed");
    assert!(cx.debug_bounds("bar-type-select").is_some(), "the query is drawn in the transient slot");

    // Escape dismisses the query and keeps the row it selected, as Finder does.
    cx.simulate_keystrokes("escape");
    assert_eq!(bar_state(&view, &mut cx).type_select, None);
    assert!(cx.debug_bounds("bar-type-select").is_none(), "the query is gone");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "Escape keeps the selection");

    // The run expires on its own.
    cx.simulate_keystrokes("n o");
    assert_eq!(bar_state(&view, &mut cx).type_select.as_deref(), Some("no"));
    executor.advance_clock(crow_core::TypeSelect::TIMEOUT + Duration::from_millis(10));
    cx.run_until_parked();
    assert_eq!(bar_state(&view, &mut cx).type_select, None, "the prefix clears after the timeout");
    assert!(cx.debug_bounds("bar-type-select").is_none());
}

#[gpui::test]
fn type_select_query_stays_out_of_the_filter_and_vim(cx: &mut TestAppContext) {
    let root = fixture("typeselect-quiet");
    let (view, mut cx) = open(cx, &root);

    // Starting the filter dismisses a run that was already going.
    cx.simulate_keystrokes("n");
    assert_eq!(bar_state(&view, &mut cx).type_select.as_deref(), Some("n"));
    cx.simulate_keystrokes("/");
    assert_eq!(bar_state(&view, &mut cx).type_select, None, "the filter field owns its own query");
    cx.simulate_input("n");
    assert_eq!(bar_state(&view, &mut cx).type_select, None, "typing in the field is not type-to-select");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);

    // Vim letters are commands, not a prefix.
    write_config(&view, &mut cx, "settings.toml", "keymap = \"vim\"\n");
    cx.simulate_keystrokes("j");
    assert_eq!(bar_state(&view, &mut cx).type_select, None, "the Vim layer does not type-to-select");
}

#[gpui::test]
fn return_renames_by_default_and_f2_renames_in_both_modes(cx: &mut TestAppContext) {
    let root = fixture("enter-default");
    let (view, mut cx) = open(cx, &root);

    cx.simulate_keystrokes("enter");
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |p, _| p.renaming_path()),
        Some(root.join("alpha")),
        "Return renames by default"
    );
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);

    write_config(&view, &mut cx, "settings.toml", "enter = \"open\"\n");
    cx.simulate_keystrokes("f2");
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |p, _| p.renaming_path()),
        Some(root.join("alpha")),
        "F2 renames with enter = open too"
    );
}

#[gpui::test]
fn enter_opens_in_open_mode_but_sidebar_and_search_still_open(cx: &mut TestAppContext) {
    let root = fixture("enter-open");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "settings.toml", "enter = \"open\"\n");

    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"), "Return opens the cursor folder");
    assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.is_renaming()));

    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("alpha");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("down enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"), "Return in search results still opens");

    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("beta")]));
    cx.simulate_keystrokes("tab");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"), "Return in the sidebar still opens");
}

#[gpui::test]
fn rename_with_a_multi_selection_opens_the_batch_sheet(cx: &mut TestAppContext) {
    let root = fixture("rename-multi");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down shift-down");
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.selected_count(cx)), 2);

    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.is_renaming()), "multiple items do not start an inline field");
    assert!(view.read_with(&cx, |w, _| matches!(w.sheet, Some(Sheet::BatchRename(_)))), "the batch sheet is up");
    assert!(root.join("alpha").exists() && root.join("beta").exists(), "nothing changed yet");

    // One item: the name field still opens.
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(pane(&view, &cx).read_with(&cx, |p, _| p.is_renaming()), "one item renames");
}

#[gpui::test]
fn filter_narrows_rows_and_escape_restores_focus(cx: &mut TestAppContext) {
    let root = fixture("filter");
    let (view, mut cx) = open(cx, &root);

    cx.simulate_keystrokes("/");
    cx.simulate_input("AL");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0)], "matching is case-insensitive");
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.item_count(cx)), 3, "the total stays visible");

    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx).len(), 3, "Escape clears the filter");
    cx.simulate_keystrokes("n");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "focus is back on the list for type-to-select");
}

#[gpui::test]
fn tag_filter_requires_every_tag_and_reuses_metadata_for_name_changes(cx: &mut TestAppContext) {
    let root = fixture("tag-filter");
    let (view, mut cx) = open(cx, &root);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.focused_folder_for_test());
    let alpha = root.join("alpha");
    let beta = root.join("beta");
    let notes = root.join("notes.txt");
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut tags = std::collections::HashMap::new();
    tags.insert(alpha.clone(), Ok(vec!["Work".into(), "review".into()]));
    tags.insert(beta.clone(), Ok(vec!["Work".into()]));
    tags.insert(notes.clone(), Err("no permission".into()));
    folder.update(&mut cx, |folder, _| {
        folder.set_tag_reader_for_test(Arc::new(TagMap { tags, reads: reads.clone() }));
    });

    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_folder_tag_filter(vec!["Work".into()], cx));
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0), ("beta".to_owned(), 0)]);
    assert_eq!(folder.read_with(&cx, |folder, _| folder.tag_errors()), 1, "the unreadable entry is reported");
    assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 3);

    // A new constraint never shows the previous constraint's rows while the new
    // scan runs; the field says it is scanning instead.
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_folder_tag_filter(vec!["review".into()], cx));
    assert!(rows(&view, &cx).is_empty(), "the old constraint's rows are not a snapshot of the new one");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0)]);

    // Changing the tag set rereads only when a path's fact is missing; all three
    // are cached, so adding `review` is classification, not another tag read.
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_folder_tag_filter(vec!["Work".into(), "review".into()], cx));
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0)]);
    assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 3);

    // The name filter applies on top without a metadata read.
    cx.simulate_keystrokes("/");
    cx.simulate_input("AL");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0)]);
    assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 3);

    // Removing the last tag constraint restores names-only filtering at once.
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_folder_tag_filter(Vec::new(), cx));
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0)], "the name filter still applies");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0), ("beta".to_owned(), 0), ("notes.txt".to_owned(), 0)]);
}

/// Holds every tag read until the test opens the gate, so two scans overlap.
struct HeldTags {
    open: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    /// How many reads are waiting at the gate.
    entered: Arc<std::sync::atomic::AtomicUsize>,
}

impl crow_search::TagReader for HeldTags {
    fn read_tags(&self, path: &Path) -> Result<Vec<String>, String> {
        self.entered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (lock, wake) = &*self.open;
        let mut open = lock.lock().expect("gate");
        while !*open {
            open = wake.wait(open).expect("gate");
        }
        Ok(if path.ends_with("alpha") { vec!["Work".into(), "review".into()] } else { vec!["Work".into()] })
    }
}

#[gpui::test]
fn a_stale_tag_scan_that_finishes_late_is_dropped(cx: &mut TestAppContext) {
    let root = fixture("tag-stale");
    let (view, mut cx) = open(cx, &root);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.focused_folder_for_test());
    let open_gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    folder.update(&mut cx, |folder, _| {
        folder.set_tag_reader_for_test(Arc::new(HeldTags { open: open_gate.clone(), entered: entered.clone() }))
    });

    // Scan 1 (`Work`: alpha and beta) is held inside the reader when the
    // constraint changes to `review` (alpha only) and scan 2 starts. The gate
    // opens from another thread, since the parked executor waits on the readers.
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_folder_tag_filter(vec!["Work".into()], cx));
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_folder_tag_filter(vec!["review".into()], cx));
    std::thread::spawn(move || {
        // Open the gate once scan 1 is held inside the reader (scan 2 was started
        // before this thread), so scan 1 really does finish after scan 2 began.
        let limit = Instant::now() + std::time::Duration::from_secs(5);
        while entered.load(std::sync::atomic::Ordering::SeqCst) < 1 && Instant::now() < limit {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (lock, wake) = &*open_gate;
        *lock.lock().expect("gate") = true;
        wake.notify_all();
    });
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0)], "scan 1's `Work` snapshot never lands");
}

#[gpui::test]
fn closing_a_tab_with_a_tag_destination_drops_its_session(cx: &mut TestAppContext) {
    let root = fixture("tag-release");
    let (view, mut cx) = open(cx, &root);
    let window = cx.update(|_, cx| cx.windows()[0]);
    let tag = crow_core::TagId::new("Work");
    let pane_entity = pane(&view, &cx);
    cx.update_window(window, |_, window, cx| {
        pane_entity.update(cx, |pane, cx| pane.open_tag(tag.clone(), window, cx));
    })
    .expect("open the tag");
    wait_for_pane_search(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, _| pane.session_counts_for_test()), (0, 1));
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.release_listings(cx));
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, _| pane.session_counts_for_test()), (0, 0));
}

#[gpui::test]
fn releasing_the_window_sidebar_cancels_saved_query_counts(cx: &mut TestAppContext) {
    let root = fixture("sidebar-release");
    let (view, mut cx) = open(cx, &root);
    let sidebar = view.read_with(&cx, |view, _| view.sidebar.clone());
    sidebar.update(&mut cx, |sidebar, cx| sidebar.release_plugins(cx));
    assert!(sidebar.read_with(&cx, |sidebar, _| sidebar.counts_cancelled_for_test()));
}

struct AllWorkTags {
    reads: Arc<std::sync::atomic::AtomicUsize>,
}

impl crow_search::TagReader for AllWorkTags {
    fn read_tags(&self, _: &Path) -> Result<Vec<String>, String> {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(vec!["Work".into()])
    }
}

#[gpui::test]
#[ignore = "bench: needs target/fixture-100k"]
fn bench_tag_filter_100k(cx: &mut TestAppContext) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/fixture-100k");
    assert!(root.is_dir(), "run `cargo run --release -p crow-app -- --make-fixture target/fixture-100k 100000`");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    settle(&view, &mut cx);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.focused_folder_for_test());
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    folder.update(&mut cx, |folder, _| folder.set_tag_reader_for_test(Arc::new(AllWorkTags { reads: reads.clone() })));
    let started = Instant::now();
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_folder_tag_filter(vec!["Work".into()], cx));
    let mut first_ms = None;
    for _ in 0..20_000 {
        cx.run_until_parked();
        let (scanning, rows, batch_ms) =
            folder.read_with(&cx, |folder, _| (folder.tag_scanning(), folder.row_count(), folder.tag_first_batch_ms()));
        if first_ms.is_none() {
            first_ms = batch_ms;
        }
        if !scanning {
            let settled_ms = started.elapsed().as_secs_f64() * 1000.0;
            println!(
                "TAGBENCH first={:.1}ms settled={:.1}ms reads={} rows={rows}",
                first_ms.unwrap_or_default(),
                settled_ms,
                reads.load(std::sync::atomic::Ordering::Relaxed)
            );
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("tag scan never settled");
}

#[gpui::test]
fn tag_filter_includes_hidden_symlink_and_package_entries(cx: &mut TestAppContext) {
    let root = fixture("tag-filter-edges");
    std::fs::write(root.join(".hidden.txt"), "x").expect("hidden");
    std::fs::create_dir_all(root.join("Bundle.app/Contents")).expect("package");
    std::os::unix::fs::symlink(root.join("notes.txt"), root.join("link.txt")).expect("symlink");
    let (view, mut cx) = open(cx, &root);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.focused_folder_for_test());
    let mut tags = std::collections::HashMap::new();
    for name in [".hidden.txt", "Bundle.app", "link.txt"] {
        tags.insert(root.join(name), Ok(vec!["Work".into()]));
    }
    folder.update(&mut cx, |folder, _| {
        folder.set_tag_reader_for_test(Arc::new(TagMap {
            tags,
            reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }));
    });
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_folder_tag_filter(vec!["Work".into()], cx));
    settle(&view, &mut cx);
    assert_eq!(
        rows(&view, &cx),
        [("Bundle.app".to_owned(), 0), (".hidden.txt".to_owned(), 0), ("link.txt".to_owned(), 0)]
    );
}

#[gpui::test]
fn a_tag_only_filter_with_no_matches_shows_the_reason(cx: &mut TestAppContext) {
    let root = fixture("tag-filter-empty");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_folder_tag_filter(vec!["Missing".into()], cx));
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("filter-no-matches").is_some(), "the empty state names the tag constraint");
}

#[gpui::test]
fn a_tag_inventory_error_is_visible_without_pinned_tags(cx: &mut TestAppContext) {
    let root = fixture("tag-inventory-error");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<Ui>().tags.error = Some("Spotlight failed".into()));
    settle(&view, &mut cx);
    let looks = sidebar_looks(&view, &mut cx);
    assert!(
        looks.iter().any(|look| look.label == "Tags (index unavailable)"),
        "the Tags section names the unavailable index even with no pinned tags: {looks:?}"
    );
}

#[gpui::test]
fn filter_tag_control_opens_a_picker_and_applies_every_tag(cx: &mut TestAppContext) {
    let root = fixture("tag-picker");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<Ui>().tags.set_pinned(vec!["Work".into(), "review".into()]));
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.focused_folder_for_test());
    let mut tags = std::collections::HashMap::new();
    tags.insert(root.join("alpha"), Ok(vec!["Work".into()]));
    tags.insert(root.join("beta"), Ok(vec!["Work".into(), "review".into()]));
    tags.insert(root.join("notes.txt"), Ok(vec!["review".into()]));
    folder.update(&mut cx, |folder, _| {
        folder.set_tag_reader_for_test(Arc::new(TagMap {
            tags,
            reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }));
    });

    cx.simulate_keystrokes("/");
    settle(&view, &mut cx);
    finish_motion(&view, &mut cx);
    let control = cx.debug_bounds("filter-tags").expect("the visible tag control");
    cx.simulate_click(control.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("sheet-panel").is_some(), "the picker is open");
    let work = cx.debug_bounds("tag-toggle-0").expect("Work row");
    cx.simulate_click(work.center(), gpui::Modifiers::default());
    let done = cx.debug_bounds("tags-done").expect("Done");
    cx.simulate_click(done.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0), ("beta".to_owned(), 0)]);
    assert_eq!(cx.debug_bounds("filter-tags").map(|b| b.size.width > px(30.)), Some(true));

    // A second tag narrows to the one entry carrying both.
    let control = cx.debug_bounds("filter-tags").expect("control stays in the field");
    cx.simulate_click(control.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down space enter");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx), [("beta".to_owned(), 0)]);
}

#[gpui::test]
fn filter_exposes_match_ranges_per_row(cx: &mut TestAppContext) {
    let root = fixture("filter-ranges");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("PH");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0)]);
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.row_matches(cx)), [Some(2..4)]);
}

#[gpui::test]
fn filter_down_enters_the_matches_and_arrows_move(cx: &mut TestAppContext) {
    let root = fixture("filter-enter");
    let (view, mut cx) = open(cx, &root);

    cx.simulate_keystrokes("/");
    cx.simulate_input("a");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx).iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["alpha", "beta"]);

    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    let list_focus = pane(&view, &cx).read_with(&cx, |p, _| p.focus_handle().clone());
    assert!(cx.update(|window, _| list_focus.is_focused(window)), "↓ moves focus into the matches");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "the first ↓ lands on the current match");
    assert!(pane(&view, &cx).read_with(&cx, |p, _| p.is_filtering()), "the filter stays");

    cx.simulate_keystrokes("down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"), "the next ↓ moves within the matches");
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"), "the list's keys open the match");
    assert!(rows(&view, &cx).is_empty(), "the filter does not follow the navigation");

    cx.simulate_keystrokes("cmd-up");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx).len(), 3, "going back shows the whole folder again");
}

#[gpui::test]
fn filter_up_from_the_first_row_returns_to_the_field(cx: &mut TestAppContext) {
    let root = fixture("filter-up-field");
    let (view, mut cx) = open(cx, &root);
    let field_focus = |cx: &mut VisualTestContext| pane(&view, cx).read_with(cx, |p, cx| p.filter_focus(cx));
    cx.simulate_keystrokes("/");
    cx.simulate_input("a");
    settle(&view, &mut cx);
    let field = field_focus(&mut cx).expect("filter field");
    assert!(cx.update(|window, _| field.is_focused(window)), "the field starts focused");

    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));
    cx.simulate_keystrokes("up");
    settle(&view, &mut cx);
    let field = field_focus(&mut cx).expect("filter field");
    assert!(cx.update(|window, _| field.is_focused(window)), "↑ on the first row returns to the field");

    cx.simulate_input("l");
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.filter_query(cx)).as_deref(), Some("al"));
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0)]);

    cx.simulate_keystrokes("up");
    settle(&view, &mut cx);
    let field = field_focus(&mut cx).expect("filter field");
    assert!(cx.update(|window, _| field.is_focused(window)), "↑ in the field does nothing");
}

#[gpui::test]
fn filter_up_on_a_later_row_moves_up(cx: &mut TestAppContext) {
    let root = fixture("filter-up-row");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("a");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down down");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"));

    cx.simulate_keystrokes("up");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "↑ moves up before it leaves the list");
    let list_focus = pane(&view, &cx).read_with(&cx, |p, _| p.focus_handle().clone());
    assert!(cx.update(|window, _| list_focus.is_focused(window)), "the list keeps focus above the first row");
}

#[gpui::test]
fn filter_field_and_list_never_look_focused_together(cx: &mut TestAppContext) {
    let root = fixture("filter-one-focus");
    let (view, mut cx) = open(cx, &root);
    let fills =
        |cx: &mut VisualTestContext| cx.update(|window, cx| view.read(cx).pane().read(cx).selection_fills(window, cx));
    cx.simulate_keystrokes("/");
    cx.simulate_input("a");
    settle(&view, &mut cx);
    assert_eq!(fills(&mut cx), (0, 1), "the field owns focus; the match is inactive");

    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    assert_eq!(fills(&mut cx), (1, 0), "the list owns focus and the accent fill");
}

#[gpui::test]
fn filter_down_with_no_matches_stays_in_the_field(cx: &mut TestAppContext) {
    let root = fixture("filter-down-no-match");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("zzz");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    let field = pane(&view, &cx).read_with(&cx, |p, cx| p.filter_focus(cx)).expect("filter field");
    assert!(cx.update(|window, _| field.is_focused(window)), "↓ with no matches does nothing");
}

#[gpui::test]
fn filter_return_lands_on_the_first_match(cx: &mut TestAppContext) {
    let root = fixture("filter-return-first");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("b");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"), "the first match is selected");
    let list_focus = pane(&view, &cx).read_with(&cx, |p, _| p.focus_handle().clone());
    let list_focused = cx.update(|window, _| list_focus.is_focused(window));
    assert!(list_focused, "focus left the field for the list");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.is_filtering()), "Esc in the list clears the filter");

    cx.simulate_keystrokes("/");
    cx.simulate_input("zzz");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    let field = pane(&view, &cx).read_with(&cx, |p, cx| p.filter_focus(cx));
    let field_focused = cx.update(|window, _| field.is_some_and(|focus| focus.is_focused(window)));
    assert!(field_focused, "with no matches the field keeps focus");
}

#[gpui::test]
fn filter_commands_and_escape_work_with_the_list_focused(cx: &mut TestAppContext) {
    let root = fixture("filter-list-focus");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("a");
    settle(&view, &mut cx);

    let focus = pane(&view, &cx).read_with(&cx, |p, _| p.focus_handle().clone());
    cx.update(|window, cx| window.focus(&focus, cx));
    cx.simulate_keystrokes("cmd-a");
    assert_eq!(selected_names(&view, &cx), ["alpha", "beta"], "Cmd-A selects matching rows only");

    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx).len(), 3, "Escape on the list clears the filter too");
}

#[gpui::test]
fn filter_ignores_inline_children_until_cleared(cx: &mut TestAppContext) {
    let root = fixture("filter-inline");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    assert!(rows(&view, &cx).contains(&("inner".to_owned(), 1)), "alpha is open inline");

    cx.simulate_keystrokes("/");
    cx.simulate_input("inner");
    settle(&view, &mut cx);
    assert!(rows(&view, &cx).is_empty(), "a filter shows this folder's own matches, flat");

    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(rows(&view, &cx).contains(&("inner".to_owned(), 1)), "clearing restores the open folder");
}

#[gpui::test]
fn filter_letters_stay_in_the_field_in_the_vim_layer(cx: &mut TestAppContext) {
    let root = fixture("filter-vim");
    let (view, mut cx) = open(cx, &root);
    use_vim(&view, &mut cx);

    cx.simulate_keystrokes("/");
    cx.simulate_input("al");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0)], "l filters instead of moving right");

    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("j");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"), "Vim keys work again after the filter");
}

#[gpui::test]
fn filter_vim_k_at_the_first_row_stays_in_the_list(cx: &mut TestAppContext) {
    let root = fixture("filter-vim-k");
    let (view, mut cx) = open(cx, &root);
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("/");
    cx.simulate_input("a");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));

    cx.simulate_keystrokes("k");
    settle(&view, &mut cx);
    let list_focus = pane(&view, &cx).read_with(&cx, |p, _| p.focus_handle().clone());
    assert!(cx.update(|window, _| list_focus.is_focused(window)), "Vim k at the first row does not leave the list");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));
}

#[gpui::test]
fn filter_narrows_the_focused_column(cx: &mut TestAppContext) {
    let root = fixture("filter-columns");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);

    cx.simulate_keystrokes("/");
    cx.simulate_input("al");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0)]);

    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    let list_focus = pane(&view, &cx).read_with(&cx, |p, _| p.focus_handle().clone());
    assert!(cx.update(|window, _| list_focus.is_focused(window)), "↓ enters the focused column");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));
    cx.simulate_keystrokes("up");
    settle(&view, &mut cx);
    let field = pane(&view, &cx).read_with(&cx, |p, cx| p.filter_focus(cx)).expect("filter field");
    assert!(cx.update(|window, _| field.is_focused(window)), "↑ returns to the column's field");

    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx).len(), 3);
}

#[gpui::test]
fn filter_field_opens_in_the_focused_column(cx: &mut TestAppContext) {
    let root = fixture("filter-field-column");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3 right");
    settle(&view, &mut cx);
    let before0 = cx.debug_bounds("column-0").expect("first column");
    let before1 = cx.debug_bounds("column-1").expect("second column");
    let count_before = pane(&view, &cx).read_with(&cx, |p, _| p.folder_count());
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, _| p.focused_index()), 1, "moved into the second column");

    cx.simulate_keystrokes("/");
    settle(&view, &mut cx);
    let field = cx.debug_bounds("filter-field").expect("the field is in the column");
    let after0 = cx.debug_bounds("column-0").expect("first column");
    let after1 = cx.debug_bounds("column-1").expect("second column");
    assert!(field.left() >= after1.left() && field.right() <= after1.right(), "{field:?} inside {after1:?}");
    assert_eq!(after0, before0, "the column to the left did not move");
    assert_eq!(after0.size.width, before0.size.width, "widths do not change while filtering");
    assert_eq!(after1, before1, "the filtered column does not move or grow");
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, _| p.folder_count()), count_before, "no column opened");
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, _| p.focused_index()), 1);
}

#[gpui::test]
fn filter_field_opens_above_the_list_rows(cx: &mut TestAppContext) {
    let root = fixture("filter-field-list");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    settle(&view, &mut cx);
    finish_motion(&view, &mut cx);
    let header = cx.debug_bounds("table-header").expect("header");
    let field = cx.debug_bounds("filter-field").expect("field");
    let row = cx.debug_bounds("row-alpha").expect("first row");
    assert!(field.top() >= header.bottom(), "{field:?} is below the {header:?}");
    assert!(field.bottom() <= row.top(), "{field:?} is above the {row:?}");
}

#[gpui::test]
fn filter_vim_letters_stay_in_the_column_field(cx: &mut TestAppContext) {
    let root = fixture("filter-vim-column-field");
    let (view, mut cx) = open(cx, &root);
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("cmd-3 right");
    settle(&view, &mut cx);
    let before = (dir(&view, &cx), pane(&view, &cx).read_with(&cx, |p, _| p.focused_index()));
    cx.simulate_keystrokes("/");
    cx.simulate_keystrokes("h l -");
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.filter_query(cx)).as_deref(), Some("hl-"));
    assert_eq!((dir(&view, &cx), pane(&view, &cx).read_with(&cx, |p, _| p.focused_index())), before);
    assert!(rows(&view, &cx).is_empty(), "no Vim motion or filter match ran");
}

#[gpui::test]
fn filter_field_takes_space_slash_and_list_keys_as_text(cx: &mut TestAppContext) {
    let root = fixture("filter-field-keys");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_keystrokes("a space /");
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.filter_query(cx)).as_deref(), Some("a /"));
    cx.simulate_keystrokes("cmd-backspace");
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |p, cx| p.filter_query(cx)).as_deref(),
        Some(""),
        "Cmd-Backspace deletes to the start of the field"
    );
    assert!(root.join("notes.txt").exists(), "Cmd-Backspace did not trash a row from the field");
}

#[gpui::test]
fn click_in_a_scrolled_filter_field_lands_on_the_visible_text(cx: &mut TestAppContext) {
    let root = fixture("filter-scrolled-click");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("/");
    // Far wider than the column, so the field scrolls to keep the caret at the end.
    let long = "abcdefghij".repeat(12);
    cx.simulate_input(&long);
    finish_motion(&view, &mut cx);
    let field = cx.debug_bounds("filter-field").expect("field on screen");
    // Just right of the accent `/`: the start of the visible text, not of the query.
    cx.simulate_click(gpui::point(field.left() + px(30.), field.center().y), gpui::Modifiers::default());
    cx.simulate_input("X");
    let query = pane(&view, &cx).read_with(&cx, |p, cx| p.filter_query(cx)).expect("filtering");
    let at = query.find('X').expect("typed");
    assert!(at > 20, "the click landed on the scrolled-away start (X at {at}): {query}");
}

#[gpui::test]
fn filter_closes_when_the_focused_column_changes(cx: &mut TestAppContext) {
    let root = fixture("filter-column-change");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3 right");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("/");
    cx.simulate_input("x");
    settle(&view, &mut cx);
    assert!(pane(&view, &cx).read_with(&cx, |p, _| p.is_filtering()));

    // The field owns Left while it has focus; click the column's list first.
    let focus = pane(&view, &cx).read_with(&cx, |p, _| p.focus_handle().clone());
    cx.update(|window, cx| window.focus(&focus, cx));
    cx.simulate_keystrokes("left");
    settle(&view, &mut cx);
    assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.is_filtering()));
    assert!(cx.debug_bounds("filter-field").is_none(), "the field closed");
    assert_eq!(rows(&view, &cx).len(), 3, "the left column shows all of its rows");
}

#[gpui::test]
fn filter_follows_live_changes(cx: &mut TestAppContext) {
    let root = fixture("filter-live");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("al");
    settle(&view, &mut cx);
    std::fs::write(root.join("alpine.txt"), "").expect("create fixture");
    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        // The folder's watcher polls every 100 ms on the test clock.
        cx.executor().advance_clock(std::time::Duration::from_millis(150));
        cx.run_until_parked();
        if rows(&view, &cx).iter().any(|(name, _)| name == "alpine.txt") {
            break;
        }
    }
    assert_eq!(rows(&view, &cx).iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["alpha", "alpine.txt"]);
    let matches = pane(&view, &cx).read_with(&cx, |p, cx| p.row_matches(cx));
    assert_eq!(matches, [Some(0..2), Some(0..2)], "both rows carry the live match range");
}

#[gpui::test]
fn cmd_f_while_filtering_searches_the_focused_folder_with_the_query(cx: &mut TestAppContext) {
    let root = fixture("filter-to-search");
    std::fs::write(root.join("alpha/needle.txt"), "nothing\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3 right");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("/");
    cx.simulate_input("nee");
    settle(&view, &mut cx);
    assert!(pane(&view, &cx).read_with(&cx, |p, _| p.is_filtering()));

    cx.simulate_keystrokes("cmd-f");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search opens");
    assert_eq!(search.read_with(&cx, |search, cx| search.query_text(cx)), "nee");
    assert_eq!(search.read_with(&cx, |search, _| search.folder().to_path_buf()), root.join("alpha"));
    assert_eq!(search.read_with(&cx, |search, _| search.scope()), crate::search::Scope::Folder);
    let paths = search.read_with(&cx, |search, _| search.result_paths());
    assert!(paths.contains(&root.join("alpha/needle.txt")), "{paths:?}");
    assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.is_filtering()), "the filter was handed over, not left open");

    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert_eq!(rows(&view, &cx).len(), 2, "the focused column shows all of its rows again");
    cx.simulate_keystrokes("n");
    assert_eq!(selected(&view, &cx).as_deref(), Some("needle.txt"), "type-to-select proves the list has focus");
}

#[gpui::test]
fn cmd_f_from_the_list_while_filtering_also_escalates(cx: &mut TestAppContext) {
    let root = fixture("filter-list-to-search");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("a");
    settle(&view, &mut cx);
    let focus = pane(&view, &cx).read_with(&cx, |p, _| p.focus_handle().clone());
    cx.update(|window, cx| window.focus(&focus, cx));

    cx.simulate_keystrokes("cmd-f");
    wait_for_search(&view, &mut cx);
    let query = view.read_with(&cx, |w, cx| w.search.as_ref().expect("search").read(cx).query_text(cx));
    assert_eq!(query, "a");
    assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.is_filtering()));
}

#[gpui::test]
fn filter_footer_click_opens_search(cx: &mut TestAppContext) {
    let root = fixture("filter-footer-click");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("al");
    settle(&view, &mut cx);
    click_selector(&mut cx, "filter-search-footer");
    wait_for_search(&view, &mut cx);
    let query = view.read_with(&cx, |w, cx| w.search.as_ref().expect("search").read(cx).query_text(cx));
    assert_eq!(query, "al");
}

#[gpui::test]
fn filter_with_no_matches_offers_search(cx: &mut TestAppContext) {
    let root = fixture("filter-no-matches");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("zzz");
    settle(&view, &mut cx);
    finish_motion(&view, &mut cx);
    assert!(cx.debug_bounds("filter-no-matches").is_some(), "D replaces the list");
    assert!(cx.debug_bounds("filter-search-footer").is_none(), "there is no footer in D");

    click_selector(&mut cx, "filter-search-subfolders");
    wait_for_search(&view, &mut cx);
    let query = view.read_with(&cx, |w, cx| w.search.as_ref().expect("search").read(cx).query_text(cx));
    assert_eq!(query, "zzz");
    assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.is_filtering()));
}

#[gpui::test]
fn filter_no_match_note_follows_hidden_files(cx: &mut TestAppContext) {
    let root = fixture("filter-no-matches-hidden");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("zzz");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("filter-hidden-note").is_some(), "hidden files are off");
    cx.simulate_keystrokes("cmd-shift-.");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("filter-hidden-note").is_some(), "the way out is still named");
    assert!(cx.debug_bounds("filter-no-matches").is_some());
}

#[gpui::test]
fn filter_footer_hides_for_an_empty_query(cx: &mut TestAppContext) {
    let root = fixture("filter-footer-empty");
    let (_view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    settle(&_view, &mut cx);
    assert!(cx.debug_bounds("filter-field").is_some(), "the field is open");
    assert!(cx.debug_bounds("filter-search-footer").is_none(), "nothing to carry deeper");
}

#[gpui::test]
fn sorting_keeps_folders_first_and_the_selection(cx: &mut TestAppContext) {
    let root = fixture("sort");
    std::fs::write(root.join("big.bin"), vec![0u8; 5000]).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down down");
    let picked = selected(&view, &cx);
    pane(&view, &cx).update(&mut cx, |p, cx| p.set_sort(crow_fs::Sort::default().toggled(crow_fs::SortKey::Size), cx));
    settle(&view, &mut cx);
    assert_eq!(names(&view, &cx), ["alpha", "beta", "big.bin", "notes.txt"], "largest file first, folders on top");
    assert_eq!(selected(&view, &cx), picked, "the selection follows the item, not the row");
}

/// Folder sizes by name: `zz` is the biggest, `aa` the smallest, the rest in between.
struct NamedSizer;

impl crate::folder_sizes::Sizer for NamedSizer {
    fn measure(&self, path: &Path, _: &crow_fs::sizes::Cancel) -> Option<crow_fs::sizes::Measured> {
        let bytes = match path.file_name().and_then(|name| name.to_str()) {
            Some("zz" | "f03") => 9_000_000,
            Some("aa" | "f00") => 20,
            _ => 5_000,
        };
        Some(crow_fs::sizes::Measured { bytes, ..Default::default() })
    }
}

fn measure_visible_folders(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) {
    // One draw reports the visible rows, the queued measure runs, the next draw sees it.
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    cx.update(|_, cx| {
        let service = cx.global::<crate::folder_sizes::SizeService>().0.clone();
        service.update(cx, |service, cx| service.measure_now(cx));
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    settle(view, cx);
}

fn size_sorted_fixture(name: &str) -> TestRoot {
    let root = TestRoot::new(name);
    let d = root.join("d");
    for dir in ["aa", "zz", "mm"] {
        std::fs::create_dir_all(d.join(dir)).expect("create fixture");
        std::fs::write(d.join(dir).join("x"), "x").expect("create fixture");
    }
    std::fs::write(d.join("file.txt"), "x").expect("create fixture");
    for dir in ["aa", "zz"] {
        std::fs::create_dir_all(root.join(dir)).expect("create fixture");
    }
    root
}

/// A window whose size service runs `NamedSizer` and measures on demand.
fn open_with_sizes(
    cx: &mut TestAppContext,
    dir: &Path,
    width: f32,
    height: f32,
) -> (Entity<CrowWindow>, VisualTestContext) {
    let bounds = Bounds::new(point(px(0.), px(0.)), size(px(width), px(height)));
    let options = WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() };
    open_with_before(cx, dir, options, |cx| {
        crate::folder_sizes::init_for_tests(cx, std::sync::Arc::new(NamedSizer));
        cx.global_mut::<Ui>().settings.folder_sizes = crow_core::FolderSizesMode::Visible;
    })
}

/// A window opened on a folder whose sizes are already cached, sorted by size, paints
/// the sizes and the final order at once: nothing is measured, nothing reorders.
#[gpui::test]
fn a_cached_folder_sorted_by_size_paints_sizes_and_order_on_the_first_frame(cx: &mut TestAppContext) {
    let root = TestRoot::new("cached-sizes-first-frame");
    let sizes = [("aa", 1_000u64), ("mm", 2_000_000), ("zz", 3_000_000_000)];
    for (dir, _) in sizes {
        std::fs::create_dir_all(root.join(dir)).expect("create fixture");
    }
    let seeded = root.to_path_buf();
    let bounds = Bounds::new(point(px(0.), px(0.)), size(px(900.), px(700.)));
    let options = WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() };
    let (view, mut cx) = open_with_before(cx, &seeded, options, |cx| {
        crate::folder_sizes::init_for_tests(cx, std::sync::Arc::new(NamedSizer));
        cx.global_mut::<Ui>().settings.folder_sizes = crow_core::FolderSizesMode::Visible;
        let service = cx.global::<crate::folder_sizes::SizeService>().0.clone();
        service.update(cx, |service, _| {
            for (dir, bytes) in sizes {
                service.seed_for_tests(&seeded.join(dir), bytes);
            }
        });
    });
    let size_sort = crow_fs::Sort::default().toggled(crow_fs::SortKey::Size);
    pane(&view, &cx).update(&mut cx, |p, cx| p.set_sort(size_sort, cx));
    settle(&view, &mut cx);
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    assert_eq!(names(&view, &cx), ["zz", "mm", "aa"], "the cached sizes ordered the list");
    let label = |cx: &mut VisualTestContext, name: &str| {
        let selector = format!("row-{name}");
        cx.update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec())
            .into_iter()
            .find(|element| element.selector.as_deref() == Some(selector.as_str()))
            .and_then(|element| element.label)
            .unwrap_or_default()
    };
    assert!(label(&mut cx, "zz").contains("3.0 GB"), "{}", label(&mut cx, "zz"));
    let pending = cx.update(|_, cx| {
        let service = cx.global::<crate::folder_sizes::SizeService>().0.clone();
        service.read(cx).visible_and_live_requests().1
    });
    assert_eq!(pending, 0, "nothing was measured: the cache was fresh");
}

/// While sizes are still coming in the bottom bar says so, but only once the wait
/// passes 300 ms, and it goes away when every visible folder has its size.
#[gpui::test]
fn the_bottom_bar_shows_sizing_progress_after_a_short_wait(cx: &mut TestAppContext) {
    let root = fixture("sizing-progress");
    let (view, mut cx) = open_with_sizes(cx, &root, 900., 700.);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert_eq!(bar_state(&view, &mut cx).sizing, None, "a fast fill never flashes the line");
    cx.executor().advance_clock(Duration::from_millis(350));
    cx.run_until_parked();
    assert_eq!(bar_state(&view, &mut cx).sizing, Some((0, 2)), "two folders wait");
    cx.update(|_, cx| {
        let service = cx.global::<crate::folder_sizes::SizeService>().0.clone();
        service.update(cx, |service, cx| service.measure_now(cx));
    });
    cx.run_until_parked();
    assert_eq!(bar_state(&view, &mut cx).sizing, None, "everything is in");
}

/// Rows inside an expanded folder sort like the rows above them, by size too.
#[gpui::test]
fn expanded_subfolders_follow_the_size_sort(cx: &mut TestAppContext) {
    let root = size_sorted_fixture("sort-subfolders");
    let d = root.join("d");
    let (view, mut cx) = open_with_sizes(cx, &root, 900., 700.);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.test_folder());
    folder.update(&mut cx, |folder, cx| folder.expand(d.clone(), cx));
    settle(&view, &mut cx);
    let size = crow_fs::Sort::default().toggled(crow_fs::SortKey::Size);
    pane(&view, &cx).update(&mut cx, |p, cx| p.set_sort(size, cx));
    settle(&view, &mut cx);
    measure_visible_folders(&view, &mut cx);
    let all = names(&view, &cx);
    let inside: Vec<&str> =
        all.iter().skip_while(|n| *n != "d").skip(1).take_while(|n| *n != "file.txt").map(String::as_str).collect();
    assert_eq!(inside, ["zz", "mm", "aa"], "{all:?}");
    // A folder opened after the sizes are known is sorted by them as soon as it lists.
    folder.update(&mut cx, |folder, cx| folder.collapse(&d, cx));
    settle(&view, &mut cx);
    folder.update(&mut cx, |folder, cx| folder.expand(d.clone(), cx));
    settle(&view, &mut cx);
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    let again = names(&view, &cx);
    let inside: Vec<&str> =
        again.iter().skip_while(|n| *n != "d").skip(1).take_while(|n| *n != "file.txt").map(String::as_str).collect();
    assert_eq!(inside, ["zz", "mm", "aa"], "{again:?}");
}

/// A folder opened two levels down is sorted by the sizes already known too.
#[gpui::test]
fn a_folder_opened_two_levels_down_follows_the_size_sort(cx: &mut TestAppContext) {
    let root = TestRoot::new("sort-two-levels");
    let e = root.join("d").join("e");
    for dir in ["aa", "zz", "mm"] {
        std::fs::create_dir_all(e.join(dir)).expect("create fixture");
    }
    std::fs::write(e.join("file.txt"), "x").expect("create fixture");
    let (view, mut cx) = open_with_sizes(cx, &root, 900., 700.);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.test_folder());
    folder.update(&mut cx, |folder, cx| folder.expand(root.join("d"), cx));
    settle(&view, &mut cx);
    folder.update(&mut cx, |folder, cx| folder.expand(e.clone(), cx));
    settle(&view, &mut cx);
    let size = crow_fs::Sort::default().toggled(crow_fs::SortKey::Size);
    pane(&view, &cx).update(&mut cx, |p, cx| p.set_sort(size, cx));
    settle(&view, &mut cx);
    measure_visible_folders(&view, &mut cx);
    let inside = |all: &[String]| -> Vec<String> {
        all.iter().skip_while(|n| *n != "e").skip(1).take_while(|n| *n != "file.txt").cloned().collect()
    };
    assert_eq!(inside(&names(&view, &cx)), ["zz", "mm", "aa"]);
    folder.update(&mut cx, |folder, cx| folder.collapse(&e, cx));
    settle(&view, &mut cx);
    folder.update(&mut cx, |folder, cx| folder.expand(e.clone(), cx));
    settle(&view, &mut cx);
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    let again = names(&view, &cx);
    assert_eq!(inside(&again), ["zz", "mm", "aa"], "{again:?}");
}

/// An open subfolder re-sorting as its sizes arrive does not scroll the list to the cursor.
#[gpui::test]
fn an_open_subfolder_resorting_does_not_scroll_the_view(cx: &mut TestAppContext) {
    let root = TestRoot::new("sort-sub-no-scroll");
    let d = root.join("a-dir");
    for dir in ["aa", "mm", "zz"] {
        std::fs::create_dir_all(d.join(dir)).expect("create fixture");
    }
    for i in 0..40 {
        std::fs::write(root.join(format!("f{i:02}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open_with_sizes(cx, &root, 900., 400.);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.test_folder());
    let size = crow_fs::Sort::default().toggled(crow_fs::SortKey::Size);
    pane(&view, &cx).update(&mut cx, |p, cx| p.set_sort(size, cx));
    settle(&view, &mut cx);
    folder.update(&mut cx, |folder, cx| folder.expand(d.clone(), cx));
    settle(&view, &mut cx);
    // Select a file far below the open folder, then scroll back to the top so the
    // open folder's rows are on screen and the cursor is not.
    cx.simulate_keystrokes(&["down"; 30].join(" "));
    let picked = selected(&view, &cx);
    let offset = |cx: &VisualTestContext| {
        folder.read_with(cx, |folder, _| f32::from(folder.scroll().0.borrow().base_handle.offset().y))
    };
    folder.update(&mut cx, |folder, _| {
        folder.scroll().0.borrow().base_handle.set_offset(point(px(0.), px(0.)));
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let scrolled = offset(&cx);
    assert_eq!(scrolled, 0.);
    measure_visible_folders(&view, &mut cx);
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    let rows = names(&view, &cx);
    let inside: Vec<&str> = rows.iter().skip_while(|n| *n != "a-dir").skip(1).take(3).map(String::as_str).collect();
    assert_eq!(inside, ["zz", "mm", "aa"], "the open folder re-sorted: {rows:?}");
    assert_eq!(selected(&view, &cx), picked);
    assert_eq!(offset(&cx), scrolled, "the view does not scroll");
}

/// Sizes arriving re-sort the list without moving the selection or the view.
#[gpui::test]
fn sizes_arriving_resort_and_keep_selection_and_view(cx: &mut TestAppContext) {
    let root = TestRoot::new("sort-sizes-arrive");
    for i in 0..40 {
        std::fs::create_dir_all(root.join(format!("f{i:02}"))).expect("create fixture");
    }
    std::fs::create_dir_all(root.join("zz")).expect("create fixture");
    let (view, mut cx) = open_with_sizes(cx, &root, 900., 400.);
    let size = crow_fs::Sort::default().toggled(crow_fs::SortKey::Size);
    pane(&view, &cx).update(&mut cx, |p, cx| p.set_sort(size, cx));
    settle(&view, &mut cx);
    let before = names(&view, &cx);
    assert_eq!(before.first().map(String::as_str), Some("f00"), "unmeasured folders stay in name order: {before:?}");
    // Select a row, scroll past it.
    cx.simulate_keystrokes("down down down");
    let picked = selected(&view, &cx);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.test_folder());
    let offset = |cx: &VisualTestContext| {
        folder.read_with(cx, |folder, _| f32::from(folder.scroll().0.borrow().base_handle.offset().y))
    };
    folder.update(&mut cx, |folder, _| {
        folder.scroll().0.borrow().base_handle.set_offset(point(px(0.), px(-48.)));
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let scrolled = offset(&cx);
    assert_eq!(scrolled, -48., "the list is scrolled two rows");
    measure_visible_folders(&view, &mut cx);
    let after = names(&view, &cx);
    assert_ne!(before, after, "the rows re-sorted");
    assert_eq!(selected(&view, &cx), picked, "the selected item stays selected and is the cursor");
    assert_eq!(offset(&cx), scrolled, "the view does not scroll");
}

#[gpui::test]
fn sorting_while_a_folder_loads_keeps_its_listing(cx: &mut TestAppContext) {
    let root = fixture("sort-while-loading");
    let (view, mut cx) = open(cx, &root);
    // Enter alpha: its new Folder starts loading with no rows yet.
    view.update(&mut cx, |window, cx| {
        let dir = window.pane().read(cx).current_dir(cx).join("alpha");
        window.pane().update(cx, |pane, cx| pane.navigate(dir, cx));
    });
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.test_folder());
    assert!(folder.read_with(&cx, |folder, _| folder.is_loading()), "the new folder is still loading");
    assert!(names(&view, &cx).is_empty(), "no rows before the load");
    // Hold the re-sort in flight until after the load has landed. Before the fix,
    // the sort applied the empty listing captured before the load and wiped it.
    folder.update(&mut cx, |folder, _| folder.set_sort_delay(Duration::from_millis(100)));
    pane(&view, &cx)
        .update(&mut cx, |pane, cx| pane.set_sort(crow_fs::Sort::default().toggled(crow_fs::SortKey::Size), cx));
    settle(&view, &mut cx);
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(names(&view, &cx), ["inner"], "the load that finished during the sort survives");
}

/// H4 #9: a re-sort computed from an old listing must not overwrite a newer one.
/// The guard re-sorts the listing that replaced it instead of applying its result.
#[gpui::test]
fn a_stale_resort_keeps_a_newer_listing(cx: &mut TestAppContext) {
    let root = fixture("stale-resort");
    std::fs::write(root.join(".hidden"), "x").expect("write hidden");
    let (view, mut cx) = open(cx, &root);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.test_folder());
    folder.update(&mut cx, |folder, _| folder.set_sort_delay(Duration::from_millis(100)));
    // A sort on the loaded folder captures the listing with hidden files.
    pane(&view, &cx)
        .update(&mut cx, |pane, cx| pane.set_sort(crow_fs::Sort::default().toggled(crow_fs::SortKey::Size), cx));
    // Hiding files loads a listing without them while the sort is in flight.
    folder.update(&mut cx, |folder, cx| folder.set_show_hidden(false, cx));
    settle(&view, &mut cx);
    folder.update(&mut cx, |folder, _| folder.set_sort_delay(Duration::ZERO));
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    let names = names(&view, &cx);
    assert!(!names.contains(&".hidden".to_owned()), "the newer listing survives: {names:?}");
}

#[gpui::test]
fn exclude_config_reloads_live_and_keeps_the_last_good_rules(cx: &mut TestAppContext) {
    let root = fixture("exclude-reload");
    let (view, mut cx) = open(cx, &root);
    let names = |cx: &VisualTestContext| cx.read(|cx| cx.global::<Ui>().exclude.set(crow_core::SetName::Dev).names);
    assert!(names(&cx).contains(&"node_modules".to_owned()));

    write_config(&view, &mut cx, "exclude.toml", "[dev]\nnames = [\"only_this\"]\n");
    assert_eq!(names(&cx), vec!["only_this".to_owned()]);

    write_config(&view, &mut cx, "exclude.toml", "this is not toml");
    assert_eq!(names(&cx), vec!["only_this".to_owned()], "a broken file keeps the last good rules");
    let error = cx.read(|cx| cx.global::<Ui>().config_error().map(|e| e.to_string()).unwrap_or_default());
    assert!(error.contains("exclude.toml"), "{error}");
}

#[gpui::test]
fn clicking_the_scrim_closes_every_overlay(cx: &mut TestAppContext) {
    let root = fixture("scrim");
    let (view, mut cx) = open(cx, &root);
    let _themes = theme_index(&mut cx);
    let start_theme = cx.read(|cx| cx.global::<Ui>().theme.name.clone());
    let pane_focus = view.read_with(&cx, |w, cx| w.pane().read(cx).focus_handle().clone());
    let click_scrim = |cx: &mut VisualTestContext| {
        let bounds = cx.debug_bounds("sheet-scrim").expect("the scrim is laid out");
        cx.simulate_click(gpui::point(bounds.origin.x + px(10.), bounds.bottom() - px(10.)), Default::default());
        settle(&view, cx);
    };
    let focused = |cx: &mut VisualTestContext| cx.update(|window, _| pane_focus.is_focused(window));

    cx.simulate_keystrokes("cmd-shift-g");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.palette.is_some()), "Go to Folder (the palette) is open");
    click_scrim(&mut cx);
    assert!(view.read_with(&cx, |w, _| w.palette.is_none()), "a scrim click closes it like Escape");
    assert!(focused(&mut cx), "focus goes back to the pane");
    assert!(root.join("notes.txt").exists());

    cx.simulate_keystrokes("down down cmd-alt-backspace");
    settle(&view, &mut cx);
    assert!(sheet_open(&view, &cx), "the delete sheet is open");
    click_scrim(&mut cx);
    assert!(!sheet_open(&view, &cx), "a scrim click cancels it");
    assert!(root.join("notes.txt").exists(), "cancel runs nothing");
    assert!(focused(&mut cx));

    cx.simulate_keystrokes("cmd-alt-t");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down");
    assert!(view.read_with(&cx, |w, _| w.picker.is_some()), "the theme picker is open");
    assert_ne!(cx.read(|cx| cx.global::<Ui>().theme.name.clone()), start_theme, "a theme is previewed");
    click_scrim(&mut cx);
    cx.run_until_parked();
    assert!(view.read_with(&cx, |w, _| w.picker.is_none()));
    assert_eq!(cx.read(|cx| cx.global::<Ui>().theme.name.clone()), start_theme, "the preview is reverted");
    assert!(focused(&mut cx));

    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.palette.is_some()), "the palette is open");
    click_scrim(&mut cx);
    assert!(view.read_with(&cx, |w, _| w.palette.is_none()));
    assert!(focused(&mut cx));
}

#[gpui::test]
fn clicking_inside_a_sheet_keeps_it_open(cx: &mut TestAppContext) {
    let root = fixture("sheet-inside");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down down cmd-alt-backspace");
    settle(&view, &mut cx);
    assert!(sheet_open(&view, &cx));
    let panel = cx.debug_bounds("sheet-panel").expect("the panel is laid out");
    cx.simulate_click(panel.center(), Default::default());
    settle(&view, &mut cx);
    assert!(sheet_open(&view, &cx), "a click inside does not dismiss");
    let cancel = cx.debug_bounds("sheet-cancel").expect("the Cancel button is laid out");
    cx.simulate_click(cancel.center(), Default::default());
    settle(&view, &mut cx);
    assert!(!sheet_open(&view, &cx), "a button inside still runs its own click");
    assert!(root.join("notes.txt").exists());
}

#[gpui::test]
fn go_to_folder_opens_the_palette_on_this_folder(cx: &mut TestAppContext) {
    let root = fixture("goto");
    let (view, mut cx) = open(cx, &root);
    let typed = |cx: &VisualTestContext| {
        view.read_with(cx, |w, cx| w.palette.as_ref().map(|p| p.input.read(cx).text().to_owned()))
    };

    cx.simulate_keystrokes("cmd-shift-g");
    settle(&view, &mut cx);
    assert_eq!(typed(&cx), Some(format!("{}/", root.display())), "starts on this folder's path");
    cx.simulate_input("al");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    assert!(typed(&cx).is_some_and(|t| t.ends_with("/alpha/")), "Tab completes a folder: {:?}", typed(&cx));
    cx.simulate_input("inner");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha/inner"));
    assert!(typed(&cx).is_none(), "Return closes the palette");

    cx.simulate_keystrokes("cmd-shift-g cmd-a");
    cx.simulate_input(&root.join("notes.txt").display().to_string());
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "a file opens its folder…");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "…with the file selected");

    cx.simulate_keystrokes("cmd-shift-g cmd-a");
    cx.simulate_input(&root.join("nothing-here").display().to_string());
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(typed(&cx).is_some(), "a missing path keeps the palette open");
    cx.simulate_keystrokes("escape");
    assert!(typed(&cx).is_none(), "Escape closes it");
    assert_eq!(dir(&view, &cx), root, "…without going anywhere");
}

/// The bar's path field while ⌘L edits it.
fn path_edit_text(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> Option<String> {
    view.read_with(cx, |w, cx| w.path_edit.as_ref().map(|edit| edit.input.read(cx).text().to_owned()))
}

fn path_edit_completion(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> Option<String> {
    view.read_with(cx, |w, cx| {
        w.path_edit.as_ref().and_then(|edit| edit.input.read(cx).completion_visible().map(str::to_owned))
    })
}

fn double_click(cx: &mut VisualTestContext, at: gpui::Point<gpui::Pixels>) {
    cx.simulate_event(gpui::MouseDownEvent {
        position: at,
        modifiers: Default::default(),
        button: gpui::MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_event(gpui::MouseUpEvent {
        position: at,
        modifiers: Default::default(),
        button: gpui::MouseButton::Left,
        click_count: 2,
    });
}

#[gpui::test]
fn path_edit_and_save_search_abbreviate_against_the_ui_home(cx: &mut TestAppContext) {
    let root = fixture("ui-home");
    let (view, mut cx) = open(cx, &root);
    let home = root.parent().expect("fixture parent").to_path_buf();
    assert_ne!(std::env::var_os("HOME").map(PathBuf::from), Some(home.clone()), "the env HOME is a different folder");
    cx.update(|_, cx| cx.global_mut::<Ui>().home = home.clone());
    let name = root.file_name().expect("fixture name").to_string_lossy().into_owned();

    cx.simulate_keystrokes("cmd-l");
    settle(&view, &mut cx);
    assert_eq!(path_edit_text(&view, &cx), Some(format!("~/{name}/alpha")), "Cmd-L abbreviates against Ui.home");
    cx.simulate_keystrokes("escape");

    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let window = cx.update(|_, cx| cx.windows()[0]);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |this, cx| this.save_search(&SaveSearch, window, cx));
    })
    .expect("open the save form");
    let shown = view.read_with(&cx, |w, cx| match &w.sheet {
        Some(Sheet::SavedQuery(form)) => form.root.read(cx).text().to_owned(),
        _ => String::new(),
    });
    assert_eq!(shown, format!("~/{name}"), "the Save Search folder abbreviates against Ui.home");
}

#[gpui::test]
fn path_bar_edits_the_path_with_cmd_l(cx: &mut TestAppContext) {
    let root = fixture("path-edit");
    let (view, mut cx) = open(cx, &root);
    let slot_height = cx.debug_bounds("bar-path").expect("path slot").size.height;

    cx.simulate_keystrokes("cmd-l");
    settle(&view, &mut cx);
    assert_eq!(
        path_edit_text(&view, &cx),
        Some(root.join("alpha").display().to_string()),
        "the cursor's path, all selected"
    );
    assert_eq!(cx.debug_bounds("path-bar").expect("bar").size.height, px(38.), "the bar keeps its height");
    assert_eq!(
        cx.debug_bounds("bar-path").expect("path slot").size.height,
        slot_height,
        "the path slot keeps its height"
    );
    assert_eq!(cx.debug_bounds("bar-path-field").expect("field").size.height, px(22.), "the field fits inside it");
    let state = bar_state(&view, &mut cx);
    assert_eq!(hint_labels(&state), ["go", "complete", "cancel"]);
    assert_eq!(hint_keys(&state), ["↩", "⇥", "esc"]);

    // Typing replaces the selection; Tab completes from disk like ⌘K.
    cx.simulate_input(&format!("{}/al", root.display()));
    settle(&view, &mut cx);
    // The muted completion preview: the suffix Tab would apply, hidden mid-text.
    assert_eq!(path_edit_completion(&view, &cx).as_deref(), Some("pha/"));
    cx.simulate_keystrokes("left");
    settle(&view, &mut cx);
    assert_eq!(path_edit_completion(&view, &cx), None, "a mid-text caret shows no suffix");
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    assert_eq!(path_edit_completion(&view, &cx).as_deref(), Some("pha/"));
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    assert_eq!(path_edit_text(&view, &cx), Some(format!("{}/alpha/", root.display())));
    assert_eq!(path_edit_completion(&view, &cx).as_deref(), Some("inner/"), "the preview moves to the next level");

    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
    assert_eq!(path_edit_text(&view, &cx), None, "Return closes the field");
}

#[gpui::test]
fn path_completion_draws_control_characters_without_panicking(cx: &mut TestAppContext) {
    let root = fixture("control-in-suffix");
    for (parent, name) in [("lf", "a\nb"), ("cr", "a\rb")] {
        std::fs::create_dir_all(root.join(parent).join(name)).unwrap();
    }
    let (view, mut cx) = open(cx, &root);
    for (parent, name) in [("lf", "a\nb"), ("cr", "a\rb")] {
        let path = root.join(parent);
        cx.simulate_keystrokes("cmd-l cmd-a");
        cx.simulate_input(&format!("{}/a", path.display()));
        settle(&view, &mut cx);
        assert_eq!(path_edit_completion(&view, &cx), Some(format!("{}/", &name[1..])));
        cx.simulate_keystrokes("tab");
        settle(&view, &mut cx);
        assert_eq!(path_edit_text(&view, &cx), Some(format!("{}/", path.join(name).display())));
        cx.simulate_keystrokes("escape");
    }
}

#[gpui::test]
fn text_input_normalizes_inverted_utf16_queries(cx: &mut TestAppContext) {
    use gpui::EntityInputHandler;

    let root = fixture("utf16-ranges");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-l");
    let field = view.read_with(&cx, |w, _| w.path_edit.as_ref().unwrap().input.clone());
    cx.update(|window, cx| {
        field.update(cx, |input, cx| {
            let inverted = std::ops::Range { start: 4, end: 1 };
            input.set_text("Aé🙂z", window, cx);
            let mut actual = None;
            assert_eq!(input.text_for_range(inverted.clone(), &mut actual, window, cx).as_deref(), Some("é🙂"));
            assert_eq!(actual, Some(1..4));
            input.replace_text_in_range(Some(inverted.clone()), "x", window, cx);
            assert_eq!(input.text(), "Axz");
            input.set_text("Aé🙂z", window, cx);
            let marked_selection = std::ops::Range { start: 8, end: 0 };
            input.replace_and_mark_text_in_range(Some(inverted), "é", Some(marked_selection), window, cx);
            assert_eq!(input.text(), "Aéz");
            assert_eq!(input.selected_text_range(false, window, cx).unwrap().range, 1..2);
        });
    });
}

#[gpui::test]
fn text_input_snaps_byte_selections_to_character_boundaries(cx: &mut TestAppContext) {
    let root = fixture("utf8-boundary");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-l");
    let field = view.read_with(&cx, |w, _| w.path_edit.as_ref().unwrap().input.clone());
    cx.update(|window, cx| {
        field.update(cx, |input, cx| {
            input.set_text("Aé🙂z", window, cx);
            input.select_range(2..5, window, cx);
        });
    });
    cx.simulate_keystrokes("cmd-c cmd-x alt-right");
    assert_eq!(path_edit_text(&view, &cx).as_deref(), Some("A🙂z"));
}

#[gpui::test]
fn palette_rejects_the_first_a_listing_after_a_b_a(cx: &mut TestAppContext) {
    use crate::window::palette_view::PaletteDir;

    let root = fixture("palette-generation");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-shift-g");
    let a = root.join("alpha");
    let b = root.join("beta");
    cx.update(|window, cx| {
        view.update(cx, |w, cx| {
            let input = w.palette.as_ref().unwrap().input.clone();
            let query_a = format!("{}/", a.display());
            let query_b = format!("{}/", b.display());
            let mut generations = Vec::new();
            for query in [&query_a, &query_b, &query_a] {
                input.update(cx, |input, cx| input.set_text(query.to_owned(), window, cx));
                w.refresh_palette(query, cx);
                generations.push(w.palette.as_ref().unwrap().path_generation());
            }
            let listing = |name: &str| PaletteDir {
                folders: vec![crate::palette::PathEntry::new(a.join(name), name.to_owned(), false)],
                files: Vec::new(),
                missing: false,
            };
            w.apply_path_listing(a.clone(), generations[2], listing("current"), cx);
            w.apply_path_listing(a.clone(), generations[0], listing("stale"), cx);
            assert!(w.palette.as_ref().unwrap().listing.items.iter().any(|item| {
                matches!(item, crate::palette::Item::Folder { path, .. } if *path == a.join("current"))
            }));
        });
    });
}

#[gpui::test]
fn bottom_bar_measures_multiline_status_text(cx: &mut TestAppContext) {
    let root = fixture("multiline-status");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| {
        cx.global_mut::<Operations>().message = Some(("operation finished\nwith details".into(), false));
        view.update(cx, |_, cx| cx.notify());
    });
    settle(&view, &mut cx);
    assert!(matches!(bar_state(&view, &mut cx).primary, Primary::Message(_)));
}

#[gpui::test]
fn path_bar_return_reveals_files_and_refuses_missing_paths(cx: &mut TestAppContext) {
    let root = fixture("path-edit-return");
    let (view, mut cx) = open(cx, &root);

    cx.simulate_keystrokes("cmd-l");
    cx.simulate_input(&root.join("alpha").display().to_string());
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"), "Return goes to a folder");

    cx.simulate_keystrokes("cmd-l");
    cx.simulate_input(&root.join("notes.txt").display().to_string());
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "a file opens its folder");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "with the file selected");

    // The bar shows the cursor's path, so the field starts on the file.
    cx.simulate_keystrokes("cmd-l");
    settle(&view, &mut cx);
    assert_eq!(
        path_edit_text(&view, &cx),
        Some(root.join("notes.txt").display().to_string()),
        "the field starts on the shown file"
    );

    // A missing path: beep, keep the field, say why in the bar.
    cx.simulate_input(&root.join("nothing-here").display().to_string());
    settle(&view, &mut cx);
    effect_calls(&mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(path_edit_text(&view, &cx).is_some(), "a missing path keeps the field open");
    assert_eq!(dir(&view, &cx), root, "…and goes nowhere");
    let calls = effect_calls(&mut cx);
    assert!(calls.iter().any(|call| matches!(call, crate::effects::Call::Beep)), "the refusal beeps: {calls:?}");
    let state = bar_state(&view, &mut cx);
    let error = state.error.expect("the reason shows in the bar");
    let text = error.text.to_string();
    assert!(text.contains("nothing-here"), "the bar names the path: {text}");

    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert_eq!(path_edit_text(&view, &cx), None, "Escape closes the field");
    assert_eq!(dir(&view, &cx), root, "…without navigating");
    let state = bar_state(&view, &mut cx);
    assert!(state.error.is_none(), "the refusal goes with the field");
}

#[gpui::test]
fn path_edit_starts_on_the_shown_search_result(cx: &mut TestAppContext) {
    let root = fixture("path-edit-search");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let selected = view.read_with(&cx, |w, cx| {
        w.search.as_ref().and_then(|search| search.read(cx).selected_entry()).map(|(path, _)| path)
    });
    assert_eq!(selected, Some(root.join("notes.txt")), "the search selects the name hit");

    cx.simulate_keystrokes("cmd-l");
    settle(&view, &mut cx);
    assert_eq!(
        path_edit_text(&view, &cx),
        Some(root.join("notes.txt").display().to_string()),
        "the field starts on the shown result"
    );
}

#[gpui::test]
fn path_bar_clicks_edit_the_path_and_segments_navigate(cx: &mut TestAppContext) {
    let root = fixture("path-edit-click");
    let (view, mut cx) = open(cx, &root);
    let bar = cx.debug_bounds("bar-path").expect("path slot");
    let empty = gpui::point(bar.right() - px(8.), bar.center().y);

    cx.simulate_click(empty, Default::default());
    settle(&view, &mut cx);
    assert_eq!(
        path_edit_text(&view, &cx),
        Some(root.join("alpha").display().to_string()),
        "a single click on empty space edits the shown path"
    );
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);

    // A click on a segment still navigates and never opens the field.
    let last = bar_state(&view, &mut cx).path.parts.len() - 1;
    let last_selector: &'static str = format!("path-segment-{last}").leak();
    let segment = cx.debug_bounds(last_selector).expect("last segment");
    cx.simulate_click(segment.center(), Default::default());
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"), "the segment navigates");
    assert_eq!(path_edit_text(&view, &cx), None, "a segment is not empty space");

    // The parent segment goes back; the double-click still edits.
    let state = bar_state(&view, &mut cx);
    let parent = state.path.parts.iter().position(|(_, path)| *path == root).expect("the fixture root segment");
    let parent_selector: &'static str = format!("path-segment-{parent}").leak();
    let segment = cx.debug_bounds(parent_selector).expect("root segment");
    cx.simulate_click(segment.center(), Default::default());
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "the parent segment navigates back");
    assert_eq!(path_edit_text(&view, &cx), None);

    let bar = cx.debug_bounds("bar-path").expect("path slot");
    double_click(&mut cx, gpui::point(bar.right() - px(8.), bar.center().y));
    settle(&view, &mut cx);
    assert_eq!(
        path_edit_text(&view, &cx),
        Some(root.display().to_string()),
        "a double-click still edits the shown path"
    );
}

/// Start a drag at `from` and return what the active drag carries.
fn start_drag(cx: &mut VisualTestContext, from: gpui::Point<gpui::Pixels>) -> Option<Vec<(PathBuf, bool)>> {
    cx.simulate_mouse_down(from, gpui::MouseButton::Left, Default::default());
    cx.simulate_mouse_move(from + gpui::point(px(20.), px(0.)), Some(gpui::MouseButton::Left), Default::default());
    cx.update(|_, cx| {
        cx.active_drag_value::<crate::pane::DraggedSelection>().map(|selection| selection.entries.as_slice().to_vec())
    })
}

#[gpui::test]
fn path_bar_segments_drag_the_folder_they_show(cx: &mut TestAppContext) {
    let root = fixture("path-drag");
    let (view, mut cx) = open(cx, &root);
    let state = bar_state(&view, &mut cx);
    let last = state.path.parts.len() - 1;
    assert_eq!(state.path.parts[last].1, root.join("alpha"), "the bar shows the cursor's folder");
    let selector: &'static str = format!("path-segment-{last}").leak();
    let from = cx.debug_bounds(selector).expect("last segment").center();

    assert_eq!(
        start_drag(&mut cx, from),
        Some(vec![(root.join("alpha"), true)]),
        "the segment drags the folder it shows, not the text or the selection"
    );
    assert_eq!(dir(&view, &cx), root, "a drag does not also navigate");
    cx.simulate_mouse_up(from + gpui::point(px(20.), px(0.)), gpui::MouseButton::Left, Default::default());
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "the click after the drag does not navigate");
}

#[gpui::test]
fn path_bar_field_has_no_drag(cx: &mut TestAppContext) {
    let root = fixture("path-drag-field");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-l");
    settle(&view, &mut cx);
    let from = cx.debug_bounds("bar-path-field").expect("path field").center();
    assert_eq!(start_drag(&mut cx, from), None, "the path field has no file drag");
    cx.simulate_mouse_up(from + gpui::point(px(20.), px(0.)), gpui::MouseButton::Left, Default::default());
}

#[gpui::test]
fn folded_path_segment_drags_the_deepest_folder(cx: &mut TestAppContext) {
    let root = fixture("path-drag-folded");
    let (view, mut cx) = open(cx, &root);
    for width in (380..=1200).rev().step_by(20) {
        cx.simulate_resize(gpui::size(px(width as f32), px(500.)));
        cx.run_until_parked();
        if bar_state(&view, &mut cx).path.hidden.is_some() {
            break;
        }
    }
    let state = bar_state(&view, &mut cx);
    let hidden = state.path.hidden.clone().expect("the path folds");
    let deepest = state.path.parts[hidden.end - 1].1.clone();
    let from = cx.debug_bounds("path-folded").expect("the … is drawn").center();
    assert_eq!(start_drag(&mut cx, from), Some(vec![(deepest, true)]), "the … drags the deepest folder it stands for");
    cx.simulate_mouse_up(from + gpui::point(px(20.), px(0.)), gpui::MouseButton::Left, Default::default());
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "the drag does not navigate");
}

#[gpui::test]
fn path_bar_hover_offers_the_edit_affordance(cx: &mut TestAppContext) {
    let root = fixture("path-edit-affordance");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    let bar = cx.debug_bounds("bar-path").expect("path slot");
    let pencil = cx.debug_bounds("path-edit").expect("the pencil is laid out");
    assert_eq!(pencil.size, gpui::size(px(20.), px(20.)), "the affordance is a 20 px target");
    assert!(pencil.right() <= bar.right(), "it sits inside the path slot");
    let last = bar_state(&view, &mut cx).path.parts.len() - 1;
    let selector: &'static str = format!("path-segment-{last}").leak();
    let segment = cx.debug_bounds(selector).expect("last segment");
    assert!(pencil.left() >= segment.right(), "it sits at the end of the path, not on a segment");
    assert!(pencil.right() < bar.right() - px(100.), "it sits at the path's end, not the far right");

    // Hovering the empty space keeps it laid out; a click on it edits.
    let empty = gpui::point(bar.right() - px(8.), bar.center().y);
    cx.simulate_mouse_move(empty, None, Default::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("path-edit").expect("still there").size, pencil.size);
    let pencil = cx.debug_bounds("path-edit").expect("pencil").center();
    cx.simulate_click(pencil, Default::default());
    settle(&view, &mut cx);
    assert!(path_edit_text(&view, &cx).is_some(), "the pencil edits the path");
}

#[gpui::test]
fn path_bar_field_clears_the_hover(cx: &mut TestAppContext) {
    let root = fixture("path-hover-field");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    let bar = cx.debug_bounds("bar-path").expect("path slot");
    let empty = gpui::point(bar.right() - px(8.), bar.center().y);
    cx.simulate_mouse_move(empty, None, Default::default());
    cx.run_until_parked();
    assert!(view.read_with(&cx, |w, _| w.path_hovered), "hovering the path sets the pill");
    cx.simulate_click(empty, Default::default());
    settle(&view, &mut cx);
    assert!(path_edit_text(&view, &cx).is_some(), "the click opens the field");
    let counts = gpui::point(bar.right() + px(20.), bar.center().y);
    cx.simulate_mouse_move(counts, None, Default::default());
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(!view.read_with(&cx, |w, _| w.path_hovered), "the pill does not stick after the field closes");
}

#[gpui::test]
fn path_bar_hover_clears_when_the_window_deactivates(cx: &mut TestAppContext) {
    let root = fixture("path-hover-deactivate");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let bar = cx.debug_bounds("bar-path").expect("path slot");
    let empty = gpui::point(bar.right() - px(8.), bar.center().y);
    cx.simulate_mouse_move(empty, None, Default::default());
    cx.run_until_parked();
    assert!(view.read_with(&cx, |w, _| w.path_hovered), "hovering the path sets the pill");
    cx.deactivate_window();
    assert!(!view.read_with(&cx, |w, _| w.path_hovered), "deactivation clears the pill");
}

#[gpui::test]
fn path_bar_edit_affordance_does_not_shift_the_segments(cx: &mut TestAppContext) {
    let root = fixture("path-affordance-layout");
    let (_view, mut cx) = open_sized(cx, &root, 1280., 800.);
    let bar = cx.debug_bounds("bar-path").expect("path slot");
    let first = cx.debug_bounds("path-segment-0").expect("first segment");
    assert_eq!(cx.debug_bounds("path-bar").expect("bottom bar").size.height, px(38.), "the bar keeps its height");
    assert_eq!(first.left(), bar.left() + px(3.), "the first segment sits inside the pill's border and padding");

    cx.simulate_mouse_move(gpui::point(bar.right() - px(8.), bar.center().y), None, Default::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("path-segment-0").expect("first segment"), first, "hover moves nothing");

    cx.simulate_resize(gpui::size(px(640.), px(800.)));
    cx.run_until_parked();
    let bar = cx.debug_bounds("bar-path").expect("path slot");
    assert_eq!(cx.debug_bounds("path-bar").expect("bottom bar").size.height, px(38.), "640 px keeps the bar's height");
    assert_eq!(cx.debug_bounds("path-segment-0").expect("first segment").left(), bar.left() + px(3.));
}

#[gpui::test]
fn path_bar_escape_restores_focus_and_clicking_a_row_cancels(cx: &mut TestAppContext) {
    let root = fixture("path-edit-leave");
    let (view, mut cx) = open(cx, &root);
    // Focus-out listeners only fire for an active window, as in the app.
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();

    cx.simulate_keystrokes("cmd-l");
    settle(&view, &mut cx);
    let input_focus =
        view.read_with(&cx, |w, cx| w.path_edit.as_ref().expect("editing").input.read(cx).focus_handle(cx));
    let focused = cx.update(|window, cx| window.focused(cx));
    assert_eq!(focused, Some(input_focus), "⌘L focuses the field");
    cx.simulate_input(&format!("{}/alpha", root.display()));
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert_eq!(path_edit_text(&view, &cx), None);
    assert_eq!(dir(&view, &cx), root, "Escape does not navigate");
    let focused = cx.update(|window, cx| window.focused(cx));
    let pane_focus = pane(&view, &cx).read_with(&cx, |pane, _| pane.focus_handle().clone());
    assert_eq!(focused, Some(pane_focus), "Escape returns focus to the list");

    cx.simulate_keystrokes("cmd-l");
    settle(&view, &mut cx);
    let row = cx.debug_bounds("row-alpha").expect("alpha row");
    cx.simulate_click(row.center(), Default::default());
    settle(&view, &mut cx);
    let focused = cx.update(|window, cx| window.focused(cx));
    let pane_focus = pane(&view, &cx).read_with(&cx, |pane, _| pane.focus_handle().clone());
    assert_eq!(focused, Some(pane_focus), "the row click focuses the list");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "…and selects the row");
    assert_eq!(path_edit_text(&view, &cx), None, "clicking a row cancels the edit");
}

#[gpui::test]
fn explorer_path_bar_selects_the_path_and_the_chevron_goes(cx: &mut TestAppContext) {
    let root = fixture("path-explorer");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "settings.toml", "path_bar = \"explorer\"\nmotion = \"off\"\n");
    assert_eq!(bar_state(&view, &mut cx).path_bar, crow_core::PathBarMode::Explorer);

    // Explorer keeps the pencil and the blank-area click.
    assert!(cx.debug_bounds("path-edit").is_some(), "the edit affordance stays");
    let bar = cx.debug_bounds("bar-path").expect("path slot");
    cx.simulate_click(gpui::point(bar.right() - px(8.), bar.center().y), Default::default());
    settle(&view, &mut cx);
    assert_eq!(
        path_edit_text(&view, &cx),
        Some(root.join("alpha").display().to_string()),
        "a click edits the shown path"
    );
    cx.simulate_input("x");
    settle(&view, &mut cx);
    assert_eq!(path_edit_text(&view, &cx).as_deref(), Some("x"), "the whole path was selected");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);

    // Cmd-L opens the same field; the Go chevron ran Return's confirmation.
    cx.simulate_keystrokes("cmd-l");
    settle(&view, &mut cx);
    cx.simulate_input(&root.join("alpha").display().to_string());
    settle(&view, &mut cx);
    let go = cx.debug_bounds("path-go").expect("the Go chevron is laid out");
    assert_eq!(go.size, gpui::size(px(20.), px(20.)), "it is a 20 px button inside the field");
    let elements = cx.update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec());
    let go_button = elements.iter().find(|element| element.selector.as_deref() == Some("path-go")).expect("Go button");
    assert_eq!(go_button.role, Some(gpui::Role::Button));
    assert_eq!(go_button.label.as_deref(), Some("Go"), "the chevron has an accessible Go label");
    cx.simulate_click(go.center(), Default::default());
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"), "the chevron goes to the typed folder");
    assert_eq!(path_edit_text(&view, &cx), None, "and closes the field");

    // Return still reveals a file in Explorer mode.
    cx.simulate_keystrokes("cmd-l");
    cx.simulate_input(&root.join("notes.txt").display().to_string());
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "Return goes to a file's folder");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
    assert_eq!(path_edit_text(&view, &cx), None);
}

#[gpui::test]
fn path_bar_mode_reload_while_editing_keeps_the_input(cx: &mut TestAppContext) {
    let root = fixture("path-mode-reload");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-l");
    settle(&view, &mut cx);
    let input_id = view.read_with(&cx, |w, _| w.path_edit.as_ref().map(|edit| edit.input.entity_id()));
    let typed = path_edit_text(&view, &cx);
    assert!(typed.is_some(), "the field is open");
    assert!(cx.debug_bounds("path-go").is_none(), "Crow has no Go chevron");

    write_config(&view, &mut cx, "settings.toml", "path_bar = \"explorer\"\n");
    assert!(path_edit_text(&view, &cx).is_some(), "a live mode reload keeps the field");
    let after_id = view.read_with(&cx, |w, _| w.path_edit.as_ref().map(|edit| edit.input.entity_id()));
    assert_eq!(after_id, input_id, "the same TextInput entity");
    assert_eq!(path_edit_text(&view, &cx), typed, "the typed path survives");
    assert_eq!(bar_state(&view, &mut cx).path_bar, crow_core::PathBarMode::Explorer);
    assert!(cx.debug_bounds("path-go").is_some(), "only the decoration changes");

    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert_eq!(path_edit_text(&view, &cx), None, "Escape still restores the breadcrumb");
    assert!(cx.debug_bounds("path-segment-0").is_some(), "the breadcrumb returns");
    assert!(cx.debug_bounds("path-go").is_none(), "Go belongs to the editor");
    assert_eq!(bar_state(&view, &mut cx).path_bar, crow_core::PathBarMode::Explorer);

    // The reload left a valid editor: Cmd-L and Return still navigate.
    cx.simulate_keystrokes("cmd-l");
    cx.simulate_input(&root.join("alpha").display().to_string());
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
}

#[gpui::test]
fn explorer_path_bar_is_a_title_for_a_virtual_destination(cx: &mut TestAppContext) {
    let root = fixture("path-explorer-virtual");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &saved_sidebar_toml(&root));
    // No PDF in the fixture: the destination has no selected result, so the bar
    // shows its title rather than inventing a filesystem path.
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        &saved_queries_toml(&[("pdfs", "PDFs", &root.display().to_string(), Some("pdf"))]),
    );
    write_config(&view, &mut cx, "settings.toml", "path_bar = \"explorer\"\n");
    cx.simulate_keystrokes("tab down down enter");
    wait_for_pane_search(&view, &mut cx);

    let state = bar_state(&view, &mut cx);
    assert_eq!(state.path_bar, crow_core::PathBarMode::Explorer);
    assert_eq!(state.virtual_path.as_deref(), Some("PDFs"));
    assert!(cx.debug_bounds("saved-path").is_some(), "the title is shown");
    assert!(cx.debug_bounds("path-edit").is_none(), "no false edit affordance");
    assert!(cx.debug_bounds("path-segment-0").is_none(), "no invented filesystem segments");
    let bar = cx.debug_bounds("bar-path").expect("path slot");
    cx.simulate_click(gpui::point(bar.right() - px(8.), bar.center().y), Default::default());
    settle(&view, &mut cx);
    assert_eq!(path_edit_text(&view, &cx), None, "a virtual destination opens no editor");
}

#[gpui::test]
fn path_bar_modes_keep_geometry_at_640_with_a_config_error(cx: &mut TestAppContext) {
    let root = fixture("path-bar-narrow");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    for mode in ["crow", "explorer"] {
        write_config(&view, &mut cx, "settings.toml", &format!("path_bar = \"{mode}\"\n"));
        // Break the file after the mode was accepted: the last good mode stays.
        write_config(&view, &mut cx, "settings.toml", &format!("path_bar = \"{mode}\"\nmotion = \"slow\"\n"));
        assert!(bar_state(&view, &mut cx).error.is_some(), "{mode}: the config error is shown");
        for width in [1280., 640.] {
            cx.simulate_resize(gpui::size(px(width), px(800.)));
            cx.run_until_parked();
            assert_eq!(cx.debug_bounds("path-bar").expect("bar").size.height, px(38.), "{mode} at {width}");
            assert_eq!(cx.debug_bounds("bar-path").expect("slot").size.height, px(32.), "{mode} at {width}");
            assert!(cx.debug_bounds("path-segment-0").is_some(), "{mode} breadcrumb at {width}");
            assert!(cx.debug_bounds("path-edit").is_some(), "{mode} pencil at {width}");
        }

        // The error and the narrow width do not change the editor's slots.
        cx.simulate_keystrokes("cmd-l");
        settle(&view, &mut cx);
        assert_eq!(cx.debug_bounds("path-bar").expect("bar").size.height, px(38.), "{mode} editor bar");
        assert_eq!(cx.debug_bounds("bar-path").expect("slot").size.height, px(32.), "{mode} editor slot");
        assert_eq!(cx.debug_bounds("bar-path-field").expect("field").size.height, px(22.), "{mode} editor field");
        assert_eq!(cx.debug_bounds("path-go").is_some(), mode == "explorer", "{mode} Go button");
        cx.simulate_keystrokes("escape");
        settle(&view, &mut cx);
    }
}

#[gpui::test]
fn explorer_path_bar_segments_and_folded_ellipsis_keep_their_drag_payloads(cx: &mut TestAppContext) {
    let root = fixture("path-explorer-drag");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "settings.toml", "path_bar = \"explorer\"\n");
    let state = bar_state(&view, &mut cx);
    let last = state.path.parts.len() - 1;
    let selector: &'static str = format!("path-segment-{last}").leak();
    let from = cx.debug_bounds(selector).expect("the last segment").center();
    assert_eq!(
        start_drag(&mut cx, from),
        Some(vec![(root.join("alpha"), true)]),
        "an Explorer segment still drags the folder it shows"
    );
    cx.simulate_mouse_up(from + gpui::point(px(20.), px(0.)), gpui::MouseButton::Left, Default::default());
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "the segment drag does not navigate");

    for width in (380..=1200).rev().step_by(20) {
        cx.simulate_resize(gpui::size(px(width as f32), px(500.)));
        cx.run_until_parked();
        if bar_state(&view, &mut cx).path.hidden.is_some() {
            break;
        }
    }
    let state = bar_state(&view, &mut cx);
    let hidden = state.path.hidden.clone().expect("the path folds");
    let deepest = state.path.parts[hidden.end - 1].1.clone();
    let from = cx.debug_bounds("path-folded").expect("the … is drawn").center();
    assert_eq!(
        start_drag(&mut cx, from),
        Some(vec![(deepest, true)]),
        "the … still drags the deepest folder it stands for"
    );
    cx.simulate_mouse_up(from + gpui::point(px(20.), px(0.)), gpui::MouseButton::Left, Default::default());
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "the folded drag does not navigate");
}

#[gpui::test]
fn palette_offers_edit_path(cx: &mut TestAppContext) {
    let root = fixture("path-edit-palette");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">edit path");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(
        path_edit_text(&view, &cx),
        Some(root.join("alpha").display().to_string()),
        "the palette command edits the shown path"
    );
}

/// (number of columns, focused column, folder shown in column `k`, cursor name in column `k`).
fn columns(
    view: &Entity<CrowWindow>,
    cx: &VisualTestContext,
    k: usize,
) -> (usize, usize, Option<PathBuf>, Option<String>) {
    pane(view, cx)
        .read_with(cx, |p, cx| (p.folder_count(), p.focused_index(), p.folder_dir(k, cx), p.cursor_name_in(k, cx)))
}

#[gpui::test]
fn column_view_follows_the_focus_rules(cx: &mut TestAppContext) {
    let root = fixture("columns");
    std::fs::write(root.join("alpha/zeta.txt"), "z").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    let (count, focused, child, child_cursor) = columns(&view, &cx, 1);
    assert_eq!((count, focused), (2, 0), "the selected folder's contents show in a second column");
    assert_eq!(child, Some(root.join("alpha")));
    assert_eq!(child_cursor, None, "…which is not focused and has nothing selected");

    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    assert_eq!(columns(&view, &cx, 1).2, Some(root.join("beta")), "the child column follows the selection");
    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    assert_eq!(columns(&view, &cx, 0).0, 1, "a file ends the chain (its preview is the last column)");

    cx.simulate_keystrokes("up up right");
    settle(&view, &mut cx);
    let (count, focused, _, cursor) = columns(&view, &cx, 1);
    assert_eq!(focused, 1, "Right moves into the child column");
    assert_eq!(cursor.as_deref(), Some("inner"), "…selecting its first item");
    assert_eq!(count, 3, "…whose own contents open to the right");

    cx.simulate_keystrokes("z");
    assert_eq!(columns(&view, &cx, 1).3.as_deref(), Some("zeta.txt"), "typing selects in the focused column");
    assert_eq!(columns(&view, &cx, 0).3.as_deref(), Some("alpha"), "…and leaves the parent alone");
    assert_eq!(dir(&view, &cx), root.join("alpha"), "the window shows the focused column's folder");

    cx.simulate_keystrokes("left");
    let (count, focused, _, cursor) = columns(&view, &cx, 1);
    assert_eq!((count, focused), (2, 0), "Left moves back; the child column stays");
    assert_eq!(cursor, None, "…with its selection cleared");
}

#[gpui::test]
fn column_view_left_on_the_leftmost_column_goes_up(cx: &mut TestAppContext) {
    let root = fixture("columns-left");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    assert_eq!(columns(&view, &cx, 0).2, Some(root.to_path_buf()));

    let parent = root.parent().expect("the fixture has a parent").to_path_buf();
    cx.simulate_keystrokes("left");
    settle(&view, &mut cx);
    let (_, focused, first, cursor) = columns(&view, &cx, 0);
    assert_eq!(focused, 0);
    assert_eq!(first, Some(parent.clone()), "the parent is pushed in from the left");
    assert_eq!(cursor.as_deref(), Some(root.file_name().unwrap().to_str().unwrap()), "…with the old folder selected");
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, _| p.mode()), ViewMode::Columns, "and column view stays on");
    assert_eq!(dir(&view, &cx), parent);

    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "Back returns to where the columns started");

    // At the root of the disk there is nowhere to go up to.
    pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(PathBuf::from("/"), cx));
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("left");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), PathBuf::from("/"), "Left at / does nothing");
}

#[gpui::test]
fn list_view_expands_folders_inline(cx: &mut TestAppContext) {
    let root = fixture("expand");
    std::fs::write(root.join("alpha/a.txt"), "").expect("create fixture");
    std::fs::write(root.join("alpha/b.txt"), "").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    assert_eq!(rows(&view, &cx), [("alpha".to_owned(), 0), ("beta".to_owned(), 0), ("notes.txt".to_owned(), 0)]);

    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    assert_eq!(
        rows(&view, &cx),
        [
            ("alpha".to_owned(), 0),
            ("inner".to_owned(), 1),
            ("a.txt".to_owned(), 1),
            ("b.txt".to_owned(), 1),
            ("beta".to_owned(), 0),
            ("notes.txt".to_owned(), 0),
        ],
        "Right opens the folder inline, indented under it"
    );
    assert_eq!(dir(&view, &cx), root, "…without going anywhere");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "the folder stays selected");

    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("inner"), "Right expands a nested folder");
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha/inner"), "Right again goes into the open folder");

    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root);
    assert!(!rows(&view, &cx).iter().any(|(_, depth)| *depth > 0), "coming back starts collapsed");
}

#[gpui::test]
fn list_view_left_steps_to_the_parent_row_then_collapses(cx: &mut TestAppContext) {
    let root = fixture("left-parent");
    std::fs::write(root.join("alpha/a.txt"), "").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("inner"), "a nested row is selected");

    cx.simulate_keystrokes("left");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "Left selects the row that contains it");
    assert!(rows(&view, &cx).iter().any(|(name, _)| name == "inner"), "…and leaves it open");

    cx.simulate_keystrokes("left");
    settle(&view, &mut cx);
    assert!(!rows(&view, &cx).iter().any(|(name, _)| name == "inner"), "Left again collapses it");

    cx.simulate_keystrokes("down down");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
    cx.simulate_keystrokes("left");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.parent().unwrap(), "Left on a top-level row goes up a folder");
    assert_eq!(selected(&view, &cx).as_deref(), Some(root.file_name().unwrap().to_str().unwrap()));
}

#[gpui::test]
fn selection_and_trash_span_expanded_levels(cx: &mut TestAppContext) {
    let root = fixture("expand-select");
    let (a, b) = (root.join("alpha/a.txt"), root.join("alpha/b.txt"));
    std::fs::write(&a, "").expect("create fixture");
    std::fs::write(&b, "").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down down");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("a.txt"));
    cx.simulate_keystrokes("shift-down");
    let selected_paths = pane(&view, &cx).read_with(&cx, |p, cx| p.selected_paths(cx));
    assert_eq!(selected_paths, [a.clone(), b.clone()], "a range over rows of the expanded folder");

    cx.simulate_keystrokes("cmd-backspace");
    settle(&view, &mut cx);
    assert!(!a.exists() && !b.exists(), "both nested files went to the trash");
    assert!(root.join("alpha").is_dir(), "their folder stays");
}

#[gpui::test]
fn trashing_a_folder_with_its_expanded_contents_works_and_undo_restores_the_tree(cx: &mut TestAppContext) {
    let root = fixture("trash-folder-and-children");
    let (a, b) = (root.join("alpha/a.txt"), root.join("alpha/b.txt"));
    std::fs::write(&a, "a").expect("create fixture");
    std::fs::write(&b, "b").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));
    cx.simulate_keystrokes("shift-down shift-down");
    let picked = pane(&view, &cx).read_with(&cx, |p, cx| p.selected_paths(cx));
    assert!(picked.contains(&root.join("alpha")) && picked.contains(&a), "the folder and its children: {picked:?}");
    cx.simulate_keystrokes("cmd-backspace");
    settle(&view, &mut cx);
    assert!(!root.join("alpha").exists(), "the folder went to the trash");
    let state = bar_state(&view, &mut cx);
    assert!(state.error.is_none(), "no error: {:?}", state.error.map(|error| error.text));
    cx.simulate_keystrokes("cmd-z");
    settle(&view, &mut cx);
    assert!(a.exists() && b.exists() && root.join("alpha/inner").is_dir(), "undo brings back the whole tree");
}

#[gpui::test]
fn pasting_a_folder_copied_with_its_expanded_contents_copies_it_once(cx: &mut TestAppContext) {
    let root = fixture("copy-folder-and-children");
    std::fs::write(root.join("alpha/a.txt"), "a").expect("create fixture");
    std::fs::create_dir_all(root.join("beta")).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("shift-down shift-down cmd-c");
    // Into beta: Down to the last folder row and open it.
    let beta = root.join("beta");
    pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(beta.clone(), cx));
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-v");
    settle(&view, &mut cx);
    let state = bar_state(&view, &mut cx);
    assert!(state.error.is_none(), "no error: {:?}", state.error.map(|error| error.text));
    assert!(beta.join("alpha/a.txt").is_file(), "the folder arrived with its content");
    assert!(!beta.join("a.txt").exists(), "the child did not arrive a second time on its own");
}

#[gpui::test]
fn switching_to_list_view_keeps_the_folder_you_are_in(cx: &mut TestAppContext) {
    let root = fixture("switch");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-2");
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, _| p.mode()), ViewMode::List);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
    assert_eq!(selected(&view, &cx).as_deref(), Some("inner"), "the selection comes along");
    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "and Back returns to where the columns started");
}

fn sheet_open(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> bool {
    view.read_with(cx, |w, _| w.sheet.is_some())
}

#[gpui::test]
fn new_folder_starts_a_rename_and_return_applies_it(cx: &mut TestAppContext) {
    let root = fixture("newfolder");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-shift-n");
    settle(&view, &mut cx);
    cx.run_until_parked();
    let renaming = pane(&view, &cx).read_with(&cx, |p, cx| p.rename_text(cx));
    assert_eq!(renaming.as_deref(), Some("untitled folder"), "the new folder is created and its rename starts");
    cx.simulate_input("Projects");
    let typed = pane(&view, &cx).read_with(&cx, |p, cx| p.rename_text(cx));
    assert_eq!(typed.as_deref(), Some("Projects"), "the whole name was selected, so typing replaced it");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    let entries = std::fs::read_dir(&root).unwrap().filter_map(Result::ok).map(|e| e.file_name()).collect::<Vec<_>>();
    assert!(root.join("Projects").is_dir(), "renamed on Return; folder now has {entries:?}");
    assert!(!root.join("untitled folder").exists());
    assert_eq!(selected(&view, &cx).as_deref(), Some("Projects"));
}

/// `folder_target = "selected"`: New Folder, New File and Paste work in the one folder selected.
/// The toolbar's folder menu, its pins, and the 640 px fold.
#[gpui::test]
fn the_toolbar_folder_menu_pins_commands_as_buttons(cx: &mut TestAppContext) {
    let root = fixture("toolbar-pins");
    let (view, mut cx) = open(cx, &root);
    let script = |cx: &mut VisualTestContext, choice: Option<usize>| {
        cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").set_context_menu_choice(choice));
    };
    let pins = |cx: &VisualTestContext| cx.read(|cx| cx.global::<Ui>().settings.toolbar_pins.clone());
    let submenu_line = |line: usize| {
        let slots = crate::context_menu::slots(crate::context_menu::MenuKind::Folder).len();
        crow_macos::SUBMENU_BASE + (slots + 1) * crow_macos::SUBMENU_STRIDE + line
    };
    assert!(cx.debug_bounds("toolbar-folder-menu").is_some(), "the menu button is on the toolbar");
    assert!(cx.debug_bounds("toolbar-pin-new-folder").is_none(), "nothing is pinned by default");

    // The menu: the folder's lines, then Pin to Toolbar with a check beside what is pinned.
    script(&mut cx, None);
    effect_calls(&mut cx);
    cx.simulate_keystrokes("ctrl-cmd-m");
    let titles = last_menu_titles(&mut cx);
    assert_eq!(titles[0], "New Folder", "{titles:?}");
    assert_eq!(
        titles.last().map(String::as_str),
        Some("Pin to Toolbar ▸ New Folder | New File | Paste | Copy Path | Show in Finder | Open Terminal Here"),
        "{titles:?}"
    );

    // Pin New Folder from the submenu: the button appears and the file keeps the choice.
    script(&mut cx, Some(submenu_line(0)));
    let button = cx.debug_bounds("toolbar-folder-menu").expect("menu button").center();
    cx.simulate_click(button, gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert_eq!(pins(&cx), ["new-folder"]);
    assert!(cx.debug_bounds("toolbar-pin-new-folder").is_some(), "the pinned button is drawn");
    let found = violations(&view, &mut cx);
    assert!(found.is_empty(), "every pinned button has a role and a label: {found:?}");
    for _ in 0..40 {
        cx.run_until_parked();
        if std::fs::read_to_string(config_dir(&cx).join("settings.toml"))
            .is_ok_and(|text| text.contains("toolbar_pins = [\"new-folder\"]"))
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let saved = std::fs::read_to_string(config_dir(&cx).join("settings.toml")).unwrap();
    assert!(saved.contains("toolbar_pins = [\"new-folder\"]"), "{saved}");
    assert!(saved.contains("# Buttons pinned to the toolbar"), "the comments survive the edit");

    // The pinned submenu line is checked, and the button runs the command on the folder shown.
    script(&mut cx, None);
    effect_calls(&mut cx);
    cx.simulate_keystrokes("ctrl-cmd-m");
    assert!(last_menu_titles(&mut cx).last().is_some_and(|line| line.contains("✓ New Folder")));
    let button = cx.debug_bounds("toolbar-pin-new-folder").expect("pinned button").center();
    cx.simulate_click(button, gpui::Modifiers::default());
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(root.join("untitled folder").is_dir(), "the pinned button made a folder");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);

    // A narrow window folds the pins into the menu button.
    cx.simulate_resize(size(px(640.), px(640.)));
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("toolbar-pin-new-folder").is_none(), "640 px keeps only the menu button");
    assert!(cx.debug_bounds("toolbar-folder-menu").is_some());
    let found = violations(&view, &mut cx);
    assert!(found.is_empty(), "{found:?}");
    cx.simulate_resize(size(px(1200.), px(760.)));
    settle(&view, &mut cx);

    // Right-click a pinned button to unpin it.
    script(&mut cx, Some(0));
    let button = cx.debug_bounds("toolbar-pin-new-folder").expect("pinned button").center();
    right_click(&mut cx, button);
    settle(&view, &mut cx);
    assert_eq!(pins(&cx), Vec::<String>::new());
    assert!(cx.debug_bounds("toolbar-pin-new-folder").is_none());
    cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").clear_context_menu_choice());
}

/// The folder menu's pins act on the folder "New items go in" names, never on
/// the selection or the cursor row.
#[gpui::test]
fn pinned_folder_commands_follow_the_folder_target(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("pins-folder-target");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_resize(size(px(1200.), px(760.)));
    write_config(&view, &mut cx, "settings.toml", "toolbar_pins = [\"open-terminal\", \"show-in-finder\"]\n");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "a folder row is selected");
    let click = |cx: &mut VisualTestContext, id: &'static str| {
        let button = cx.debug_bounds(id).expect("pinned button").center();
        cx.simulate_click(button, gpui::Modifiers::default());
        cx.run_until_parked();
    };

    // Default: the folder shown, though a folder is selected.
    effect_calls(&mut cx);
    click(&mut cx, "toolbar-pin-open-terminal");
    click(&mut cx, "toolbar-pin-show-in-finder");
    let calls = effect_calls(&mut cx);
    assert!(calls.iter().any(|c| matches!(c, Call::OpenTerminal(_, p) if *p == root.to_path_buf())), "{calls:?}");
    assert!(calls.iter().any(|c| matches!(c, Call::OpenFolderInFinder(p) if *p == root.to_path_buf())), "{calls:?}");

    // "Selected folder": the selected folder.
    write_config(&view, &mut cx, "settings.toml", "toolbar_pins = [\"open-terminal\"]\nfolder_target = \"selected\"\n");
    settle(&view, &mut cx);
    effect_calls(&mut cx);
    click(&mut cx, "toolbar-pin-open-terminal");
    let calls = effect_calls(&mut cx);
    assert!(calls.iter().any(|c| matches!(c, Call::OpenTerminal(_, p) if *p == root.join("alpha"))), "{calls:?}");
    let state = pane(&view, &cx).read_with(&cx, |pane, cx| pane.folder_menu_state(false, cx));
    let enabled = crate::context_menu::enabled(crate::palette::CommandId::OpenTerminal, state);
    assert!(enabled, "the folder menu's Open Terminal stays enabled with any selection");
}

#[gpui::test]
fn new_items_follow_the_folder_target_setting(cx: &mut TestAppContext) {
    let root = fixture("folder-target");
    std::fs::write(root.join("alpha/inner/x.txt"), "x").unwrap();
    let (view, mut cx) = open(cx, &root);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "the first row is selected");

    // The default is Finder's: the folder shown, whatever is selected.
    cx.simulate_keystrokes("cmd-shift-n");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(root.join("untitled folder").is_dir(), "shown by default");

    write_config(&view, &mut cx, "settings.toml", "folder_target = \"selected\"\n");
    cx.simulate_keystrokes("home");
    settle(&view, &mut cx);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));
    cx.simulate_keystrokes("cmd-alt-n");
    settle(&view, &mut cx);
    assert!(root.join("alpha/untitled").is_file(), "New File lands in the selected folder");
    assert!(
        cx.read(|cx| cx.global::<Operations>().message.as_ref().is_some_and(|(text, _)| text.contains("in alpha"))),
        "the status says where it went"
    );
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.rename_text(cx)), None, "no rename waits for a row not shown");

    // A file, or two rows, selects no single folder: back to the folder shown.
    cx.simulate_keystrokes("shift-down");
    assert_eq!(selected_names(&view, &cx).len(), 2);
    cx.simulate_keystrokes("cmd-shift-n");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(root.join("untitled folder 2").is_dir(), "a multi-selection uses the shown folder");
}

#[gpui::test]
fn new_folder_in_column_view_lands_in_the_focused_column_only(cx: &mut TestAppContext) {
    let root = fixture("newfolder-columns");
    let (view, mut cx) = open(cx, &root);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Columns, cx));
    settle(&view, &mut cx);
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    let focused = pane(&view, &cx).read_with(&cx, |p, cx| p.current_dir(cx));
    assert_eq!(focused, root.join("alpha"), "right opened alpha as the focused column");
    cx.simulate_keystrokes("cmd-shift-n");
    settle(&view, &mut cx);
    cx.run_until_parked();
    let names = |dir: &Path| {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    assert!(
        root.join("alpha/untitled folder").is_dir(),
        "created in the focused column: {:?}",
        names(&root.join("alpha"))
    );
    assert!(!root.join("untitled folder").exists(), "not in the root column: {:?}", names(&root));
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |p, cx| p.rename_text(cx)).as_deref(),
        Some("untitled folder"),
        "its rename starts"
    );
    cx.simulate_input("Projects");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(root.join("alpha/Projects").is_dir(), "renamed in place: {:?}", names(&root.join("alpha")));
    assert!(!root.join("alpha/untitled folder").exists());
    assert!(!root.join("untitled folder").exists() && !root.join("Projects").exists());
    let message = cx.read(|cx| cx.global::<crate::operations::Operations>().message.clone());
    assert!(!message.as_ref().is_some_and(|(_, error)| *error), "no error in the status line: {message:?}");
}

#[gpui::test]
fn a_new_folder_clears_a_filter_that_hides_it(cx: &mut TestAppContext) {
    let root = fixture("newfolder-filter");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("a");
    cx.simulate_keystrokes("enter");
    cx.simulate_keystrokes("cmd-shift-n");
    settle(&view, &mut cx);
    cx.run_until_parked();
    let pane = pane(&view, &cx);
    assert!(!pane.read_with(&cx, |pane, _| pane.is_filtering()), "the filter clears so the new row shows");
    assert_eq!(
        pane.read_with(&cx, |pane, cx| pane.rename_text(cx)).as_deref(),
        Some("untitled folder"),
        "the new folder's rename starts"
    );
    let handles = pane.read_with(&cx, |pane, cx| pane.text_focus_handles(cx));
    let focused = cx.update(|window, cx| window.focused(cx)).expect("the name field holds focus");
    assert_eq!(handles, vec![focused], "the visible name field owns focus");
    assert!(
        rows(&view, &cx).iter().any(|(name, _)| name == "untitled folder"),
        "the new row is visible: {:?}",
        rows(&view, &cx)
    );
}

#[gpui::test]
fn new_folder_arrives_and_its_rename_takes_typing_at_once(cx: &mut TestAppContext) {
    let root = fixture("newfolder-arrive");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    cx.simulate_keystrokes("cmd-shift-n");
    settle(&view, &mut cx);
    cx.run_until_parked();
    let effects = pane(&view, &cx).read_with(&cx, |pane, cx| pane.effects(cx));
    assert!(
        effects.iter().any(|(name, fx)| name == "untitled folder" && *fx == Fx::Arrive),
        "the new folder arrives: {effects:?}"
    );
    cx.simulate_input("Projects");
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.rename_text(cx)).as_deref(),
        Some("Projects"),
        "typing goes into the field without waiting for the animation"
    );
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(root.join("Projects").is_dir());
}

#[gpui::test]
fn undo_arrives_in_full_motion(cx: &mut TestAppContext) {
    let root = fixture("undo-arrive");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    cx.simulate_keystrokes("down down cmd-backspace");
    settle(&view, &mut cx);
    assert!(!root.join("notes.txt").exists());
    cx.simulate_keystrokes("cmd-z");
    settle(&view, &mut cx);
    assert!(root.join("notes.txt").exists(), "undo put it back");
    let effects = pane(&view, &cx).read_with(&cx, |pane, cx| pane.effects(cx));
    assert!(
        effects.iter().any(|(name, fx)| name == "notes.txt" && *fx == Fx::Arrive),
        "the restored row arrives: {effects:?}"
    );
}

/// Activity bug: New File, rename it, then Undo on the New File entry in Activity
/// did nothing but still marked the entry undone.
#[gpui::test]
fn activity_undo_of_a_renamed_new_file_trashes_it(cx: &mut TestAppContext) {
    let root = fixture("activity-undo-renamed");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-alt-n");
    settle(&view, &mut cx);
    cx.run_until_parked();
    cx.simulate_input("Notes");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(root.join("Notes").is_file());
    let labels: Vec<String> =
        cx.read(|cx| cx.global::<Operations>().log.iter().map(|e| e.record.label.clone()).collect());
    assert_eq!(labels.len(), 2, "New File and Rename: {labels:?}");

    cx.simulate_keystrokes("cmd-alt-l");
    cx.run_until_parked();
    let undo = cx.debug_bounds("activity-undo-0").expect("the New File entry offers Undo").center();
    cx.simulate_click(undo, Default::default());
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(!root.join("Notes").exists(), "the renamed file went to the Trash");
    assert!(!root.join("untitled").exists());
    assert!(cx.read(|cx| cx.global::<Operations>().log[0].undone), "the entry reads undone");
}

fn log_labels(cx: &VisualTestContext) -> Vec<(String, bool)> {
    cx.read(|cx| cx.global::<Operations>().log.iter().map(|e| (e.record.label.clone(), e.undone)).collect())
}

fn last_message(cx: &VisualTestContext) -> Option<(String, bool)> {
    cx.read(|cx| cx.global::<Operations>().message.as_ref().map(|(text, error)| (text.to_string(), *error)))
}

/// Create "untitled" through the real engine (New File), leaving the rename editor open.
fn new_file_entry(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) {
    cx.simulate_keystrokes("cmd-alt-n");
    settle(view, cx);
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    settle(view, cx);
}

#[gpui::test]
fn undoing_a_new_file_that_a_later_entry_trashed_names_that_entry(cx: &mut TestAppContext) {
    let root = fixture("activity-undo-blocked");
    let (view, mut cx) = open(cx, &root);
    new_file_entry(&view, &mut cx);
    assert!(root.join("untitled").is_file());
    cx.simulate_keystrokes("cmd-backspace");
    settle(&view, &mut cx);
    assert!(!root.join("untitled").exists(), "the later entry trashed it");
    cx.update(|_, cx| crate::operations::undo(Some(0), cx, |_, _, _| {}));
    settle(&view, &mut cx);
    let (text, is_error) = last_message(&cx).expect("a message");
    assert!(is_error, "{text}");
    assert!(text.contains("untitled") && text.contains("Undo that first"), "{text}");
    assert!(text.contains("Trash"), "it names the entry that removed it: {text}");
    assert!(!log_labels(&cx)[0].1, "the New File entry was not marked undone");
}

#[gpui::test]
fn a_failed_redo_leaves_the_redo_stack(cx: &mut TestAppContext) {
    let root = fixture("redo-failed");
    let (view, mut cx) = open(cx, &root);
    new_file_entry(&view, &mut cx);
    cx.update(|_, cx| crate::operations::undo(None, cx, |_, _, _| {}));
    settle(&view, &mut cx);
    assert!(!root.join("untitled").exists());
    assert_eq!(cx.read(|cx| cx.global::<Operations>().redo_depth()), 1, "one redo waits");
    // Something took the name: the redo cannot put the file back and says so.
    std::fs::write(root.join("untitled"), "in the way").expect("create blocker");
    cx.update(|_, cx| crate::operations::redo(cx, |_, _, _| {}));
    settle(&view, &mut cx);
    assert!(last_message(&cx).is_some_and(|(_, is_error)| is_error), "the redo failed");
    assert_eq!(cx.read(|cx| cx.global::<Operations>().redo_depth()), 0, "the failed redo is gone, not stuck on top");
}

#[gpui::test]
fn redo_clears_undone_on_the_original_row_instead_of_adding_one(cx: &mut TestAppContext) {
    let root = fixture("redo-same-row");
    let (view, mut cx) = open(cx, &root);
    new_file_entry(&view, &mut cx);
    let before = log_labels(&cx);
    assert_eq!(before.len(), 1);
    cx.update(|_, cx| crate::operations::undo(None, cx, |_, _, _| {}));
    settle(&view, &mut cx);
    assert!(log_labels(&cx)[0].1, "undone");
    cx.update(|_, cx| crate::operations::redo(cx, |_, _, _| {}));
    settle(&view, &mut cx);
    let after = log_labels(&cx);
    assert_eq!(after.len(), 1, "no new row: {after:?}");
    assert!(!after[0].1, "the original row reads not undone");
    assert!(root.join("untitled").is_file(), "redone");
    // It can be undone again from the same row.
    cx.update(|_, cx| crate::operations::undo(None, cx, |_, _, _| {}));
    settle(&view, &mut cx);
    assert!(!root.join("untitled").exists());
    assert!(log_labels(&cx)[0].1);
}

#[gpui::test]
fn undoing_an_older_rename_keeps_later_entries_undoable(cx: &mut TestAppContext) {
    let root = fixture("undo-older-rename");
    let (view, mut cx) = open(cx, &root);
    // 0: rename alpha -> Alpha2; 1: create a file inside the renamed folder.
    cx.update(|_, cx| {
        crate::operations::enqueue(Request::Rename { path: root.join("alpha"), new_name: "Alpha2".into() }, None, cx);
    });
    settle(&view, &mut cx);
    assert!(root.join("Alpha2").is_dir());
    cx.update(|_, cx| {
        crate::operations::enqueue(Request::NewFile { parent: root.join("Alpha2") }, None, cx);
    });
    settle(&view, &mut cx);
    assert!(root.join("Alpha2/untitled").is_file());
    // Undo the rename first: the folder is Alpha again, and the New File entry follows it.
    cx.update(|_, cx| crate::operations::undo(Some(0), cx, |_, _, _| {}));
    settle(&view, &mut cx);
    assert!(root.join("alpha/untitled").is_file(), "the folder is back with the file inside");
    cx.update(|_, cx| crate::operations::undo(Some(1), cx, |_, _, _| {}));
    settle(&view, &mut cx);
    assert!(!root.join("alpha/untitled").exists(), "the later entry still undoes, at the new path");
    assert!(log_labels(&cx).iter().all(|(_, undone)| *undone));
}

#[gpui::test]
fn activity_undo_buttons_show_disabled_while_a_job_runs(cx: &mut TestAppContext) {
    let root = fixture("activity-undo-disabled");
    let (view, mut cx) = open(cx, &root);
    new_file_entry(&view, &mut cx);
    cx.simulate_keystrokes("cmd-alt-l");
    cx.run_until_parked();
    let undo = |cx: &mut VisualTestContext| {
        cx.update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec())
            .into_iter()
            .find(|element| element.selector.as_deref() == Some("activity-undo-0"))
    };
    let idle = undo(&mut cx).expect("Undo shows when idle");
    assert_ne!(idle.disabled, Some(true));
    inject_running(&mut cx);
    let busy = undo(&mut cx).expect("Undo stays while a job runs, so history rows do not shift");
    assert_eq!(busy.disabled, Some(true), "but it is disabled");
    clear_running(&mut cx);
}

#[gpui::test]
fn new_file_creates_and_renames(cx: &mut TestAppContext) {
    let root = fixture("newfile");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-alt-n");
    settle(&view, &mut cx);
    cx.run_until_parked();
    let renaming = pane(&view, &cx).read_with(&cx, |p, cx| p.rename_text(cx));
    assert_eq!(renaming.as_deref(), Some("untitled"), "the new file is created and its rename starts");
    assert!(root.join("untitled").is_file(), "an empty file, not a folder");
    cx.simulate_input("Notes");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(root.join("Notes").is_file(), "renamed on Return");
    assert!(!root.join("untitled").exists());
    assert_eq!(selected(&view, &cx).as_deref(), Some("Notes"));

    // The palette lists it too.
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">new file");
    settle(&view, &mut cx);
    let rows = view.read_with(&cx, |w, _| w.palette_rows());
    assert!(rows.first().is_some_and(|row| row.contains("New File")), "{rows:?}");
}

#[gpui::test]
fn new_items_go_to_the_shown_folder_with_a_row_selected(cx: &mut TestAppContext) {
    let root = fixture("new-item-parent");
    let (view, mut cx) = open(cx, &root);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "a folder row starts selected");
    cx.simulate_keystrokes("cmd-shift-n");
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(root.join("untitled folder").is_dir(), "it lands in the shown folder, not the selected alpha");
    assert!(!root.join("alpha/untitled folder").exists());
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |p, cx| p.rename_text(cx)).as_deref(),
        Some("untitled folder"),
        "the rename still starts"
    );
    cx.simulate_input("From Folder");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);

    assert_eq!(selected(&view, &cx).as_deref(), Some("From Folder"), "the renamed folder stays selected");
    cx.simulate_keystrokes("down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
    cx.simulate_keystrokes("cmd-alt-n");
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(root.join("untitled").is_file(), "a file selection also creates in the shown folder");
    assert!(!root.join("notes.txt/untitled").exists());
    cx.simulate_input("From File");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(root.join("From File").is_file());
}

#[gpui::test]
fn items_menu_offers_new_folder_in_the_shown_folder(cx: &mut TestAppContext) {
    use crate::context_menu::MenuKind;
    let root = fixture("context-new-folder");
    let (view, mut cx) = open(cx, &root);
    let alpha = row_center(&mut cx, "row-alpha");
    right_click(&mut cx, alpha);
    assert_eq!(open_menu(&view, &cx), Some(MenuKind::Items), "the folder row's menu");
    choose(&view, &mut cx, CommandId::NewFolder);
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(root.join("untitled folder").is_dir(), "in the shown folder");
    assert!(!root.join("alpha/untitled folder").exists(), "not inside the right-clicked folder");
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |p, cx| p.rename_text(cx)).as_deref(),
        Some("untitled folder"),
        "the rename starts, as with the key"
    );
}

#[gpui::test]
fn palette_new_folder_runs_the_same_action(cx: &mut TestAppContext) {
    let root = fixture("palette-new-folder");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">new folder");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(root.join("untitled folder").is_dir());
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |p, cx| p.rename_text(cx)).as_deref(),
        Some("untitled folder"),
        "the palette path starts the same rename"
    );
}

#[gpui::test]
fn renaming_a_folder_with_a_dot_selects_the_whole_name(cx: &mut TestAppContext) {
    let root = fixture("rename-folder-dot");
    std::fs::create_dir_all(root.join("a.b")).expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    assert_eq!(selected(&view, &cx).as_deref(), Some("a.b"), "folders first: the cursor starts on a.b");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_input("c");
    let renaming = pane(&view, &cx).read_with(&cx, |p, cx| p.rename_text(cx));
    assert_eq!(renaming.as_deref(), Some("c"), "a folder's whole name is selected, dot included");
}

#[gpui::test]
fn a_late_change_batch_does_not_bring_back_a_deleted_file(cx: &mut TestAppContext) {
    let root = fixture("change-race");
    let (view, mut cx) = open(cx, &root);
    settle(&view, &mut cx);
    let folder = pane(&view, &cx).read_with(&cx, |p, _| p.test_folder());
    folder.update(&mut cx, |folder, _| folder.set_apply_delay(std::time::Duration::from_millis(300)));
    let executor = cx.executor();

    // Delete notes.txt and queue it; the poll picks the batch up but the apply
    // lands 300 ms later, so it is still in flight for the next batch.
    std::fs::remove_file(root.join("notes.txt")).expect("delete");
    folder.update(&mut cx, |folder, _| folder.queue_changes(vec![root.join("notes.txt")]));
    executor.advance_clock(std::time::Duration::from_millis(100));
    cx.run_until_parked();

    // A second batch whose stat predates the first apply used to carry the old
    // listing (with notes.txt) and put the deleted file back.
    std::fs::write(root.join("later.txt"), "x").expect("create");
    folder.update(&mut cx, |folder, _| folder.queue_changes(vec![root.join("later.txt")]));
    executor.advance_clock(std::time::Duration::from_millis(100));
    cx.run_until_parked();
    executor.advance_clock(std::time::Duration::from_millis(500));
    cx.run_until_parked();

    let names = folder.read_with(&cx, |folder, _| folder.names());
    assert!(!names.contains(&"notes.txt".to_owned()), "the deleted file stays gone: {names:?}");
    assert!(names.contains(&"later.txt".to_owned()), "the second batch still lands: {names:?}");
}

#[gpui::test]
fn watcher_add_and_delete_are_retried_after_a_sort_change(cx: &mut TestAppContext) {
    let root = fixture("sort-during-apply");
    std::fs::write(root.join("a.txt"), b"keep").unwrap();
    let (view, mut cx) = open(cx, &root);
    let folder = pane(&view, &cx).read_with(&cx, |p, _| p.test_folder());
    folder.update(&mut cx, |f, _| f.stop_watcher_for_test());
    let added = root.join("z.txt");
    let deleted = root.join("notes.txt");
    std::fs::write(&added, b"new").unwrap();
    std::fs::remove_file(&deleted).unwrap();
    folder.update(&mut cx, |f, _| {
        f.set_apply_delay(Duration::from_millis(300));
        f.queue_changes(vec![added, deleted]);
    });
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();
    assert_eq!(folder.read_with(&cx, |f, _| f.apply_batches()), 1);
    folder.update(&mut cx, |f, cx| {
        f.set_sort(crow_fs::Sort { ascending: false, ..Default::default() }, cx);
    });
    let mut names = Vec::new();
    for _ in 0..100 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        names = folder.read_with(&cx, |f, _| f.names());
        if names == ["beta", "alpha", "z.txt", "a.txt"] {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(names, ["beta", "alpha", "z.txt", "a.txt"]);
}

#[gpui::test]
fn reconcile_after_a_sort_change_removes_a_deleted_addition(cx: &mut TestAppContext) {
    let root = fixture("sort-during-reconcile");
    let (view, mut cx) = open(cx, &root);
    let folder = pane(&view, &cx).read_with(&cx, |p, _| p.test_folder());
    folder.update(&mut cx, |f, _| f.stop_watcher_for_test());
    let transient = root.join("transient.txt");
    std::fs::write(&transient, b"new").unwrap();
    folder.update(&mut cx, |f, _| f.queue_changes(vec![transient.clone()]));
    cx.executor().advance_clock(Duration::from_millis(150));
    for _ in 0..100 {
        cx.run_until_parked();
        if folder.read_with(&cx, |f, _| f.entries().iter().any(|e| e.path == transient)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(folder.read_with(&cx, |f, _| f.entries().iter().any(|e| e.path == transient)));
    std::fs::remove_file(&transient).unwrap();
    folder.update(&mut cx, |f, cx| {
        f.set_sort(crow_fs::Sort { ascending: false, ..Default::default() }, cx);
    });
    for _ in 0..100 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        if !folder.read_with(&cx, |f, _| f.entries().iter().any(|e| e.path == transient)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!folder.read_with(&cx, |f, _| f.entries().iter().any(|e| e.path == transient)));
}

#[gpui::test]
fn preview_toggle_hides_it_in_list_and_columns(cx: &mut TestAppContext) {
    let root = fixture("preview-toggle");
    let (view, mut cx) = open(cx, &root);
    assert!(cx.debug_bounds("preview").is_some(), "list view shows the preview");
    cx.simulate_keystrokes("cmd-shift-p");
    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview").is_none(), "hiding removes the list preview");
    assert!(!cx.read(|cx| cx.global::<Ui>().settings.show_preview), "the setting is off");
    let text = std::fs::read_to_string(config_dir(&cx).join("settings.toml")).expect("settings file");
    assert!(text.contains("\nshow_preview = false\n"), "the choice is saved as a bool: {text}");
    assert_eq!(
        view.read_with(&cx, |w, cx| w.toggle_state(crate::palette::CommandId::TogglePreview, cx)),
        Some(false),
        "the palette chip follows"
    );

    cx.simulate_keystrokes("cmd-shift-p");

    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview").is_some(), "showing it again");

    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down down");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview-column").is_some(), "a file's preview is the last column");
    cx.simulate_keystrokes("cmd-shift-p");
    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview-column").is_none(), "hiding removes the preview column");
    assert_eq!(view.read_with(&cx, |w, cx| w.pane().read(cx).mode()), ViewMode::Columns);
}

#[gpui::test]
fn cmd_i_opens_info_and_a_second_closes_it(cx: &mut TestAppContext) {
    use crate::info_pane::InfoTab;
    let root = fixture("info-toggle");
    let (view, mut cx) = open(cx, &root);
    assert!(cx.debug_bounds("preview").is_some(), "the column starts on Preview");
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Preview);

    cx.simulate_keystrokes("cmd-i");

    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview").is_some(), "⌘I keeps the column open");
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Info);
    assert!(cx.read(|cx| cx.global::<Ui>().settings.show_preview), "⌘I does not change the default");
    let elements = cx.update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec());
    let info_tab = elements.iter().find(|e| e.selector.as_deref() == Some("info-tab-info")).expect("Info tab");
    assert_eq!(info_tab.role, Some(Role::Tab));
    assert_eq!(info_tab.label.as_deref(), Some("Info"));
    let preview_tab = elements.iter().find(|e| e.selector.as_deref() == Some("info-tab-preview")).expect("Preview tab");
    assert_eq!(preview_tab.role, Some(Role::Tab));
    assert_eq!(preview_tab.label.as_deref(), Some("Preview"));
    let label = view.read_with(&cx, |w, cx| w.info.read(cx).label(cx));
    assert!(label.starts_with("Info: alpha, Folder"), "{label}");

    // Clicking Preview brings the old preview back without closing the column.
    let preview_tab = cx.debug_bounds("info-tab-preview").expect("Preview tab");
    cx.simulate_click(preview_tab.center(), Default::default());
    settle(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Preview);
    assert!(cx.debug_bounds("preview").is_some());

    cx.simulate_keystrokes("cmd-i");

    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Info);
    cx.simulate_keystrokes("cmd-i");
    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview").is_some(), "a second ⌘I leaves the column on Info");
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Info);
    assert!(cx.read(|cx| cx.global::<Ui>().settings.show_preview), "the setting is still the default");
}

#[gpui::test]
fn option_command_p_opens_the_right_sidebar_then_cycles_its_tabs(cx: &mut TestAppContext) {
    use crate::info_pane::InfoTab;
    let root = fixture("right-sidebar-cycle");
    let (view, mut cx) = open(cx, &root);
    let tab = |view: &Entity<CrowWindow>, cx: &VisualTestContext| view.read_with(cx, |w, cx| w.info.read(cx).tab());
    // Hidden: the key opens it on the tab it had.
    cx.simulate_keystrokes("cmd-shift-p");
    finish_motion(&view, &mut cx);
    assert!(!view.read_with(&cx, |w, cx| w.info.read(cx).visible()), "⇧⌘P hides it");
    cx.simulate_keystrokes("cmd-alt-p");
    finish_motion(&view, &mut cx);
    assert!(view.read_with(&cx, |w, cx| w.info.read(cx).visible()), "⌥⌘P opens it");
    assert_eq!(tab(&view, &cx), InfoTab::Preview, "on the tab it had");
    // Open: each press steps to the next tab and wraps (Git is off, so three tabs).
    cx.simulate_keystrokes("cmd-alt-p");
    assert_eq!(tab(&view, &cx), InfoTab::Info);
    cx.simulate_keystrokes("cmd-alt-p");
    assert_eq!(tab(&view, &cx), InfoTab::Activity);
    cx.simulate_keystrokes("cmd-alt-p");
    assert_eq!(tab(&view, &cx), InfoTab::Preview);
    assert!(view.read_with(&cx, |w, cx| w.info.read(cx).visible()), "cycling never closes it");
}

#[gpui::test]
fn info_opens_when_the_default_is_off(cx: &mut TestAppContext) {
    use crate::info_pane::InfoTab;
    let root = fixture("info-default-off");
    let (view, mut cx) = open(cx, &root);
    let text = std::fs::read_to_string(config_dir(&cx).join("settings.toml")).expect("settings file");
    write_config(&view, &mut cx, "settings.toml", &text.replace("show_preview = true", "show_preview = false"));
    assert!(cx.debug_bounds("preview").is_none(), "the default hides the column");

    cx.simulate_keystrokes("cmd-i");

    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview").is_some(), "⌘I opens it anyway");
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Info);
    assert!(!cx.read(|cx| cx.global::<Ui>().settings.show_preview), "the default stays off");

    cx.simulate_keystrokes("cmd-shift-p");

    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview").is_none(), "⇧⌘P hides the explicit column");
    assert!(!cx.read(|cx| cx.global::<Ui>().settings.show_preview));

    cx.simulate_keystrokes("cmd-shift-p");

    finish_motion(&view, &mut cx);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview").is_some(), "⇧⌘P shows it again");
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Preview, "⇧⌘P shows the Preview tab");
}

#[gpui::test]
fn right_pane_tab_motion_keeps_the_body_in_its_slot(cx: &mut TestAppContext) {
    let root = fixture("info-tab-motion");
    let (view, mut cx) = open_sized(cx, &root, 1280., 700.);
    set_motion(&mut cx, "full");
    let original = cx.debug_bounds("info-body").expect("Preview body");
    let preview = cx.debug_bounds("info-tab-preview").expect("Preview tab");
    let info = cx.debug_bounds("info-tab-info").expect("Info tab");
    cx.simulate_click(info.center(), gpui::Modifiers::default());
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Info);
    assert_eq!(cx.debug_bounds("info-body"), Some(original));
    let incoming = cx.debug_bounds("info-tab-content-in-motion").expect("the new Info body is already live");
    assert!(incoming.left() > original.left() + px(16.));
    let underline = cx.update(|window, cx| {
        let scale = window.scale_factor();
        let shade = color(cx.global::<Ui>().theme.role("accent")).into();
        let right_edge = info.left().scale(scale);
        window.painted_quads().iter().any(|quad| {
            quad.background == shade
                && quad.bounds.size.height == px(2.).scale(scale)
                && quad.bounds.left() >= preview.left().scale(scale)
                && quad.bounds.left() < right_edge
        })
    });
    assert!(underline, "the underline is between tabs");

    set_motion(&mut cx, "low");
    cx.simulate_click(preview.center(), gpui::Modifiers::default());
    let faded = cx.debug_bounds("info-tab-content-in-motion").expect("Low still fades");
    assert_eq!(faded.left(), original.left() + px(16.));

    set_motion(&mut cx, "off");
    cx.simulate_click(info.center(), gpui::Modifiers::default());
    assert!(cx.debug_bounds("info-tab-content-in-motion").is_none());
}

#[gpui::test]
fn info_tab_survives_a_folder_change(cx: &mut TestAppContext) {
    use crate::info_pane::InfoTab;
    let root = fixture("info-folder-change");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-i");
    settle(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Info);

    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Info, "the tab choice survives");
    let label = view.read_with(&cx, |w, cx| w.info.read(cx).label(cx));
    assert!(label.contains("alpha"), "nothing is selected in the new folder, so Info names it: {label}");

    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root);
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Info);
}

#[gpui::test]
fn info_multi_selection_is_a_summary(cx: &mut TestAppContext) {
    use crate::info_pane::InfoTarget;
    let root = fixture("info-multi");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-i");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-a");
    settle(&view, &mut cx);

    let target = view.read_with(&cx, |w, cx| w.info.read(cx).target().cloned()).expect("target");
    let InfoTarget::Many(summary) = target else { panic!("a multi-selection is a summary") };
    assert_eq!(summary.count, 3);
    assert_eq!(summary.folders, 2);
    assert_eq!(summary.bytes, Some(6), "notes.txt is 6 bytes; folders add none");
    assert_eq!(summary.parent.as_deref(), Some(&*root));
    assert!(summary.kind.is_none(), "a folder and a file have no common kind");
    assert_eq!(summary.tag_paths.len(), 3);
    let label = view.read_with(&cx, |w, cx| w.info.read(cx).label(cx));
    assert!(label.starts_with("Info: 3 items"), "{label}");
}

fn wait_for_cloud(cx: &mut VisualTestContext, path: &Path, status: crow_fs::CloudStatus) {
    for _ in 0..400 {
        cx.run_until_parked();
        let current = cx.update(|_, cx| {
            cx.try_global::<crate::cloud_status::CloudStatusService>()
                .and_then(|service| service.0.read(cx).status(path))
        });
        if current == Some(status) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("cloud status for {path:?} never became {status:?}");
}

fn refresh_cloud(cx: &mut VisualTestContext) {
    cx.update(|_, cx| {
        let service = cx.global::<crate::cloud_status::CloudStatusService>().0.clone();
        service.update(cx, |service, cx| service.force_refresh(cx));
    });
}

#[gpui::test]
fn a_long_cloud_filename_leaves_room_for_the_badge(cx: &mut TestAppContext) {
    let root = fixture("cloud-badge-narrow");
    let name = format!("{}.txt", "narrow".repeat(24));
    let note = root.join(&name);
    std::fs::write(&note, "fixture").expect("create fixture");
    let path = note.clone();
    let bounds = Bounds::new(point(px(0.), px(0.)), size(px(640.), px(710.)));
    let options = WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() };
    let (view, mut cx) = open_with_before(cx, &root, options, move |cx| {
        crate::cloud_status::set_test_status(cx, path, crow_fs::CloudStatus::NotDownloaded);
    });
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.reveal(note.clone(), cx));
    settle(&view, &mut cx);
    wait_for_cloud(&mut cx, &note, crow_fs::CloudStatus::NotDownloaded);

    for mode in [ViewMode::List, ViewMode::Columns] {
        pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(mode, cx));
        settle(&view, &mut cx);
        let selector = match mode {
            ViewMode::List => format!("row-name-{name}"),
            ViewMode::Columns => format!("column-0-row-name-{name}"),
            ViewMode::Gallery => format!("gallery-row-name-{name}"),
            ViewMode::Icons => unreachable!(),
        };
        let name_cell = cx.update(|window, _| window.debug_bounds(&selector)).expect("name cell");
        let badge = cx.debug_bounds("cloud-badge-not-downloaded").expect("cloud badge");
        assert!(badge.right() <= name_cell.right(), "{mode:?} badge {badge:?} fits inside {name_cell:?}");
    }

    // The tile keeps the same affordance inside its fixed thumbnail box.
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Icons, cx));
    settle(&view, &mut cx);
    let tile =
        view.read_with(&cx, |window, cx| window.debug_selector_bounds(&format!("tile-{name}"), cx)).expect("tile");
    let badge = cx.debug_bounds("cloud-badge-not-downloaded").expect("cloud badge");
    assert!(badge.right() <= tile.right(), "the tile badge {badge:?} stays inside {tile:?}");
}

#[gpui::test]
fn cloud_placeholder_turns_into_downloading_then_ready(cx: &mut TestAppContext) {
    use crow_fs::CloudStatus;
    let root = fixture("cloud-preview");
    let note = root.join("notes.txt");
    let prepared = note.clone();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), move |cx| {
        crate::cloud_status::set_test_status(cx, prepared, CloudStatus::NotDownloaded);
    });
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.reveal(note.clone(), cx));
    settle(&view, &mut cx);
    wait_for_cloud(&mut cx, &note, CloudStatus::NotDownloaded);
    for _ in 0..400 {
        cx.run_until_parked();
        let ready = view.read_with(&cx, |w, cx| {
            w.pane().read(cx).preview(cx).is_some_and(|preview| preview.cloud == Some(CloudStatus::NotDownloaded))
        });
        if ready {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let blocked = view.read_with(&cx, |w, cx| w.pane().read(cx).preview(cx).cloned()).expect("preview");
    assert!(blocked.blocked, "not downloaded shows a metadata-only placeholder");
    assert!(blocked.content.is_none());
    assert_eq!(blocked.cloud, Some(CloudStatus::NotDownloaded));
    assert!(cx.debug_bounds("cloud-badge-not-downloaded").is_some(), "the row reports the status");

    cx.update(|_, cx| crate::cloud_status::set_test_status(cx, note.clone(), CloudStatus::Downloading));
    refresh_cloud(&mut cx);
    wait_for_cloud(&mut cx, &note, CloudStatus::Downloading);
    let mut downloading = None;
    for _ in 0..400 {
        cx.run_until_parked();
        downloading = view.read_with(&cx, |w, cx| w.pane().read(cx).preview(cx).cloned());
        if downloading.as_ref().is_some_and(|preview| preview.cloud == Some(CloudStatus::Downloading)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let downloading = downloading.expect("preview");
    assert!(downloading.blocked);
    assert_eq!(downloading.cloud, Some(CloudStatus::Downloading));
    assert!(cx.debug_bounds("cloud-badge-downloading").is_some());

    cx.update(|_, cx| crate::cloud_status::set_test_status(cx, note.clone(), CloudStatus::Downloaded));
    refresh_cloud(&mut cx);
    wait_for_cloud(&mut cx, &note, CloudStatus::Downloaded);
    for _ in 0..400 {
        cx.run_until_parked();
        let ready = view.read_with(&cx, |w, cx| w.pane().read(cx).preview(cx).cloned());
        if ready.as_ref().is_some_and(|preview| !preview.blocked && preview.content.is_some()) {
            let ready = ready.expect("checked");
            assert_eq!(ready.cloud, Some(CloudStatus::Downloaded));
            assert!(cx.debug_bounds("cloud-badge-downloaded").is_none(), "downloaded has no badge");
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("the preview never re-armed after the download");
}

/// The enabled flag of the context menu's line titled `title`, from the last recorded menu.
fn menu_line_enabled(calls: &[crate::effects::Call], title: &str) -> Option<bool> {
    calls.iter().rev().find_map(|call| match call {
        crate::effects::Call::ContextMenu(entries) => entries.iter().find_map(|entry| match entry {
            crow_macos::ContextMenuEntry::Item { title: line, enabled, .. } if line == title => Some(*enabled),
            _ => None,
        }),
        _ => None,
    })
}

#[gpui::test]
fn icloud_context_menu_offers_the_commands_the_selection_allows(cx: &mut TestAppContext) {
    use crow_fs::CloudStatus;
    let root = fixture("cloud-menu");
    let note = root.join("notes.txt");
    let prepared = note.clone();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), move |cx| {
        crate::cloud_status::set_test_status(cx, prepared, CloudStatus::NotDownloaded);
    });
    wait_for_cloud(&mut cx, &note, CloudStatus::NotDownloaded);
    click_selector(&mut cx, "row-notes.txt");
    effect_calls(&mut cx);
    let at = row_center(&mut cx, "row-notes.txt");
    right_click(&mut cx, at);
    cx.run_until_parked();
    let calls = effect_calls(&mut cx);
    assert_eq!(menu_line_enabled(&calls, "Download Now"), Some(true), "{calls:?}");
    assert_eq!(menu_line_enabled(&calls, "Remove Download"), Some(false), "a placeholder has nothing to remove");

    cx.update(|_, cx| crate::cloud_status::set_test_status(cx, note.clone(), CloudStatus::Downloaded));
    refresh_cloud(&mut cx);
    wait_for_cloud(&mut cx, &note, CloudStatus::Downloaded);
    let at = row_center(&mut cx, "row-notes.txt");
    right_click(&mut cx, at);
    cx.run_until_parked();
    let calls = effect_calls(&mut cx);
    assert_eq!(menu_line_enabled(&calls, "Download Now"), Some(false), "{calls:?}");
    assert_eq!(menu_line_enabled(&calls, "Remove Download"), Some(true));
    assert!(view.read_with(&cx, |w, cx| w.pane().read(cx).cloud_commands(cx).remove_download));
    // The File menu entries follow the same rule: GPUI greys an action nobody handles.
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(window.is_action_available(&crate::actions::RemoveDownload, cx));
        assert!(!window.is_action_available(&crate::actions::DownloadNow, cx));
    });
}

#[gpui::test]
fn icloud_commands_run_from_the_palette_and_name_what_they_cannot_do(cx: &mut TestAppContext) {
    use crow_fs::CloudStatus;
    let root = fixture("cloud-palette");
    let note = root.join("notes.txt");
    let prepared = note.clone();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), move |cx| {
        crate::cloud_status::set_test_status(cx, prepared, CloudStatus::NotDownloaded);
    });
    wait_for_cloud(&mut cx, &note, CloudStatus::NotDownloaded);
    click_selector(&mut cx, "row-notes.txt");
    let recorder = cx.update(|_, cx| crate::cloud_commands::recorder(cx));

    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">download now");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(*recorder.calls.lock().unwrap(), vec![format!("download {}", note.display())]);
    assert!(
        cx.update(|_, cx| cx.global::<crate::cloud_status::CloudStatusService>().0.read(cx).status(&note))
            == Some(CloudStatus::Downloading),
        "the row shows Downloading at once, before the system says so"
    );
    assert!(cx.debug_bounds("cloud-badge-downloading").is_some());

    // Remove Download on a placeholder: nothing to do, and it says so.
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">remove download");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(recorder.calls.lock().unwrap().len(), 1, "no evict for a placeholder");
    let message = cx.read(|cx| cx.global::<Operations>().message.as_ref().map(|(text, _)| text.to_string()));
    assert_eq!(message.as_deref(), Some("Nothing selected has a downloaded iCloud copy to remove"));

    // A refused eviction names the item and the reason.
    cx.update(|_, cx| crate::cloud_status::set_test_status(cx, note.clone(), CloudStatus::Downloaded));
    refresh_cloud(&mut cx);
    wait_for_cloud(&mut cx, &note, CloudStatus::Downloaded);
    *recorder.fail.lock().unwrap() = Some("The file couldn’t be saved.".into());
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">remove download");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(recorder.calls.lock().unwrap().last().cloned(), Some(format!("evict {}", note.display())));
    let message = cx.read(|cx| cx.global::<Operations>().message.clone());
    assert_eq!(
        message,
        Some((
            "Couldn't remove the download of 'notes.txt': it has changes that haven't been uploaded yet".into(),
            true
        ))
    );
}

#[gpui::test]
fn icloud_download_of_a_folder_asks_for_each_placeholder_below_it(cx: &mut TestAppContext) {
    use crow_fs::CloudStatus;
    let root = fixture("cloud-folder");
    let folder = root.join("alpha");
    let prepared = folder.clone();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), move |cx| {
        // A folder's own status reads Downloaded even when everything in it is a placeholder.
        crate::cloud_status::set_test_status(cx, prepared, CloudStatus::Downloaded);
    });
    wait_for_cloud(&mut cx, &folder, CloudStatus::Downloaded);
    let recorder = cx.update(|_, cx| crate::cloud_commands::recorder(cx));
    *recorder.placeholders.lock().unwrap() = vec![folder.join("inner/a.bin"), folder.join("b.bin")];
    click_selector(&mut cx, "row-alpha");
    assert!(view.read_with(&cx, |w, cx| {
        let commands = w.pane().read(cx).cloud_commands(cx);
        commands.download_now && commands.remove_download
    }));
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">download now");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    let mut calls = recorder.calls.lock().unwrap().clone();
    calls.sort();
    assert_eq!(
        calls,
        vec![
            format!("download {}", folder.join("b.bin").display()),
            format!("download {}", folder.join("inner/a.bin").display())
        ]
    );
}

/// The checked flag of the context menu's line titled `title`, from the last recorded menu.
fn menu_line_checked(calls: &[crate::effects::Call], title: &str) -> Option<bool> {
    calls.iter().rev().find_map(|call| match call {
        crate::effects::Call::ContextMenu(entries) => entries.iter().find_map(|entry| match entry {
            crow_macos::ContextMenuEntry::Item { title: line, checked, .. } if line == title => Some(*checked),
            _ => None,
        }),
        _ => None,
    })
}

#[gpui::test]
fn keep_downloaded_toggles_from_the_menu_and_palette_and_reads_back(cx: &mut TestAppContext) {
    use crow_fs::CloudStatus;
    let root = fixture("cloud-keep");
    let note = root.join("notes.txt");
    let prepared = note.clone();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), move |cx| {
        crate::cloud_status::set_test_status(cx, prepared, CloudStatus::Downloaded);
    });
    wait_for_cloud(&mut cx, &note, CloudStatus::Downloaded);
    click_selector(&mut cx, "row-notes.txt");
    let recorder = cx.update(|_, cx| crate::cloud_commands::recorder(cx));
    cx.update(|window, cx| assert!(window.is_action_available(&crate::actions::KeepDownloaded, cx)));

    // Off: enabled, not checked.
    effect_calls(&mut cx);
    let at = row_center(&mut cx, "row-notes.txt");
    right_click(&mut cx, at);
    cx.run_until_parked();
    let calls = effect_calls(&mut cx);
    assert_eq!(menu_line_enabled(&calls, "Keep Downloaded"), Some(true), "{calls:?}");
    assert_eq!(menu_line_checked(&calls, "Keep Downloaded"), Some(false));

    // The palette pins it; the cache shows it at once.
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">keep downloaded");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(*recorder.calls.lock().unwrap(), vec![format!("pin {}", note.display())]);
    assert!(view.read_with(&cx, |w, cx| w.pane().read(cx).cloud_commands(cx).kept), "the pin is shown right away");

    // On: checked in the context menu.
    effect_calls(&mut cx);
    let at = row_center(&mut cx, "row-notes.txt");
    right_click(&mut cx, at);
    cx.run_until_parked();
    let calls = effect_calls(&mut cx);
    assert_eq!(menu_line_checked(&calls, "Keep Downloaded"), Some(true), "{calls:?}");

    // The same command now unpins.
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">keep downloaded");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(recorder.calls.lock().unwrap().last().cloned(), Some(format!("unpin {}", note.display())));
    assert!(!view.read_with(&cx, |w, cx| w.pane().read(cx).cloud_commands(cx).kept));

    // A mark that did not take is named, and the state stays off.
    *recorder.fail.lock().unwrap() = Some("the mark did not take effect".into());
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">keep downloaded");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    let message = cx.read(|cx| cx.global::<Operations>().message.clone());
    assert_eq!(message, Some(("Couldn't keep downloaded 'notes.txt': the mark did not take effect".into(), true)));
    assert!(!view.read_with(&cx, |w, cx| w.pane().read(cx).cloud_commands(cx).kept));

    // A local file offers nothing.
    cx.update(|_, cx| crate::cloud_status::set_test_status(cx, note.clone(), CloudStatus::Local));
    refresh_cloud(&mut cx);
    wait_for_cloud(&mut cx, &note, CloudStatus::Local);
    cx.run_until_parked();
    cx.update(|window, cx| assert!(!window.is_action_available(&crate::actions::KeepDownloaded, cx)));
}

#[gpui::test]
fn a_folder_download_shows_its_count_in_the_bottom_bar_until_the_files_are_in(cx: &mut TestAppContext) {
    use crow_fs::CloudStatus;
    let root = fixture("cloud-folder-bar");
    let folder = root.join("alpha");
    let prepared = folder.clone();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), move |cx| {
        crate::cloud_status::set_test_status(cx, prepared, CloudStatus::Downloaded);
    });
    wait_for_cloud(&mut cx, &folder, CloudStatus::Downloaded);
    let recorder = cx.update(|_, cx| crate::cloud_commands::recorder(cx));
    *recorder.placeholders.lock().unwrap() = vec![folder.join("a.bin"), folder.join("b.bin"), folder.join("c.bin")];
    click_selector(&mut cx, "row-alpha");
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">download now");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(recorder.calls.lock().unwrap().len(), 3);
    assert!(cx.debug_bounds("bar-downloading").is_none(), "a quick download never shows the line");

    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("bar-downloading").is_some(), "after the short delay the line shows");
    assert_eq!(crate::bottom_bar::downloading_label(3).as_ref(), "Downloading 3 items");
    cx.update(|_, cx| assert_eq!(crate::cloud_commands::downloading(cx), Some(3)));

    // The count follows the files as they arrive.
    *recorder.remaining.lock().unwrap() = Some(1);
    cx.executor().advance_clock(Duration::from_millis(1100));
    cx.run_until_parked();
    cx.update(|_, cx| assert_eq!(crate::cloud_commands::downloading(cx), Some(1)));
    assert_eq!(crate::bottom_bar::downloading_label(1).as_ref(), "Downloading 1 item");

    // Everything in: the line goes away.
    *recorder.remaining.lock().unwrap() = Some(0);
    cx.executor().advance_clock(Duration::from_millis(1100));
    cx.run_until_parked();
    settle(&view, &mut cx);
    cx.update(|_, cx| assert_eq!(crate::cloud_commands::downloading(cx), None));
    assert!(cx.debug_bounds("bar-downloading").is_none());
}

#[gpui::test]
fn info_file_shows_its_size(cx: &mut TestAppContext) {
    let root = fixture("info-file");
    let (view, mut cx) = open(cx, &root);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.reveal(root.join("notes.txt"), cx));
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-i");
    settle(&view, &mut cx);
    let label = view.read_with(&cx, |w, cx| w.info.read(cx).label(cx));
    assert!(label.starts_with("Info: notes.txt"), "{label}");
    assert!(label.contains("6 bytes"), "{label}");
}

#[gpui::test]
fn info_shows_the_cloud_status_and_speaks_it(cx: &mut TestAppContext) {
    use crow_fs::CloudStatus;
    let root = fixture("info-cloud");
    let note = root.join("notes.txt");
    let prepared = note.clone();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), move |cx| {
        crate::cloud_status::set_test_status(cx, prepared, CloudStatus::NotDownloaded);
    });
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.reveal(note.clone(), cx));
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-i");
    settle(&view, &mut cx);
    wait_for_cloud(&mut cx, &note, CloudStatus::NotDownloaded);
    for _ in 0..400 {
        cx.run_until_parked();
        let label = view.read_with(&cx, |w, cx| w.info.read(cx).label(cx));
        if label.contains("not downloaded from iCloud") {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let label = view.read_with(&cx, |w, cx| w.info.read(cx).label(cx));
    assert!(label.contains("not downloaded from iCloud"), "{label}");

    cx.update(|_, cx| crate::cloud_status::set_test_status(cx, note.clone(), CloudStatus::Downloading));
    cx.update(|_, cx| {
        let service = cx.global::<crate::cloud_status::CloudStatusService>().0.clone();
        service.update(cx, |service, cx| service.force_refresh(cx));
    });
    wait_for_cloud(&mut cx, &note, CloudStatus::Downloading);
    for _ in 0..400 {
        cx.run_until_parked();
        let label = view.read_with(&cx, |w, cx| w.info.read(cx).label(cx));
        if label.contains("downloading from iCloud") {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let label = view.read_with(&cx, |w, cx| w.info.read(cx).label(cx));
    assert!(label.contains("downloading from iCloud"), "{label}");
}

#[gpui::test]
fn info_package_is_not_a_folder(cx: &mut TestAppContext) {
    let root = fixture("info-package");
    std::fs::create_dir_all(root.join("Safari.app")).expect("create package");
    let (view, mut cx) = open(cx, &root);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.reveal(root.join("Safari.app"), cx));
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-i");
    settle(&view, &mut cx);
    let label = view.read_with(&cx, |w, cx| w.info.read(cx).label(cx));
    assert!(label.to_lowercase().contains("application"), "{label}");
    assert!(!label.contains("Folder"), "a package is not a folder: {label}");
}

#[gpui::test]
fn info_multi_selection_without_a_common_parent(cx: &mut TestAppContext) {
    use crate::info_pane::InfoTarget;
    let root = fixture("info-mixed-parent");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("shift-down");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-i");
    settle(&view, &mut cx);

    let target = view.read_with(&cx, |w, cx| w.info.read(cx).target().cloned()).expect("target");
    let InfoTarget::Many(summary) = target else { panic!("a multi-selection is a summary") };
    assert_eq!(summary.count, 2);
    assert_eq!(summary.parent, None, "the folder and its child have different parents");
    assert_eq!(summary.kind.as_deref(), Some("Folder"), "both are folders");
}

#[gpui::test]
fn info_shows_in_column_view(cx: &mut TestAppContext) {
    use crate::info_pane::InfoTab;
    let root = fixture("info-columns");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-i");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview-column").is_some(), "the last column is the Info tab");
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Info);
    let label = view.read_with(&cx, |w, cx| w.info.read(cx).label(cx));
    assert!(label.starts_with("Info: alpha, Folder"), "{label}");
}

#[gpui::test]
fn palette_show_info_opens_the_info_tab(cx: &mut TestAppContext) {
    use crate::info_pane::InfoTab;
    let root = fixture("info-palette");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);
    cx.simulate_input(">show info");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Info);
    assert!(cx.debug_bounds("preview").is_some());
}

#[gpui::test]
fn info_search_result_target(cx: &mut TestAppContext) {
    use crate::info_pane::{InfoTab, InfoTarget};
    let root = fixture("info-search");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    wait_for_preview(&view, &mut cx, &root.join("notes.txt"));
    cx.simulate_keystrokes("cmd-i");
    settle(&view, &mut cx);

    let target = view.read_with(&cx, |w, cx| w.info.read(cx).target().cloned()).expect("target");
    let InfoTarget::Single { entry, .. } = target else { panic!("one result") };
    assert_eq!(entry.path, root.join("notes.txt"));
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Info);
}

#[gpui::test]
fn info_opens_in_a_narrow_search(cx: &mut TestAppContext) {
    use crate::info_pane::InfoTab;
    let root = fixture("info-narrow-search");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_resize(gpui::size(px(640.), px(800.)));
    cx.run_until_parked();
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    wait_for_preview(&view, &mut cx, &root.join("notes.txt"));
    assert!(cx.debug_bounds("preview").is_none(), "a narrow search hides the column by default");
    let row_before = cx.debug_bounds("search-row-0").expect("result row");

    cx.simulate_keystrokes("cmd-i");
    settle(&view, &mut cx);
    let column = cx.debug_bounds("preview").expect("⌘I shows the column in a narrow search");
    assert_eq!(view.read_with(&cx, |w, cx| w.info.read(cx).tab()), InfoTab::Info);
    let row_after = cx.debug_bounds("search-row-0").expect("result row");
    assert_eq!(row_after.size.width, row_before.size.width, "the overlay does not squeeze the results");
    assert!(column.left() < row_after.right(), "the column floats over the results");

    cx.simulate_keystrokes("cmd-shift-p");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("preview").is_none(), "⇧⌘P hides the explicit column");
}

#[gpui::test]
fn info_sidebar_target_and_where_link(cx: &mut TestAppContext) {
    use crate::info_pane::InfoTarget;
    let root = fixture("info-sidebar");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-i");
    settle(&view, &mut cx);
    // Walk into alpha so the sidebar's current row and the Info target are alpha.
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    // The sidebar starts on Home; walk to the Recent row for alpha.
    let alpha = root.join("alpha");
    for _ in 0..20 {
        if view.read_with(&cx, |w, cx| w.sidebar.read(cx).cursor_path(cx)).as_deref() == Some(alpha.as_path()) {
            break;
        }
        cx.simulate_keystrokes("down");
        settle(&view, &mut cx);
    }

    let target = view.read_with(&cx, |w, cx| w.info.read(cx).target().cloned()).expect("target");
    let InfoTarget::Single { entry, items } = target else { panic!("a sidebar folder") };
    assert_eq!(entry.path, alpha);
    assert_eq!(entry.name, "alpha");
    assert!(items.is_some(), "the center lists alpha");

    let where_link = cx.debug_bounds("info-where").expect("Where link");
    cx.simulate_click(where_link.center(), Default::default());
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root, "Where navigates to the folder's parent");
}

#[gpui::test]
fn show_preview_false_in_settings_hides_it(cx: &mut TestAppContext) {
    let root = fixture("preview-setting");
    let (view, mut cx) = open(cx, &root);
    let text = std::fs::read_to_string(config_dir(&cx).join("settings.toml")).expect("settings file");
    assert!(text.contains("show_preview = true"), "the documented default: {text}");
    write_config(&view, &mut cx, "settings.toml", &text.replace("show_preview = true", "show_preview = false"));
    assert!(cx.debug_bounds("preview").is_none(), "live reload hides the preview");
    let focus = cx.update(|_, cx| cx.global::<Ui>().settings.show_preview);
    assert!(!focus);
}

#[gpui::test]
fn palette_find_opens_search(cx: &mut TestAppContext) {
    let root = fixture("palette-find");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    cx.simulate_input(">find");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();

    assert!(view.read_with(&cx, |w, _| w.palette.is_none()), "the palette closes");
    let focus =
        view.read_with(&cx, |w, cx| w.search.as_ref().expect("Find… opens search").read(cx).input_focus_handle(cx));
    assert!(cx.update(|window, _| focus.is_focused(window)), "focus is in the search field");
}

#[gpui::test]
fn palette_copy_path_copies_the_selection(cx: &mut TestAppContext) {
    let root = fixture("palette-copy-path");
    let (_view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    cx.simulate_input(">copy path");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let text = cx.read(|cx| crate::effects::recording(cx).and_then(|recorder| recorder.text()));
    assert_eq!(text, Some(root.join("beta").display().to_string()), "the palette ran Copy Path");
}

#[gpui::test]
fn plain_keys_stay_in_every_text_field(cx: &mut TestAppContext) {
    use crate::actions::{CopyFiles, CutFiles, MoveToTrash, PasteFiles, QuickLook, Rename, SelectAll, StartFilter};

    let root = fixture("plain-keys");
    let (view, mut cx) = open(cx, &root);
    // simulate_input skips AppKit's menu equivalents, so the real guard is that no list
    // action is on the focus path: a disabled menu item lets its plain key through.
    fn list_actions_off(field: &str, cx: &mut VisualTestContext) {
        for (action, name) in [
            (&StartFilter as &dyn gpui::Action, "Filter This Folder"),
            (&QuickLook, "Quick Look"),
            (&Rename, "Rename"),
            (&MoveToTrash, "Move to Trash"),
        ] {
            assert!(!action_available(action, cx), "{field}: {name} is off the path");
        }
    }

    // Rename: the list's actions must be off the focus path so AppKit passes plain keys through.
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(pane(&view, &cx).read_with(&cx, |p, _| p.is_renaming()), "Return starts rename");
    cx.simulate_input("a/b c");
    let (name, filtering) = pane(&view, &cx).read_with(&cx, |p, cx| (p.rename_text(cx), p.is_filtering()));
    assert_eq!(name.as_deref(), Some("a/b c"), "slash and space land in the name");
    assert!(!filtering, "slash did not start the filter");
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "space did not open Quick Look");
    list_actions_off("rename", &mut cx);
    assert!(action_available(&CopyFiles, &mut cx), "the field handles Copy");
    assert!(action_available(&CutFiles, &mut cx), "the field handles Cut");
    assert!(action_available(&PasteFiles, &mut cx), "the field handles Paste");
    assert!(action_available(&SelectAll, &mut cx), "the field handles Select All");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.is_renaming()), "Return ends the rename");
    settle(&view, &mut cx);

    // Filter field.
    cx.simulate_keystrokes("/");
    cx.run_until_parked();
    cx.simulate_input("a/b c");
    let text = pane(&view, &cx).read_with(&cx, |p, cx| p.filter_text(cx));
    assert_eq!(text.as_deref(), Some("a/b c"), "slash and space land in the filter");
    list_actions_off("filter", &mut cx);
    cx.simulate_keystrokes("escape");

    // Go to Folder (the palette on a path).
    cx.simulate_keystrokes("cmd-shift-g");
    cx.run_until_parked();
    cx.simulate_input("/ ");
    let text = view
        .read_with(&cx, |w, cx| w.palette.as_ref().map(|p| p.input.read(cx).text().to_owned()))
        .expect("Go to Folder stays open");
    assert!(text.ends_with("/ "), "slash and space land in Go to Folder, got {text:?}");
    list_actions_off("Go to Folder", &mut cx);
    cx.simulate_keystrokes("escape");

    // Search field.
    cx.simulate_keystrokes("cmd-f");
    cx.run_until_parked();
    cx.simulate_input("/ ");
    let text = view.read_with(&cx, |w, cx| w.search.as_ref().expect("search open").read(cx).query_text(cx));
    assert_eq!(text, "/ ", "slash and space land in the search field");
    assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.is_filtering()), "search did not start the filter");
    list_actions_off("search", &mut cx);
    cx.simulate_keystrokes("escape");

    // Palette field.
    cx.simulate_keystrokes("cmd-k");
    cx.run_until_parked();
    cx.simulate_input("/ ");
    let text = view.read_with(&cx, |w, cx| w.palette.as_ref().expect("palette open").input.read(cx).text().to_owned());
    assert_eq!(text, "/ ", "slash and space land in the palette");
    list_actions_off("palette", &mut cx);
    cx.simulate_keystrokes("escape");
}

#[gpui::test]
fn cmd_z_in_a_text_field_undoes_typing_not_files(cx: &mut TestAppContext) {
    let root = fixture("field-undo");
    let (view, mut cx) = open(cx, &root);
    // A file operation to (wrongly) undo: trash notes.txt.
    cx.simulate_keystrokes("down down cmd-backspace");
    settle(&view, &mut cx);
    assert!(!root.join("notes.txt").exists());

    // Rename beta: the trash selected the previous row (beta), so it is already the cursor.
    cx.simulate_keystrokes("down down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_input("gamma");
    cx.simulate_keystrokes("backspace backspace");
    let name = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, cx| p.rename_text(cx));
    assert_eq!(name(&cx).as_deref(), Some("gam"));

    cx.simulate_keystrokes("cmd-z");
    assert_eq!(name(&cx).as_deref(), Some("gamma"), "undo takes back the deletions as one step");
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(name(&cx).as_deref(), Some("beta"), "undo takes back the typing as one step");
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(name(&cx).as_deref(), Some("beta"), "nothing left to undo in the field");
    cx.simulate_keystrokes("cmd-shift-z");
    assert_eq!(name(&cx).as_deref(), Some("gamma"), "redo brings the typing back");
    settle(&view, &mut cx);
    assert!(!root.join("notes.txt").exists(), "the trash was never undone");
    cx.simulate_keystrokes("escape");

    // The same in the filter field, with the menu's Undo action.
    cx.simulate_keystrokes("/");
    cx.run_until_parked();
    cx.simulate_input("al");
    cx.dispatch_action(crate::actions::Undo);
    let text = pane(&view, &cx).read_with(&cx, |p, cx| p.filter_text(cx));
    assert_eq!(text.as_deref(), Some(""), "Edit ▸ Undo undoes the filter text");
    settle(&view, &mut cx);
    assert!(!root.join("notes.txt").exists(), "the trash was never undone");
    cx.simulate_keystrokes("escape");

    // Back in the list, ⌘Z undoes the file operation again.
    cx.simulate_keystrokes("cmd-z");
    settle(&view, &mut cx);
    assert!(root.join("notes.txt").exists(), "list ⌘Z undoes the trash");
}

/// Set `motion` in the test's settings.toml and reload, as a user would.
fn set_motion(cx: &mut VisualTestContext, mode: &str) {
    cx.update(|_, cx| {
        let dir = cx.global::<crate::ui::Ui>().config_dir.clone();
        std::fs::write(dir.join("settings.toml"), format!("motion = \"{mode}\"\n")).expect("write settings");
        crate::ui::reload_config(cx);
    });
    // The reload reads the file in the background.
    cx.run_until_parked();
}

fn trash_in_mode(mode: &str, cx: &mut TestAppContext) {
    let root = fixture(&format!("trash-{mode}"));
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, mode);
    cx.simulate_keystrokes("down down"); // notes.txt
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
    cx.simulate_keystrokes("cmd-backspace");
    settle(&view, &mut cx);
    assert!(!root.join("notes.txt").exists(), "{mode}: trashed");
    assert!(!names(&view, &cx).contains(&"notes.txt".to_owned()), "{mode}: gone from the list");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"), "{mode}: the previous row is selected, as in Finder");
    assert!(pane(&view, &cx).read_with(&cx, |pane, cx| pane.error(cx).is_none()), "{mode}: no error");
}

#[gpui::test]
fn trash_in_off_motion_leaves_the_listing(cx: &mut TestAppContext) {
    trash_in_mode("off", cx);
}

#[gpui::test]
fn trash_in_low_motion_leaves_the_listing(cx: &mut TestAppContext) {
    trash_in_mode("low", cx);
}

#[gpui::test]
fn trash_in_full_motion_leaves_the_listing(cx: &mut TestAppContext) {
    trash_in_mode("full", cx);
}

#[gpui::test]
fn trash_in_full_motion_in_columns_leaves_the_listing(cx: &mut TestAppContext) {
    let root = fixture("trash-full-columns");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down down cmd-backspace");
    settle(&view, &mut cx);
    assert!(!root.join("notes.txt").exists(), "trashed from the column");
    assert!(!names(&view, &cx).contains(&"notes.txt".to_owned()), "gone from the column");
    assert!(pane(&view, &cx).read_with(&cx, |pane, cx| pane.error(cx).is_none()), "no error");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"), "the previous row is selected, as in Finder");
    cx.simulate_keystrokes("up");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "↑ moves from the selected row");
}

#[gpui::test]
fn trashing_a_middle_row_selects_the_next_row(cx: &mut TestAppContext) {
    let root = fixture("trash-middle-next");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down"); // beta
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"));
    cx.simulate_keystrokes("cmd-backspace");
    settle(&view, &mut cx);
    assert!(!root.join("beta").exists(), "trashed");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "the next row");
    assert_eq!(selected_names(&view, &cx), ["notes.txt"], "only the next row");
}

#[gpui::test]
fn trashing_a_multi_selection_selects_the_row_after_it(cx: &mut TestAppContext) {
    let root = fixture("trash-multi-next");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("shift-down"); // alpha and beta, cursor beta
    assert_eq!(selected_names(&view, &cx), ["alpha", "beta"]);
    cx.simulate_keystrokes("cmd-backspace");
    settle(&view, &mut cx);
    assert!(!root.join("alpha").exists() && !root.join("beta").exists(), "both trashed");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "the row after the selection");
    assert_eq!(selected_names(&view, &cx), ["notes.txt"], "only the next row");
}

#[gpui::test]
fn trash_three_items_in_full_motion(cx: &mut TestAppContext) {
    let root = fixture("trash-three");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    cx.simulate_keystrokes("cmd-a cmd-backspace");
    settle(&view, &mut cx);
    assert!(names(&view, &cx).is_empty(), "all three rows left the list");
    assert!(!root.join("alpha").exists() && !root.join("beta").exists() && !root.join("notes.txt").exists());
}

#[gpui::test]
fn trash_five_hundred_items_in_full_motion(cx: &mut TestAppContext) {
    let root = TestRoot::new("crow-app-trash-500-");
    for i in 0..500 {
        std::fs::write(root.join(format!("file-{i:03}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    cx.simulate_keystrokes("cmd-a cmd-backspace");
    settle(&view, &mut cx);
    assert!(names(&view, &cx).is_empty(), "all 500 rows left the list");
    assert!(!root.join("file-000.txt").exists() && !root.join("file-499.txt").exists());
    assert!(pane(&view, &cx).read_with(&cx, |pane, cx| pane.error(cx).is_none()), "no error");
}

#[gpui::test]
fn trash_and_undo(cx: &mut TestAppContext) {
    let root = fixture("trash");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down down"); // notes.txt
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
    cx.simulate_keystrokes("cmd-backspace");
    settle(&view, &mut cx);
    assert!(!root.join("notes.txt").exists());
    assert!(!names(&view, &cx).contains(&"notes.txt".to_owned()));
    cx.simulate_keystrokes("cmd-z");
    settle(&view, &mut cx);
    assert_eq!(std::fs::read_to_string(root.join("notes.txt")).ok().as_deref(), Some("hello\n"), "undo puts it back");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "…and selects it");
}

#[gpui::test]
fn duplicate_and_paste_into_another_folder(cx: &mut TestAppContext) {
    let root = fixture("dup");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down down cmd-d");
    settle(&view, &mut cx);
    assert!(root.join("notes copy.txt").exists());
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes copy.txt"), "the duplicate is selected");

    cx.simulate_keystrokes("cmd-c up up up cmd-down"); // copy, then into alpha
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
    cx.simulate_keystrokes("cmd-v");
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes copy.txt").exists(), "pasted into the folder you are in");
    assert!(root.join("notes copy.txt").exists(), "copy leaves the original");
}

/// H4 #25: a 100k-file copy is ~10 MB of file URLs. Pasting it into the palette
/// used to reshape the whole field and score the folder with the whole query.
#[gpui::test]
fn a_huge_paste_into_the_palette_stays_quick(cx: &mut TestAppContext) {
    let root = fixture("huge-paste");
    let (_view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-shift-g");
    let text = "a".repeat(10_000_000);
    cx.update(|_, cx| crate::effects::write_text(text, cx));
    let started = Instant::now();
    cx.simulate_keystrokes("cmd-v");
    let elapsed = started.elapsed();
    // A debug build on a shared runner: the bound only has to separate "truncated"
    // from "reshaped 10 MB", which takes seconds.
    assert!(elapsed < Duration::from_secs(2), "a 10 MB paste took {elapsed:?}");
}

/// H4 #25: a huge path query must not shape a multi-MB missing-path label.
#[gpui::test]
fn a_huge_path_query_stays_quick(cx: &mut TestAppContext) {
    let root = fixture("huge-path");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-shift-g");
    let huge = format!("/nope-{}/x", "a".repeat(10_000_000));
    let started = Instant::now();
    view.update(&mut cx, |view, cx| view.refresh_palette(&huge, cx));
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(2), "a 10 MB path query took {elapsed:?}");
}

#[gpui::test]
fn conflicts_ask_first_and_keep_both_by_default(cx: &mut TestAppContext) {
    let root = fixture("conflict");
    std::fs::write(root.join("alpha/notes.txt"), "already here").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down down cmd-c up up cmd-down cmd-v");
    settle(&view, &mut cx);
    assert!(sheet_open(&view, &cx), "a conflict opens a sheet instead of overwriting");
    assert_eq!(std::fs::read_to_string(root.join("alpha/notes.txt")).ok().as_deref(), Some("already here"));
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(!sheet_open(&view, &cx));
    assert_eq!(std::fs::read_to_string(root.join("alpha/notes 2.txt")).ok().as_deref(), Some("hello\n"));
    assert_eq!(std::fs::read_to_string(root.join("alpha/notes.txt")).ok().as_deref(), Some("already here"));
}

fn second_window(cx: &mut VisualTestContext, dir: &Path) -> (Entity<CrowWindow>, VisualTestContext) {
    let handle =
        cx.update(|_, cx| crate::window::open(dir.to_path_buf(), false, None, cx)).expect("open a second window");
    let mut second = VisualTestContext::from_window(handle.into(), cx);
    let view = handle.root(&mut second).expect("second root view");
    (view, second)
}

fn copy_request(paths: &[PathBuf], into: PathBuf) -> Request {
    Request::Copy { paths: Arc::from(paths.to_vec()), into }
}

fn conflict_at(engine: JobId, attempt: u32, target: PathBuf) -> Conflict {
    Conflict {
        key: ConflictKey { job_id: engine, item_index: 0, attempt },
        source: PathBuf::from("/tmp/crow-source"),
        target,
        observed: FileIdentity {
            dev: 1,
            ino: 2,
            kind: EntryKind::File,
            size: 1,
            mtime: 0,
            mtime_nsec: 0,
            ctime: 0,
            ctime_nsec: 0,
        },
        previous: None,
        reason: ConflictReason::Exists,
        choices: [Resolution::KeepBoth, Resolution::Replace, Resolution::Skip],
        policy: None,
        auto: None,
    }
}

#[gpui::test]
fn transfers_queue_in_submission_order_and_activity_is_app_wide(cx: &mut TestAppContext) {
    let root = fixture("queue-order");
    let (view_a, mut cx_a) = open(cx, &root);
    cx_a.update(|_, cx| cx.global_mut::<Operations>().test_hold_planning = true);
    let notes = root.join("notes.txt");
    for into in [root.join("beta"), root.join("alpha/inner")] {
        view_a.update_in(&mut cx_a, |this, window, cx| {
            this.run_request(copy_request(std::slice::from_ref(&notes), into.clone()), window, cx);
        });
    }
    let (phase, queued) = cx_a.read(|cx| {
        let ops = cx.global::<Operations>();
        (ops.active.as_ref().map(|active| active.phase), ops.queue.len())
    });
    assert_eq!(phase, Some(crate::operations::JobPhase::Planning), "the first request plans");
    assert_eq!(queued, 1, "the second waits instead of planning");

    let (view_b, mut cx_b) = second_window(&mut cx_a, &root);
    assert_eq!(cx_b.read(|cx| cx.global::<Operations>().queue.len()), 1, "the queue is app-wide");
    view_b.update(&mut cx_b, |this, cx| {
        this.info.update(cx, |info, cx| {
            info.set_visible(true, cx);
            info.set_tab(crate::info_pane::InfoTab::Activity, cx);
        });
        cx.notify();
    });
    cx_b.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let (active_id, queued_id) = cx_b.read(|cx| {
        let ops = cx.global::<Operations>();
        (ops.active.as_ref().expect("a head").id, ops.queue.front().expect("one waiting").id)
    });
    let active_row: &'static str = format!("activity-active-{}", active_id.0).leak();
    let queued_row: &'static str = format!("activity-queued-{}", queued_id.0).leak();
    let active_row = cx_b.debug_bounds(active_row).expect("the active job is listed");
    let queued_row = cx_b.debug_bounds(queued_row).expect("the queued job is listed");
    assert!(active_row.origin.y < queued_row.origin.y, "active jobs come before queued ones");

    cx_b.update(|_, cx| crate::operations::release_planning(cx));
    settle(&view_a, &mut cx_a);
    assert!(root.join("beta/notes.txt").exists());
    assert!(root.join("alpha/inner/notes.txt").exists());
    let log: Vec<String> =
        cx_a.read(|cx| cx.global::<Operations>().log.iter().map(|entry| entry.record.label.clone()).collect());
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(log[0].ends_with("to beta"), "submission order is kept: {log:?}");
    assert!(log[1].ends_with("to inner"), "submission order is kept: {log:?}");
}

#[gpui::test]
fn closing_the_origin_window_rehosts_a_conflict(cx: &mut TestAppContext) {
    let root = fixture("cross-conflict");
    std::fs::write(root.join("alpha/notes.txt"), "already here").expect("create fixture");
    let (view_a, mut cx_a) = open(cx, &root);
    let (view_b, mut cx_b) = second_window(&mut cx_a, &root);
    view_a.update_in(&mut cx_a, |this, window, cx| {
        this.run_request(copy_request(&[root.join("notes.txt")], root.join("alpha")), window, cx);
    });
    settle(&view_a, &mut cx_a);
    let (job, key) = cx_a.read(|cx| {
        let prompt = cx.global::<Operations>().prompt.clone().expect("a conflict waits");
        (prompt.job, prompt.key())
    });
    assert!(
        view_a.read_with(&cx_a, |this, _| matches!(this.sheet, Some(Sheet::Conflict { .. }))),
        "the origin window shows the sheet"
    );

    // A is not the last window, so it closes while the job keeps waiting; the
    // prompt is re-hosted in B.
    assert!(cx_a.simulate_close(), "a non-last window closes without asking");
    view_a.update_in(&mut cx_a, |_, window, _| window.remove_window());
    cx_b.run_until_parked();
    assert_eq!(cx_b.update(|_, cx| cx.windows().len()), 1, "A closed, B stayed");
    assert!(
        view_b.read_with(&cx_b, |this, _| matches!(this.sheet, Some(Sheet::Conflict { .. }))),
        "the surviving window shows the waiting conflict"
    );

    // Dismissing keeps the job waiting; Activity brings the sheet back.
    cx_b.simulate_keystrokes("escape");
    cx_b.run_until_parked();
    assert!(!view_b.read_with(&cx_b, |this, _| matches!(this.sheet, Some(Sheet::Conflict { .. }))));
    assert!(cx_b.read(|cx| cx.global::<Operations>().prompt.is_some()), "the job is still waiting");
    view_b.update(&mut cx_b, |this, cx| {
        this.info.update(cx, |info, cx| {
            info.set_visible(true, cx);
            info.set_tab(crate::info_pane::InfoTab::Activity, cx);
        });
        cx.notify();
    });
    cx_b.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let resolve: &'static str = format!("activity-resolve-{}", job.0).leak();
    assert!(cx_b.debug_bounds(resolve).is_some(), "Activity offers Resolve");
    click_selector(&mut cx_b, resolve);
    cx_b.run_until_parked();
    assert!(
        view_b.read_with(&cx_b, |this, _| matches!(this.sheet, Some(Sheet::Conflict { .. }))),
        "Resolve reopens the sheet"
    );
    cx_b.simulate_keystrokes("escape cmd-alt-l cmd-alt-l tab");
    let resolve_focus = view_b.read_with(&cx_b, |this, _| this.activity_controls[&("activity-resolve", job.0)].clone());
    assert!(cx_b.update(|window, _| resolve_focus.is_focused(window)), "Tab reaches Resolve");
    cx_b.simulate_keystrokes("space");
    // Div buttons synthesize a click on release. simulate_keystrokes sends only down.
    let keystroke = cx_b.read(|cx| gpui::Keystroke::parse_with_os("space", cx.platform_info().os).unwrap());
    cx_b.simulate_event(gpui::KeyUpEvent { keystroke });
    cx_b.run_until_parked();
    assert!(
        view_b.read_with(&cx_b, |this, _| matches!(this.sheet, Some(Sheet::Conflict { .. }))),
        "the keyboard can reach and activate Resolve"
    );

    let stale = ConflictKey { attempt: key.attempt + 1, ..key };
    assert!(
        !cx_b.cx.update(|cx| crate::operations::resolve_prompt(job, stale, Resolution::KeepBoth, false, cx)),
        "an obsolete attempt is ignored"
    );
    assert!(cx_b.read(|cx| cx.global::<Operations>().prompt.is_some()), "the current prompt stays");
    cx_b.simulate_keystrokes("tab tab enter");
    assert!(
        view_b.read_with(&cx_b, |this, _| matches!(
            this.sheet,
            Some(Sheet::Conflict { choice: Resolution::Replace, .. })
        )),
        "Enter selects the focused option and leaves the sheet open"
    );
    cx_b.simulate_keystrokes("shift-tab enter shift-tab enter");
    assert!(cx_b.read(|cx| cx.global::<Operations>().prompt.is_none()), "the current attempt is accepted");
    settle(&view_b, &mut cx_b);
    assert_eq!(
        std::fs::read_to_string(root.join("alpha/notes.txt")).ok().as_deref(),
        Some("already here"),
        "Keep Both leaves the original"
    );
    assert!(root.join("alpha/notes 2.txt").exists(), "the copy landed under a free name");
}

#[gpui::test]
fn a_result_after_navigation_does_not_move_the_new_selection(cx: &mut TestAppContext) {
    let root = fixture("late-result");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<Operations>().test_hold_planning = true);
    view.update_in(&mut cx, |this, window, cx| {
        this.run_request(copy_request(&[root.join("notes.txt")], root.join("beta")), window, cx);
    });
    // The request was submitted from the root; the tab moves to the copy's target
    // folder before the job finishes.
    let beta = root.join("beta");
    view.update(&mut cx, |this, cx| {
        this.pane().update(cx, |pane, cx| pane.navigate(beta.clone(), cx));
    });

    cx.update(|_, cx| crate::operations::release_planning(cx));
    settle(&view, &mut cx);
    assert!(root.join("beta/notes.txt").exists(), "the copy still happened");
    assert_ne!(
        selected(&view, &cx).as_deref(),
        Some("notes.txt"),
        "a result from the old surface does not move the new tab's selection"
    );
    assert_eq!(cx.read(|cx| cx.global::<Operations>().undo_stack.len()), 1, "the finished job is undoable");
}

#[gpui::test]
fn returning_to_a_folder_does_not_restore_a_queued_jobs_origin(cx: &mut TestAppContext) {
    let root = fixture("revisited-origin");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<Operations>().test_hold_planning = true);
    view.update_in(&mut cx, |this, window, cx| {
        this.run_request(Request::Duplicate { paths: Arc::from([root.join("notes.txt")]) }, window, cx);
        this.pane().update(cx, |pane, cx| {
            pane.navigate(root.join("beta"), cx);
            pane.navigate(root.path.clone(), cx);
        });
    });
    cx.update(|_, cx| crate::operations::release_planning(cx));
    settle(&view, &mut cx);
    assert!(root.join("notes copy.txt").exists(), "the duplicate still commits");
    assert_ne!(selected(&view, &cx).as_deref(), Some("notes copy.txt"));
}

#[gpui::test]
fn emptying_a_fixture_trash_releases_the_queue_after_the_origin_closes(app: &mut TestAppContext) {
    let root = fixture("empty-trash-origin");
    let trash = root.join("test-trash");
    std::fs::create_dir(&trash).unwrap();
    std::fs::write(trash.join("item"), "disposable fixture").unwrap();
    let (view_a, mut cx_a) = open(app, &root);
    let (view_b, mut cx_b) = second_window(&mut cx_a, &root);
    view_a.update_in(&mut cx_a, |this, window, cx| {
        this.sheet = Some(Sheet::ConfirmEmptyTrash {
            folders: vec![trash.clone()],
            finder: false,
            focus: cx.focus_handle(),
            buttons: vec![cx.focus_handle(), cx.focus_handle()],
        });
        this.confirm_sheet(window, cx);
        assert_eq!(cx.global::<Operations>().maintenance, Some(crate::operations::Maintenance::EmptyTrash));
        crate::operations::enqueue(copy_request(&[root.join("notes.txt")], root.join("beta")), None, cx);
        window.remove_window();
    });
    settle(&view_b, &mut cx_b);
    assert!(!trash.join("item").exists());
    assert!(root.join("beta/notes.txt").exists(), "the waiting transfer starts after Empty Trash finishes");
    assert!(cx_b.read(|cx| cx.global::<Operations>().is_idle()));
}

#[gpui::test]
fn a_paused_head_keeps_the_queue_and_activity_actions_follow_it(cx: &mut TestAppContext) {
    let root = fixture("paused-queue");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| {
        crate::operations::test_active_in(
            cx,
            copy_request(&[root.join("notes.txt")], root.join("beta")),
            crate::operations::JobPhase::Paused,
            crow_fs::ops::Progress { done_items: 1, total_items: 4, total_bytes: 0, ..Default::default() },
        );
    });
    cx.update(|_, cx| {
        crate::operations::enqueue(copy_request(&[root.join("notes.txt")], root.join("alpha")), None, cx)
    });
    assert_eq!(cx.read(|cx| cx.global::<Operations>().queue.len()), 1, "later work waits behind a paused head");

    cx.update(|_, cx| crate::operations::resume_active(cx));
    assert_eq!(
        cx.read(|cx| cx.global::<Operations>().active.as_ref().map(|active| active.phase)),
        Some(crate::operations::JobPhase::Running)
    );

    // A paused request that the worker has not acknowledged is released in place.
    cx.update(|_, cx| {
        if let Some(active) = cx.global_mut::<Operations>().active.as_mut() {
            active.phase = crate::operations::JobPhase::PauseRequested;
        }
    });
    cx.update(|_, cx| crate::operations::resume_active(cx));
    assert_eq!(
        cx.read(|cx| cx.global::<Operations>().active.as_ref().map(|active| active.phase)),
        Some(crate::operations::JobPhase::Running)
    );

    view.update(&mut cx, |this, cx| {
        this.info.update(cx, |info, cx| {
            info.set_visible(true, cx);
            info.set_tab(crate::info_pane::InfoTab::Activity, cx);
        });
        cx.notify();
    });
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let queued_id = cx.read(|cx| cx.global::<Operations>().queue.front().expect("one waiting").id);
    cx.update(|_, cx| crate::operations::cancel_queued(queued_id, cx));
    assert!(cx.read(|cx| cx.global::<Operations>().queue.is_empty()));
    assert!(cx.read(|cx| cx.global::<Operations>().log.iter().any(|entry| entry.cancelled)));
    assert!(cx.read(|cx| cx.global::<Operations>().undo_stack.is_empty()), "a cancelled queued job has no Undo");

    cx.update(|_, cx| crate::operations::cancel_active(cx));
    assert!(cx.read(|cx| cx.global::<Operations>().active.is_none()));
    assert_eq!(
        cx.read(|cx| cx.global::<Operations>().log.iter().filter(|entry| entry.cancelled).count()),
        2,
        "the queued and active cancellations are both logged"
    );
}

#[gpui::test]
fn activity_resume_and_cancel_respond_to_keyboard_presses(cx: &mut TestAppContext) {
    use crate::operations::JobPhase;

    let root = fixture("activity-keyboard");
    let (view, mut cx) = open(cx, &root);
    let (id, _) = cx.update(|_, cx| {
        crate::operations::test_active_in(
            cx,
            copy_request(&[root.join("notes.txt")], root.join("beta")),
            JobPhase::Paused,
            crow_fs::ops::Progress::default(),
        )
    });
    let press = |key: &str, cx: &mut VisualTestContext| {
        cx.simulate_keystrokes(key);
        let keystroke = cx.read(|cx| gpui::Keystroke::parse_with_os(key, cx.platform_info().os).unwrap());
        cx.simulate_event(gpui::KeyUpEvent { keystroke });
        cx.run_until_parked();
    };
    cx.simulate_keystrokes("cmd-alt-l tab");
    let resume = view.read_with(&cx, |w, _| w.activity_controls[&("activity-pause-resume", id.0)].clone());
    assert!(cx.update(|window, _| resume.is_focused(window)));
    press("space", &mut cx);
    assert_eq!(cx.read(|cx| cx.global::<Operations>().active.as_ref().map(|job| job.phase)), Some(JobPhase::Running));

    cx.simulate_keystrokes("tab");
    let cancel = view.read_with(&cx, |w, _| w.activity_controls[&("activity-cancel", id.0)].clone());
    assert!(cx.update(|window, _| cancel.is_focused(window)));
    press("enter", &mut cx);
    assert!(cx.read(|cx| cx.global::<Operations>().active.is_none()));
}

#[gpui::test]
fn only_a_worker_acknowledgement_pauses_the_head(cx: &mut TestAppContext) {
    let root = fixture("pause-ack");
    let (_view, mut cx) = open(cx, &root);
    let (_, engine) = cx.cx.update(|cx| {
        crate::operations::test_active_in(
            cx,
            copy_request(&[root.join("notes.txt")], root.join("beta")),
            crate::operations::JobPhase::Running,
            crow_fs::ops::Progress { done_items: 1, total_items: 4, total_bytes: 10, ..Default::default() },
        )
    });
    cx.cx.update(crate::operations::pause_active);
    assert_eq!(
        cx.read(|cx| cx.global::<Operations>().active.as_ref().map(|active| active.phase)),
        Some(crate::operations::JobPhase::PauseRequested),
        "Pause waits for the worker"
    );
    cx.cx.update(|cx| {
        crate::operations::test_deliver(
            JobEvent::PauseAcknowledged {
                job_id: engine,
                progress: crow_fs::ops::Progress {
                    done_items: 1,
                    total_items: 4,
                    done_bytes: 5,
                    total_bytes: 10,
                    ..Default::default()
                },
            },
            cx,
        )
    });
    assert_eq!(
        cx.read(|cx| cx.global::<Operations>().active.as_ref().map(|active| active.phase)),
        Some(crate::operations::JobPhase::Paused)
    );

    cx.cx.update(crate::operations::resume_active);
    assert_eq!(
        cx.read(|cx| cx.global::<Operations>().active.as_ref().map(|active| active.phase)),
        Some(crate::operations::JobPhase::Running)
    );
    cx.cx.update(|cx| {
        crate::operations::test_deliver(
            JobEvent::PauseAcknowledged {
                job_id: engine,
                progress: crow_fs::ops::Progress { done_items: 1, total_items: 4, ..Default::default() },
            },
            cx,
        )
    });
    assert_eq!(
        cx.read(|cx| cx.global::<Operations>().active.as_ref().map(|active| active.phase)),
        Some(crate::operations::JobPhase::Running),
        "a late acknowledgement cannot pause a resumed job"
    );
    clear_running(&mut cx);
}

#[gpui::test]
fn cancelling_a_planning_head_logs_and_does_not_copy(cx: &mut TestAppContext) {
    let root = fixture("cancel-planning");
    let (view, mut cx) = open(cx, &root);
    cx.cx.update(|cx| cx.global_mut::<Operations>().test_hold_planning = true);
    cx.cx.update(|cx| {
        crate::operations::enqueue(copy_request(&[root.join("notes.txt")], root.join("beta")), None, cx);
    });
    assert_eq!(
        cx.read(|cx| cx.global::<Operations>().active.as_ref().map(|active| active.phase)),
        Some(crate::operations::JobPhase::Planning)
    );
    cx.cx.update(crate::operations::cancel_active);
    assert_eq!(
        cx.read(|cx| cx.global::<Operations>().active.as_ref().map(|active| active.phase)),
        Some(crate::operations::JobPhase::Cancelling)
    );
    cx.cx.update(crate::operations::release_planning);
    settle(&view, &mut cx);
    assert!(cx.read(|cx| cx.global::<Operations>().active.is_none()));
    assert!(!root.join("beta/notes.txt").exists(), "nothing was copied");
    assert!(cx.read(|cx| cx.global::<Operations>().log.iter().any(|entry| entry.cancelled)));
}

#[gpui::test]
fn a_confirmed_close_rejects_new_work_until_planning_stops(app: &mut TestAppContext) {
    let root = fixture("stop-planning");
    let (_view, mut cx) = open(app, &root);
    cx.cx.update(|cx| {
        cx.global_mut::<Operations>().test_hold_planning = true;
        crate::operations::enqueue(copy_request(&[root.join("notes.txt")], root.join("beta")), None, cx);
    });
    cx.simulate_keystrokes("cmd-w enter");
    cx.cx.update(|cx| {
        crate::operations::enqueue(copy_request(&[root.join("notes.txt")], root.join("alpha")), None, cx);
        crate::operations::cancel_active(cx);
        let ops = cx.global::<Operations>();
        assert!(ops.stopping && ops.queue.is_empty(), "late transfers are refused during stop");
        assert!(ops.has_active(), "repeated Cancel still waits for the planning worker");
    });
    cx.cx.update(crate::operations::release_planning);
    for _ in 0..20 {
        if app.update(|cx| cx.windows().is_empty()) {
            break;
        }
        cx.executor().advance_clock(Duration::from_millis(30));
        app.run_until_parked();
    }
    assert!(app.update(|cx| cx.windows().is_empty()));
    assert!(app.read(|cx| !cx.global::<Operations>().stopping), "a later window can start new work");
    assert!(!root.join("beta/notes.txt").exists() && !root.join("alpha/notes.txt").exists());
}

#[gpui::test]
fn a_failed_plan_advances_the_next_request(cx: &mut TestAppContext) {
    let root = fixture("failed-plan");
    let (view, mut cx) = open(cx, &root);
    cx.cx.update(|cx| cx.global_mut::<Operations>().test_hold_planning = true);
    cx.cx.update(|cx| {
        crate::operations::enqueue(copy_request(&[root.join("missing.txt")], root.join("beta")), None, cx);
        crate::operations::enqueue(copy_request(&[root.join("notes.txt")], root.join("alpha/inner")), None, cx);
    });
    cx.cx.update(crate::operations::release_planning);
    settle(&view, &mut cx);
    assert!(root.join("alpha/inner/notes.txt").exists(), "the next request still runs");
    let log = cx.read(|cx| cx.global::<Operations>().log.clone());
    assert_eq!(log.len(), 2, "the failure and the success are both listed");
    assert!(log[0].error.as_deref().is_some_and(|error| error.contains("missing.txt")), "{:?}", log[0].error);
    assert!(log[1].error.is_none());
    assert!(cx.read(|cx| cx.global::<Operations>().active.is_none()));
}

#[gpui::test]
fn the_fuzz_jail_refuses_a_queued_plan_and_still_advances(cx: &mut TestAppContext) {
    let root = fixture("jail-queue");
    let (view, mut cx) = open(cx, &root);
    let outside = PathBuf::from("/tmp/crow-outside-the-jail");
    cx.cx.update(|cx| {
        cx.global_mut::<Operations>().jail = Some(root.to_path_buf());
        crate::operations::enqueue(Request::Trash { paths: Arc::from([outside.clone()]) }, None, cx);
        crate::operations::enqueue(copy_request(&[root.join("notes.txt")], root.join("beta")), None, cx);
    });
    settle(&view, &mut cx);
    assert!(cx.read(|cx| cx.global::<Operations>().refused.iter().any(|path| path == &outside)));
    let log = cx.read(|cx| cx.global::<Operations>().log.clone());
    assert!(
        log.iter()
            .any(|entry| entry.error.as_deref().is_some_and(|error| error.contains("Refused outside the fuzz tree"))),
        "the refusal is logged"
    );
    assert!(root.join("beta/notes.txt").exists(), "the queued transfer still runs");
    assert!(cx.read(|cx| cx.global::<Operations>().active.is_none()));
}

#[gpui::test]
fn confirming_close_at_a_conflict_cancels_it(cx: &mut TestAppContext) {
    let root = fixture("close-conflict");
    let (view, mut cx) = open(cx, &root);
    let (_, engine) = cx.cx.update(|cx| {
        crate::operations::test_active_in(
            cx,
            copy_request(&[root.join("notes.txt")], root.join("alpha")),
            crate::operations::JobPhase::Running,
            crow_fs::ops::Progress { total_items: 1, total_bytes: 1, ..Default::default() },
        )
    });
    cx.cx.update(|cx| {
        crate::operations::test_deliver(JobEvent::Conflict(conflict_at(engine, 1, root.join("alpha/notes.txt"))), cx)
    });
    assert!(view.read_with(&cx, |this, _| matches!(this.sheet, Some(Sheet::Conflict { .. }))));

    assert!(!cx.simulate_close(), "the close asks first");
    assert!(view.read_with(&cx, |this, _| matches!(this.sheet, Some(Sheet::StopOperation { .. }))));
    cx.simulate_keystrokes("enter");
    cx.executor().advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    assert!(cx.read(|cx| cx.global::<Operations>().active.is_none()));
    assert!(cx.read(|cx| cx.global::<Operations>().prompt.is_none()), "the waiting conflict is gone");
    assert!(cx.read(|cx| cx.global::<Operations>().log.iter().any(|entry| entry.cancelled)));
}

#[gpui::test]
fn confirming_close_stops_a_paused_head_and_the_queue(app: &mut TestAppContext) {
    let root = fixture("close-paused");
    let (view, mut cx) = open(app, &root);
    cx.update(|_, cx| {
        crate::operations::test_active_in(
            cx,
            copy_request(&[root.join("notes.txt")], root.join("beta")),
            crate::operations::JobPhase::Paused,
            crow_fs::ops::Progress { done_items: 1, total_items: 2, ..Default::default() },
        );
        crate::operations::enqueue(copy_request(&[root.join("notes.txt")], root.join("alpha")), None, cx);
    });
    cx.simulate_keystrokes("cmd-w");
    app.run_until_parked();
    assert_eq!(app.update(|cx| cx.windows().len()), 1, "the close asks first");
    assert!(view.read_with(&cx, |this, _| matches!(this.sheet, Some(Sheet::StopOperation { .. }))));

    cx.simulate_keystrokes("enter");
    cx.executor().advance_clock(Duration::from_millis(50));
    app.run_until_parked();
    assert_eq!(app.update(|cx| cx.windows().len()), 0, "the window closes after cleanup");
    assert!(app.read(|cx| cx.global::<Operations>().is_idle()), "nothing keeps running");
    assert_eq!(
        app.read(|cx| cx.global::<Operations>().log.iter().filter(|entry| entry.cancelled).count()),
        2,
        "the queue and the paused head both log cancelled"
    );
}

#[gpui::test]
fn only_the_current_conflict_attempt_is_accepted(cx: &mut TestAppContext) {
    let root = fixture("conflict-attempt");
    let (view, mut cx) = open(cx, &root);
    let (job, engine) = cx.update(|_, cx| {
        crate::operations::test_active_in(
            cx,
            copy_request(&[root.join("notes.txt")], root.join("alpha")),
            crate::operations::JobPhase::Running,
            crow_fs::ops::Progress { total_items: 1, total_bytes: 1, ..Default::default() },
        )
    });
    let target = root.join("alpha/notes.txt");
    let first = conflict_at(engine, 1, target.clone());
    cx.cx.update(|cx| crate::operations::test_deliver(JobEvent::Conflict(first.clone()), cx));
    assert_eq!(cx.read(|cx| cx.global::<Operations>().prompt.as_ref().map(|prompt| prompt.key())), Some(first.key));
    assert!(view.read_with(&cx, |this, _| matches!(this.sheet, Some(Sheet::Conflict { .. }))));

    let second = conflict_at(engine, 2, target);
    cx.cx.update(|cx| crate::operations::test_deliver(JobEvent::Conflict(second.clone()), cx));
    assert_eq!(
        cx.read(|cx| cx.global::<Operations>().prompt.as_ref().map(|prompt| prompt.key())),
        Some(second.key),
        "the new attempt is the current one"
    );
    assert!(
        !cx.cx.update(|cx| crate::operations::resolve_prompt(job, first.key, Resolution::KeepBoth, false, cx)),
        "an old attempt is ignored even with the same job and item"
    );
    assert!(cx.read(|cx| cx.global::<Operations>().prompt.is_some()), "the current prompt stays");
    assert!(
        cx.cx.update(|cx| crate::operations::resolve_prompt(job, second.key, Resolution::KeepBoth, false, cx)),
        "the current attempt is accepted"
    );
    assert!(!view.read_with(&cx, |this, _| matches!(this.sheet, Some(Sheet::Conflict { .. }))), "no stacked sheets");
    assert_eq!(
        cx.read(|cx| cx.global::<Operations>().active.as_ref().map(|active| active.phase)),
        Some(crate::operations::JobPhase::Running)
    );
}

#[gpui::test]
fn a_cancelled_terminal_keeps_its_committed_prefix_undoable(cx: &mut TestAppContext) {
    let root = fixture("cancel-prefix");
    let (view, mut cx) = open(cx, &root);
    let (_, engine) = cx.update(|_, cx| {
        crate::operations::test_active_in(
            cx,
            copy_request(&[root.join("notes.txt")], root.join("beta")),
            crate::operations::JobPhase::Running,
            crow_fs::ops::Progress { total_items: 2, total_bytes: 10, ..Default::default() },
        )
    });
    let copied = root.join("beta/notes.txt");
    std::fs::write(&copied, "hello\n").expect("create the committed prefix");
    let outcome = Arc::new(Outcome {
        record: Record { label: "Copy 2 items to beta".to_owned(), steps: vec![Step::Created(copied.clone())] },
        error: None,
        cancelled: true,
    });
    cx.cx.update(|cx| crate::operations::test_deliver(JobEvent::Terminal { job_id: engine, outcome }, cx));
    assert!(cx.read(|cx| cx.global::<Operations>().active.is_none()));
    assert_eq!(cx.read(|cx| cx.global::<Operations>().undo_stack.len()), 1, "the committed prefix is undoable");
    assert!(cx.read(|cx| cx.global::<Operations>().log[0].cancelled));

    view.update(&mut cx, |this, cx| {
        this.info.update(cx, |info, cx| {
            info.set_visible(true, cx);
            info.set_tab(crate::info_pane::InfoTab::Activity, cx);
        });
        cx.notify();
    });
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    cx.update(|_, cx| crate::operations::undo(None, cx, |_, _, _| {}));
    settle(&view, &mut cx);
    assert!(!copied.exists(), "Undo reverses the committed prefix");
}

#[gpui::test]
fn permanent_delete_needs_confirmation(cx: &mut TestAppContext) {
    let root = fixture("delete");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down down cmd-alt-backspace");
    settle(&view, &mut cx);
    assert!(sheet_open(&view, &cx));
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(root.join("notes.txt").exists(), "Escape cancels");
    cx.simulate_keystrokes("cmd-alt-backspace enter");
    settle(&view, &mut cx);
    assert!(!root.join("notes.txt").exists(), "Return confirms");
}

#[gpui::test]
fn empty_trash_asks_then_empties_the_temp_trash(cx: &mut TestAppContext) {
    let root = fixture("empty-trash");
    let trash = root.join(".Trash");
    std::fs::create_dir_all(trash.join("folder")).expect("create trash");
    std::fs::write(trash.join("a.txt"), "a").expect("write trash");
    std::fs::write(trash.join("folder/b.txt"), "b").expect("write trash");
    let home = root.to_path_buf();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), |cx| {
        cx.global_mut::<Ui>().home = home;
    });
    effect_calls(&mut cx);
    cx.simulate_keystrokes("cmd-shift-backspace");
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(sheet_open(&view, &cx), "the key asks first");
    assert_eq!(std::fs::read_dir(&trash).expect("read trash").count(), 2, "nothing is removed before the answer");

    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(!sheet_open(&view, &cx), "Return confirms and closes the sheet");
    assert_eq!(std::fs::read_dir(&trash).expect("read trash").count(), 0, "both top-level items are gone");
    let message = cx.read(|cx| cx.global::<Operations>().message.clone());
    assert!(
        message.as_ref().is_some_and(|(text, error)| !error && text == "Emptied the Trash: 2 items."),
        "{message:?}"
    );
    assert!(
        effect_calls(&mut cx).iter().any(|call| matches!(call, crate::effects::Call::PlaySound(..))),
        "the empty-trash sound plays"
    );
}

#[gpui::test]
fn empty_trash_cancels_and_reports_an_empty_trash(cx: &mut TestAppContext) {
    let root = fixture("empty-trash-cancel");
    let trash = root.join(".Trash");
    std::fs::create_dir_all(&trash).expect("create trash");
    std::fs::write(trash.join("keep.txt"), "keep").expect("write trash");
    let home = root.to_path_buf();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), |cx| {
        cx.global_mut::<Ui>().home = home;
    });
    cx.simulate_keystrokes("cmd-shift-backspace");
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(sheet_open(&view, &cx));
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(trash.join("keep.txt").exists(), "Escape cancels");
    assert!(!sheet_open(&view, &cx));

    std::fs::remove_file(trash.join("keep.txt")).expect("empty the trash");
    effect_calls(&mut cx);
    cx.simulate_keystrokes("cmd-shift-backspace");
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(!sheet_open(&view, &cx), "an empty Trash needs no sheet");
    let message = cx.read(|cx| cx.global::<Operations>().message.clone());
    assert!(
        message.as_ref().is_some_and(|(text, error)| !error && text == "The Trash is already empty."),
        "{message:?}"
    );
    assert!(
        !effect_calls(&mut cx).iter().any(|call| matches!(call, crate::effects::Call::PlaySound(..))),
        "nothing to hear"
    );
}

#[gpui::test]
fn empty_trash_reports_what_it_could_not_remove(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let root = fixture("empty-trash-locked");
    let trash = root.join(".Trash");
    std::fs::create_dir_all(trash.join("locked")).expect("create trash");
    std::fs::write(trash.join("gone.txt"), "a").expect("write trash");
    std::fs::write(trash.join("locked/inside.txt"), "b").expect("write trash");
    std::fs::set_permissions(trash.join("locked"), std::fs::Permissions::from_mode(0o000)).expect("lock folder");
    let home = root.to_path_buf();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), |cx| {
        cx.global_mut::<Ui>().home = home;
    });
    cx.simulate_keystrokes("cmd-shift-backspace");
    settle(&view, &mut cx);
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(!trash.join("gone.txt").exists(), "the unlocked item went");
    assert!(trash.join("locked").exists(), "the locked folder stayed");
    let message = cx.read(|cx| cx.global::<Operations>().message.clone());
    assert!(
        message.as_ref().is_some_and(|(text, error)| *error
            && text.contains("Emptied the Trash: 1 item; 1 could not be removed")
            && text.contains("“locked”")),
        "{message:?}"
    );
    // Activity names the action once; the message is the row's "stopped:" line, not also its label.
    let entry = cx.read(|cx| cx.global::<Operations>().log.last().cloned()).expect("an Activity entry");
    assert_eq!(entry.record.label, "Empty Trash");
    assert!(entry.error.as_deref().is_some_and(|error| error.contains("could not be removed")), "{:?}", entry.error);
    let _ = std::fs::set_permissions(trash.join("locked"), std::fs::Permissions::from_mode(0o755));
}

#[gpui::test]
fn empty_trash_does_nothing_in_a_text_field(cx: &mut TestAppContext) {
    let root = fixture("empty-trash-field");
    let trash = root.join(".Trash");
    std::fs::create_dir_all(&trash).expect("create trash");
    std::fs::write(trash.join("keep.txt"), "keep").expect("write trash");
    let home = root.to_path_buf();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), |cx| {
        cx.global_mut::<Ui>().home = home;
    });
    cx.simulate_keystrokes("/");
    cx.simulate_keystrokes("cmd-shift-backspace");
    cx.run_until_parked();
    assert!(!sheet_open(&view, &cx), "the filter field owns the key");
    assert!(trash.join("keep.txt").exists());
}

#[gpui::test]
fn palette_empty_trash_asks_first(cx: &mut TestAppContext) {
    let root = fixture("empty-trash-palette");
    let trash = root.join(".Trash");
    std::fs::create_dir_all(&trash).expect("create trash");
    std::fs::write(trash.join("keep.txt"), "keep").expect("write trash");
    let home = root.to_path_buf();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), |cx| {
        cx.global_mut::<Ui>().home = home;
    });
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">empty trash");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(sheet_open(&view, &cx), "the palette path asks too");
    assert!(trash.join("keep.txt").exists(), "and does not remove before the answer");
}

/// Drag `paths` in from outside the window and drop them on the element `selector`.
///
/// The test platform makes a newly drawn frame the one that is hit-tested only at
/// the next input event (the app presents frames continuously). So the pointer
/// first moves over the target, as it does in a real drag, before the drop events.
fn drop_on(cx: &mut VisualTestContext, selector: &'static str, paths: Vec<PathBuf>) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let at = cx.debug_bounds(selector).unwrap_or_else(|| panic!("no element {selector}")).center();
    drop_at(cx, at, paths);
}

/// Drop `paths` from another app at `at`.
fn drop_at(cx: &mut VisualTestContext, at: gpui::Point<gpui::Pixels>, paths: Vec<PathBuf>) {
    cx.simulate_mouse_move(at, None, gpui::Modifiers::default());
    cx.run_until_parked();
    cx.simulate_event(gpui::FileDropEvent::Entered {
        position: at,
        paths: gpui::ExternalPaths(paths.into()),
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.simulate_event(gpui::FileDropEvent::Pending {
        position: at,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.simulate_event(gpui::FileDropEvent::Submit {
        position: at,
        modifiers: Default::default(),
        operations: Default::default(),
    });
}

#[gpui::test]
fn platform_drag_updates_keep_one_list_target(cx: &mut TestAppContext) {
    let root = fixture("drop-steady-list");
    let (view, mut cx) = open(cx, &root);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    let notes = cx.debug_bounds("row-notes.txt").expect("notes row").center();
    let pane = view.read_with(&cx, |window, _| window.tabs.active().clone());
    let target = |cx: &VisualTestContext| pane.read_with(cx, |pane, _| pane.drop_row());

    cx.simulate_event(gpui::FileDropEvent::Entered {
        position: alpha,
        paths: gpui::ExternalPaths(vec![root.join("dropped.txt")].into()),
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.simulate_event(gpui::FileDropEvent::Pending {
        position: alpha,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.run_until_parked();
    assert_eq!(target(&cx), Some(0), "the row under the pointer is the target");
    for _ in 0..8 {
        cx.simulate_event(gpui::FileDropEvent::Pending {
            position: alpha,
            modifiers: Default::default(),
            operations: Default::default(),
        });
        cx.run_until_parked();
        assert_eq!(target(&cx), Some(0), "platform updates keep one steady target");
    }
    cx.simulate_event(gpui::FileDropEvent::Pending {
        position: notes,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.run_until_parked();
    assert_eq!(target(&cx), Some(2), "moving the pointer moves the target");
    cx.simulate_event(gpui::FileDropEvent::Exited);
    cx.run_until_parked();
    assert_eq!(target(&cx), None, "leaving the window clears it");
}

#[gpui::test]
fn platform_drag_updates_keep_one_column_target(cx: &mut TestAppContext) {
    let root = fixture("drop-steady-columns");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let pane = view.read_with(&cx, |window, _| window.tabs.active().clone());
    assert_eq!(pane.read_with(&cx, |pane, _| pane.mode()), ViewMode::Columns, "column view is active");
    let at = gpui::point(px(320.), px(90.));
    cx.simulate_event(gpui::FileDropEvent::Entered {
        position: at,
        paths: gpui::ExternalPaths(vec![root.join("dropped.txt")].into()),
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.simulate_event(gpui::FileDropEvent::Pending {
        position: at,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.run_until_parked();
    assert_eq!(pane.read_with(&cx, |pane, _| pane.drop_column()), Some((0, 1)));
    for _ in 0..8 {
        cx.simulate_event(gpui::FileDropEvent::Pending {
            position: at,
            modifiers: Default::default(),
            operations: Default::default(),
        });
        cx.run_until_parked();
        assert_eq!(
            pane.read_with(&cx, |pane, _| pane.drop_column()),
            Some((0, 1)),
            "platform updates keep one steady target in a column"
        );
    }
    cx.simulate_event(gpui::FileDropEvent::Exited);
    cx.run_until_parked();
    assert_eq!(pane.read_with(&cx, |pane, _| pane.drop_column()), None);
}

#[gpui::test]
fn sidebar_drop_highlight_is_steady_while_the_pointer_stays_on_a_row(cx: &mut TestAppContext) {
    let root = fixture("drop-steady");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let first = cx.debug_bounds("sidebar-1").expect("first favorite row").center();
    let second = cx.debug_bounds("sidebar-2").expect("second favorite row").center();
    let header = cx.debug_bounds("sidebar-header-favorites-group-0").expect("favorites title").center();
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let target = |cx: &VisualTestContext| sidebar.read_with(cx, |s, _| s.drop_target());

    let paths = gpui::ExternalPaths(vec![root.join("notes.txt")].into());
    cx.simulate_event(gpui::FileDropEvent::Entered {
        position: second,
        paths,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.simulate_event(gpui::FileDropEvent::Pending {
        position: second,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.run_until_parked();
    assert_eq!(target(&cx), Some((true, 2)), "the row under the pointer is highlighted");
    assert!(sidebar_looks(&view, &mut cx)[2].drop, "the row's look carries the drop mark");
    let outlined = |cx: &mut VisualTestContext, selector: &'static str| {
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        let row = cx.debug_bounds(selector).expect("target");
        cx.debug_bounds("drop-outline").is_some_and(|outline| outline == row)
    };
    assert!(outlined(&mut cx, "sidebar-2"), "the target row is outlined, like list and column targets");
    for _ in 0..8 {
        cx.simulate_event(gpui::FileDropEvent::Pending {
            position: second,
            modifiers: Default::default(),
            operations: Default::default(),
        });
        cx.run_until_parked();
        assert_eq!(target(&cx), Some((true, 2)), "…and stays highlighted while the pointer rests on it");
    }
    cx.simulate_event(gpui::FileDropEvent::Pending {
        position: first,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.run_until_parked();
    assert_eq!(target(&cx), Some((true, 1)), "moving to another row moves the highlight");
    cx.simulate_event(gpui::FileDropEvent::Pending {
        position: header,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.run_until_parked();
    assert_eq!(target(&cx), Some((false, 0)), "a group title highlights as a drop target");
    assert!(outlined(&mut cx, "sidebar-header-favorites-group-0"), "…with the same outline");
    cx.simulate_event(gpui::FileDropEvent::Exited);
    cx.run_until_parked();
    assert_eq!(target(&cx), None, "leaving the window clears it");
    assert!(sidebar_looks(&view, &mut cx).iter().all(|look| !look.drop), "…and every row's drop mark goes");
}

#[gpui::test]
fn dragging_a_row_onto_a_sidebar_favorite_moves_it(cx: &mut TestAppContext) {
    let root = fixture("drag-sidebar");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("beta")]));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let from = cx.debug_bounds("row-notes.txt").expect("notes.txt row").center();
    let to = cx.debug_bounds("sidebar-1").expect("beta favorite row").center();
    cx.simulate_mouse_down(from, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(to, Some(gpui::MouseButton::Left), gpui::Modifiers::default());
    cx.simulate_mouse_up(to, gpui::MouseButton::Left, gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(root.join("beta/notes.txt").exists(), "the dragged file moved into the favorite's folder");
}

#[gpui::test]
fn deactivating_the_window_promotes_an_active_drag(cx: &mut TestAppContext) {
    struct Probe {
        fired: std::rc::Rc<std::cell::Cell<bool>>,
        _activation: Subscription,
    }
    impl Render for Probe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let fired = self.fired.clone();
            div()
                .id("probe")
                .debug_selector(|| "probe".into())
                .size(px(80.))
                .on_drag((), |_, _, _, cx| cx.new(|_| gpui::Empty))
                .external_drag_payload::<()>(move |_, _, _| {
                    fired.set(true);
                    Some(gpui::ExternalDragPayload::Files(gpui::FileDragPaths::default()))
                })
        }
    }

    let fired = std::rc::Rc::new(std::cell::Cell::new(false));
    let fired_for_view = fired.clone();
    let (_probe, cx) = cx.add_window_view(|window, cx| {
        let activation = cx.observe_window_activation(window, |_, window, cx| {
            if !window.is_window_active() {
                window.promote_active_drag_to_platform(cx);
            }
        });
        Probe { fired: fired_for_view, _activation: activation }
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let center = cx.debug_bounds("probe").expect("probe").center();
    cx.simulate_mouse_down(center, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(
        center + gpui::point(px(20.), px(20.)),
        Some(gpui::MouseButton::Left),
        gpui::Modifiers::default(),
    );
    assert!(cx.update(|_, cx| cx.has_active_drag()), "the drag started in-window");
    cx.deactivate_window();
    assert!(fired.get(), "deactivation hands the drag to the platform");
}

#[gpui::test]
fn escape_cancels_a_drag_and_returns_the_combo(cx: &mut TestAppContext) {
    let root = fixture("drag-escape");
    let (_view, mut cx) = open(cx, &root);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let from = cx.debug_bounds("row-notes.txt").expect("notes.txt row").center();
    cx.simulate_mouse_down(from, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(
        from + gpui::point(px(120.), px(40.)),
        Some(gpui::MouseButton::Left),
        gpui::Modifiers::default(),
    );
    assert!(cx.update(|_, cx| cx.has_active_drag()), "the drag started in-window");

    cx.simulate_keystrokes("escape");
    assert!(!cx.update(|_, cx| cx.has_active_drag()), "Escape ends the drag");
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    assert!(cx.debug_bounds("drag-combo").is_some(), "the combo is still flying back");

    // The frame that sees the flight finished must not draw the combo: nothing asks
    // for another frame after it, so whatever it paints stays on screen.
    cx.executor().advance_clock(std::time::Duration::from_millis(300));
    cx.update(|window, cx| {
        window.simulate_next_frame(cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("drag-combo").is_none(), "the combo landed and disappeared");
}

#[gpui::test]
fn dragging_a_row_onto_a_folder_moves_it(cx: &mut TestAppContext) {
    let root = fixture("drag-row");
    let (view, mut cx) = open(cx, &root);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let from = cx.debug_bounds("row-notes.txt").expect("notes.txt row").center();
    let to = cx.debug_bounds("row-alpha").expect("alpha row").center();
    cx.simulate_mouse_down(from, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(to, Some(gpui::MouseButton::Left), gpui::Modifiers::default());
    cx.simulate_mouse_up(to, gpui::MouseButton::Left, gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "the dragged file moved into the folder under the pointer");
    assert!(!root.join("notes.txt").exists(), "…and left its old place");
}

#[gpui::test]
fn a_crow_row_drag_ignores_the_previous_external_source_mask(cx: &mut TestAppContext) {
    let root = fixture("drag-row-stale-mask");
    let (view, mut cx) = open(cx, &root);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    // A copy-only external source passes over the window and leaves.
    let over = cx.debug_bounds("row-beta").expect("beta row").center();
    cx.simulate_event(gpui::FileDropEvent::Entered {
        position: over,
        paths: gpui::ExternalPaths(vec![std::env::temp_dir().join("elsewhere.txt")].into()),
        modifiers: Default::default(),
        operations: gpui::ExternalDragOperations { copy: true, move_: false },
    });
    cx.simulate_event(gpui::FileDropEvent::Exited);
    cx.run_until_parked();

    let from = cx.debug_bounds("row-notes.txt").expect("notes.txt row").center();
    let to = cx.debug_bounds("row-alpha").expect("alpha row").center();
    cx.simulate_mouse_down(from, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(to, Some(gpui::MouseButton::Left), gpui::Modifiers::default());
    cx.simulate_mouse_up(to, gpui::MouseButton::Left, gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "the dragged file landed in the folder");
    assert!(!root.join("notes.txt").exists(), "Crow's own drag moves; it does not inherit a stale copy-only mask");
}

#[gpui::test]
fn dropping_a_file_back_into_its_expanded_folder_is_a_no_op(cx: &mut TestAppContext) {
    let root = fixture("drop-self");
    std::fs::remove_dir_all(root.join("alpha/inner")).expect("drop fixture dir");
    std::fs::write(root.join("alpha/inner.txt"), "hello\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);

    drop_on(&mut cx, "row-inner.txt", vec![root.join("alpha/inner.txt")]);
    settle(&view, &mut cx);
    assert!(root.join("alpha/inner.txt").exists(), "the file stays in its folder");
    assert!(!root.join("inner.txt").exists(), "and does not move to the root");
}

#[gpui::test]
fn a_drop_while_the_button_is_still_down_does_not_act(cx: &mut TestAppContext) {
    let root = fixture("drop-premature");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").set_premature_drop(true));

    // A window switcher's synthetic mouse-up ends the native session over a folder.
    drop_on(&mut cx, "row-beta", vec![root.join("notes.txt")]);
    settle(&view, &mut cx);
    assert!(root.join("notes.txt").exists(), "the file stays put");
    assert!(!root.join("beta/notes.txt").exists(), "and is not dropped into the folder");

    // The user then releases the button, which is the drop that counts.
    cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").set_premature_drop(false));
    drop_on(&mut cx, "row-beta", vec![root.join("notes.txt")]);
    settle(&view, &mut cx);
    assert!(root.join("beta/notes.txt").exists(), "the real release drops it");
}

#[gpui::test]
fn dropping_from_an_expanded_folder_into_a_sibling_moves_it(cx: &mut TestAppContext) {
    let root = fixture("drop-sibling");
    std::fs::remove_dir_all(root.join("alpha/inner")).expect("drop fixture dir");
    std::fs::write(root.join("alpha/inner.txt"), "hello\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);

    drop_on(&mut cx, "row-beta", vec![root.join("alpha/inner.txt")]);
    settle(&view, &mut cx);
    assert!(root.join("beta/inner.txt").exists(), "the file moved into the sibling");
    assert!(!root.join("alpha/inner.txt").exists(), "and left the expanded folder");
}

#[gpui::test]
fn dropping_onto_a_file_inside_an_expanded_folder_targets_its_folder(cx: &mut TestAppContext) {
    let root = fixture("drop-nested");
    std::fs::remove_dir_all(root.join("alpha/inner")).expect("drop fixture dir");
    std::fs::write(root.join("alpha/inner.txt"), "hello\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);

    drop_on(&mut cx, "row-inner.txt", vec![root.join("notes.txt")]);
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "the file moved into the expanded folder");
    assert!(!root.join("notes.txt").exists(), "and left the root");
}

#[gpui::test]
fn nested_expanded_folders_target_the_innermost_folder(cx: &mut TestAppContext) {
    let root = fixture("drop-nested-two");
    std::fs::write(root.join("alpha/inner/deep.txt"), "hello\n").expect("create fixture");
    std::fs::write(root.join("alpha/zz.txt"), "hello\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down right");
    settle(&view, &mut cx);
    let pane = pane(&view, &cx);
    let rows = pane.read_with(&cx, |pane, cx| pane.rows(cx));
    let at = |name: &str| rows.iter().position(|(row, _)| row == name).expect("row");
    assert_eq!(
        rows.iter().map(|(name, depth)| (name.as_str(), *depth)).collect::<Vec<_>>()[at("alpha")..=at("zz.txt")],
        [("alpha", 0), ("inner", 1), ("deep.txt", 2), ("zz.txt", 1)],
        "both folders are expanded"
    );
    let hover = |cx: &mut VisualTestContext, selector: &'static str| {
        let position = cx.debug_bounds(selector).expect("row").center();
        cx.simulate_event(gpui::FileDropEvent::Entered {
            position,
            paths: gpui::ExternalPaths(vec![root.join("notes.txt")].into()),
            modifiers: Default::default(),
            operations: Default::default(),
        });
        cx.simulate_event(gpui::FileDropEvent::Pending {
            position,
            modifiers: Default::default(),
            operations: Default::default(),
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        let target = pane.read_with(cx, |pane, _| pane.drop_target().cloned());
        cx.simulate_event(gpui::FileDropEvent::Exited);
        target
    };

    assert_eq!(
        hover(&mut cx, "row-deep.txt"),
        Some(crate::pane::DropTarget {
            folder: root.join("alpha/inner"),
            column: 0,
            rows: Some(at("inner")..at("zz.txt"))
        }),
        "a file two levels down targets its own folder, not the outer one"
    );
    assert_eq!(
        hover(&mut cx, "row-zz.txt"),
        Some(crate::pane::DropTarget {
            folder: root.join("alpha"),
            column: 0,
            rows: Some(at("alpha")..at("zz.txt") + 1)
        }),
        "a file after a nested block targets the outer folder, which spans the nested block"
    );
}

/// Hover `paths` from another app over the element `selector` (plus `nudge`), draw,
/// and return the pane's drop target and whether an outline was drawn.
fn hover_target(
    cx: &mut VisualTestContext,
    pane: &Entity<crate::pane::Pane>,
    selector: &'static str,
    nudge: gpui::Point<gpui::Pixels>,
    paths: Vec<PathBuf>,
) -> (Option<crate::pane::DropTarget>, bool) {
    let position = cx.debug_bounds(selector).expect("hover element").center() + nudge;
    cx.simulate_event(gpui::FileDropEvent::Entered {
        position,
        paths: gpui::ExternalPaths(paths.into()),
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.simulate_event(gpui::FileDropEvent::Pending {
        position,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let target = pane.read_with(cx, |pane, _| pane.drop_target().cloned());
    let outlined = cx.debug_bounds("drop-outline").is_some();
    cx.simulate_event(gpui::FileDropEvent::Exited);
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    (target, outlined)
}

#[gpui::test]
fn a_drop_into_the_shown_folder_outlines_the_list(cx: &mut TestAppContext) {
    let root = fixture("drop-root-list");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    let pane = pane(&view, &cx);
    let none = gpui::point(px(0.), px(0.));
    let below = gpui::point(px(0.), px(120.));
    let shown = Some(crate::pane::DropTarget { folder: root.to_path_buf(), column: 0, rows: None });

    assert_eq!(
        hover_target(&mut cx, &pane, "row-notes.txt", none, vec![root.join("alpha/inner")]),
        (shown.clone(), true),
        "a nested item over a top-level file goes to the shown folder, outlined as a whole"
    );
    assert_eq!(
        hover_target(&mut cx, &pane, "row-notes.txt", below, vec![root.join("alpha/inner")]),
        (shown, true),
        "so does the empty space below the rows"
    );
    assert_eq!(
        hover_target(&mut cx, &pane, "row-notes.txt", below, vec![root.join("notes.txt")]),
        (None, false),
        "an item already in the shown folder marks nothing"
    );
    assert_eq!(
        hover_target(&mut cx, &pane, "row-inner", none, vec![root.join("alpha/inner")]),
        (None, false),
        "nor does a folder over itself"
    );
    assert_eq!(
        hover_target(&mut cx, &pane, "row-beta", none, vec![root.join("alpha/inner")]),
        (Some(crate::pane::DropTarget { folder: root.join("beta"), column: 0, rows: Some(2..3) }), true),
        "a collapsed folder is outlined like any other target"
    );
}

#[gpui::test]
fn column_view_outlines_the_column_or_the_folder_row(cx: &mut TestAppContext) {
    let root = fixture("drop-root-columns");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let pane = pane(&view, &cx);
    let none = gpui::point(px(0.), px(0.));

    assert_eq!(
        hover_target(&mut cx, &pane, "column-0-row-notes.txt", none, vec![root.join("alpha/inner")]),
        (Some(crate::pane::DropTarget { folder: root.to_path_buf(), column: 0, rows: None }), true),
        "a file row in a column drops into that column's folder"
    );
    assert_eq!(
        hover_target(&mut cx, &pane, "column-0-row-beta", none, vec![root.join("alpha/inner")]),
        (Some(crate::pane::DropTarget { folder: root.join("beta"), column: 0, rows: Some(1..2) }), true),
        "a folder row is the target itself"
    );
    assert_eq!(
        hover_target(&mut cx, &pane, "column-0-row-notes.txt", none, vec![root.join("notes.txt")]),
        (None, false),
        "an item already in the column's folder marks nothing"
    );
}

#[gpui::test]
fn expanded_folder_drop_target_is_outlined(cx: &mut TestAppContext) {
    let root = fixture("drop-outline");
    std::fs::remove_dir_all(root.join("alpha/inner")).expect("drop fixture dir");
    std::fs::write(root.join("alpha/inner.txt"), "hello\n").expect("create fixture");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    let pane = pane(&view, &cx);
    let alpha_row =
        pane.read_with(&cx, |pane, cx| pane.rows(cx).iter().position(|(name, _)| name == "alpha").expect("alpha row"));
    let at = cx.debug_bounds("row-inner.txt").expect("inner row").center();
    cx.simulate_event(gpui::FileDropEvent::Entered {
        position: at,
        paths: gpui::ExternalPaths(vec![root.join("notes.txt")].into()),
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.simulate_event(gpui::FileDropEvent::Pending {
        position: at,
        modifiers: Default::default(),
        operations: Default::default(),
    });
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    assert_eq!(
        pane.read_with(&cx, |pane, _| pane.drop_target().cloned()),
        Some(crate::pane::DropTarget { folder: root.join("alpha"), column: 0, rows: Some(alpha_row..alpha_row + 2) }),
        "a file row inside the expanded folder targets that folder"
    );
    assert!(cx.debug_bounds("drop-outline").is_some(), "the whole folder block is outlined");

    cx.simulate_event(gpui::FileDropEvent::Exited);
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    assert_eq!(pane.read_with(&cx, |pane, _| pane.drop_target().cloned()), None);
    assert!(cx.debug_bounds("drop-outline").is_none(), "leaving clears the outline");
}

fn external_entered(
    position: gpui::Point<gpui::Pixels>,
    path: PathBuf,
    modifiers: gpui::Modifiers,
) -> gpui::FileDropEvent {
    gpui::FileDropEvent::Entered {
        position,
        paths: gpui::ExternalPaths(vec![path].into()),
        modifiers,
        operations: Default::default(),
    }
}

fn external_pending(position: gpui::Point<gpui::Pixels>, modifiers: gpui::Modifiers) -> gpui::FileDropEvent {
    gpui::FileDropEvent::Pending { position, modifiers, operations: Default::default() }
}

fn external_submit(position: gpui::Point<gpui::Pixels>, modifiers: gpui::Modifiers) -> gpui::FileDropEvent {
    gpui::FileDropEvent::Submit { position, modifiers, operations: Default::default() }
}

fn spring_delay(cx: &mut VisualTestContext, ms: u64) {
    cx.executor().advance_clock(Duration::from_millis(ms));
    cx.run_until_parked();
}

#[gpui::test]
fn escape_on_a_sprung_crow_drag_restores_the_origin_at_once(cx: &mut TestAppContext) {
    let root = fixture("drop-spring-escape");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let pane = pane(&view, &cx);
    let dir = |cx: &VisualTestContext| pane.read_with(cx, |pane, cx| pane.current_dir(cx));
    let from = cx.debug_bounds("row-notes.txt").expect("notes.txt row").center();
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    cx.simulate_mouse_down(from, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_move(alpha, Some(gpui::MouseButton::Left), gpui::Modifiers::default());
    cx.simulate_mouse_move(
        alpha + gpui::point(px(1.), px(0.)),
        Some(gpui::MouseButton::Left),
        gpui::Modifiers::default(),
    );
    spring_delay(&mut cx, 601);
    assert_eq!(dir(&cx), root.join("alpha"), "Crow's own drag springs too");

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!cx.update(|_, cx| cx.has_active_drag()), "Escape ends the drag");
    assert_eq!(dir(&cx), root.to_path_buf(), "the origin is back without waiting for another mouse move");
    assert!(!pane.read_with(&cx, |pane, _| pane.can_go_back()), "a cancelled spring leaves no Back step");
    assert!(root.join("notes.txt").exists(), "nothing moved");
}

#[gpui::test]
fn holding_a_file_over_a_folder_springs_and_drop_commits_one_back_step(cx: &mut TestAppContext) {
    let root = fixture("drop-spring-move");
    std::fs::remove_dir_all(root.join("alpha/inner")).expect("empty alpha");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    let pane = pane(&view, &cx);
    let dir = |cx: &VisualTestContext| pane.read_with(cx, |pane, cx| pane.current_dir(cx));
    assert_eq!(dir(&cx), root.to_path_buf());

    cx.simulate_event(external_entered(alpha, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(alpha, Default::default()));
    spring_delay(&mut cx, 599);
    assert_eq!(dir(&cx), root.to_path_buf(), "one tick before the threshold does nothing");

    spring_delay(&mut cx, 2);
    assert_eq!(dir(&cx), root.join("alpha"), "a stationary hover opens the folder");
    assert!(!pane.read_with(&cx, |pane, _| pane.can_go_back()), "the spring alone records no Back step");

    cx.simulate_event(external_submit(alpha, Default::default()));
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "the file landed in the sprung folder");
    assert!(!root.join("notes.txt").exists(), "a same-volume move removed the source");
    assert_eq!(dir(&cx), root.join("alpha"), "the final sprung folder stays shown");
    assert!(pane.read_with(&cx, |pane, _| pane.can_go_back()), "the accepted drop is one Back step");

    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(dir(&cx), root.to_path_buf(), "Back returns to the origin");
}

#[gpui::test]
fn option_over_a_sprung_folder_copies_and_back_reselects_the_source(cx: &mut TestAppContext) {
    let root = fixture("drop-spring-copy");
    std::fs::remove_dir_all(root.join("alpha/inner")).expect("empty alpha");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    let pane = pane(&view, &cx);
    let alt = gpui::Modifiers { alt: true, ..Default::default() };

    cx.simulate_event(external_entered(alpha, root.join("notes.txt"), alt));
    cx.simulate_event(external_pending(alpha, alt));
    spring_delay(&mut cx, 601);
    assert_eq!(pane.read_with(&cx, |pane, cx| pane.current_dir(cx)), root.join("alpha"));

    cx.simulate_event(external_submit(alpha, alt));
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "Option copies into the sprung folder");
    assert!(root.join("notes.txt").exists(), "the source survives a copy");

    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert!(
        pane.read_with(&cx, |pane, cx| pane.selected_paths(cx)).contains(&root.join("notes.txt")),
        "Back reselects the surviving source"
    );
}

#[gpui::test]
fn a_sprung_folder_can_spring_deeper(cx: &mut TestAppContext) {
    let root = fixture("drop-spring-nested");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    let pane = pane(&view, &cx);
    let dir = |cx: &VisualTestContext| pane.read_with(cx, |pane, cx| pane.current_dir(cx));

    cx.simulate_event(external_entered(alpha, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(alpha, Default::default()));
    spring_delay(&mut cx, 601);
    settle(&view, &mut cx);
    assert_eq!(dir(&cx), root.join("alpha"));
    assert_eq!(cx.debug_bounds("row-inner").expect("inner row").center(), alpha, "the first row is now inner");

    cx.simulate_event(external_pending(alpha, Default::default()));
    spring_delay(&mut cx, 601);
    assert_eq!(dir(&cx), root.join("alpha/inner"), "the same stationary point springs again in the new geometry");

    cx.simulate_event(external_submit(alpha, Default::default()));
    settle(&view, &mut cx);
    assert!(root.join("alpha/inner/notes.txt").exists(), "the drop lands in the deeper folder");
}

#[gpui::test]
fn leaving_the_window_cancels_a_sprung_folder_and_restores_selection(cx: &mut TestAppContext) {
    let root = fixture("drop-spring-cancel");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let notes = cx.debug_bounds("row-notes.txt").expect("notes row").center();
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    cx.simulate_mouse_down(notes, gpui::MouseButton::Left, Default::default());
    cx.simulate_mouse_up(notes, gpui::MouseButton::Left, Default::default());
    cx.run_until_parked();
    let pane = pane(&view, &cx);
    assert_eq!(pane.read_with(&cx, |pane, cx| pane.selected_paths(cx)), [root.join("notes.txt")]);

    cx.simulate_event(external_entered(alpha, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(alpha, Default::default()));
    spring_delay(&mut cx, 601);
    assert_eq!(pane.read_with(&cx, |pane, cx| pane.current_dir(cx)), root.join("alpha"));

    cx.simulate_event(gpui::FileDropEvent::Exited);
    cx.run_until_parked();
    assert_eq!(pane.read_with(&cx, |pane, cx| pane.current_dir(cx)), root.to_path_buf(), "leave restores the origin");
    assert_eq!(
        pane.read_with(&cx, |pane, cx| pane.selected_paths(cx)),
        [root.join("notes.txt")],
        "the original selection survives"
    );
}

#[gpui::test]
fn a_path_segment_accepts_a_drop(cx: &mut TestAppContext) {
    let root = fixture("drop-path-segment");
    std::fs::write(root.join("alpha/inner.txt"), "x").expect("path source");
    let (view, mut cx) = open(cx, &root.join("alpha"));
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let target = root.canonicalize().expect("real root");
    let hit = view
        .read_with(&cx, |window, _| window.path_hits.borrow().clone())
        .into_iter()
        .find(|hit| hit.path.canonicalize().ok().as_deref() == Some(target.as_path()))
        .expect("root path segment");
    drop_at(&mut cx, hit.bounds.center(), vec![root.join("alpha/inner.txt")]);
    settle(&view, &mut cx);
    assert!(root.join("inner.txt").exists(), "the segment target received the file");
    assert!(!root.join("alpha/inner.txt").exists(), "…and the source left its folder");
}

#[gpui::test]
fn a_real_folder_search_result_accepts_a_drop(cx: &mut TestAppContext) {
    let root = fixture("drop-search-result");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    cx.simulate_input("alpha");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |window, _| window.search.clone()).expect("search");
    assert_eq!(search.read_with(&cx, |search, _| search.result_paths()), [root.join("alpha")]);
    let at = cx.debug_bounds("search-row-0").expect("alpha search row").center();
    drop_at(&mut cx, at, vec![root.join("notes.txt")]);
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "the search result's folder received the file");
    assert!(!root.join("notes.txt").exists(), "…and the source left the folder");
}

#[gpui::test]
fn a_copy_only_source_copies_on_the_same_volume(cx: &mut TestAppContext) {
    let root = fixture("drop-copy-only");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    let copy_only = gpui::ExternalDragOperations { copy: true, move_: false };
    cx.simulate_event(gpui::FileDropEvent::Entered {
        position: alpha,
        paths: gpui::ExternalPaths(vec![root.join("notes.txt")].into()),
        modifiers: Default::default(),
        operations: copy_only,
    });
    cx.simulate_event(gpui::FileDropEvent::Pending {
        position: alpha,
        modifiers: Default::default(),
        operations: copy_only,
    });
    cx.simulate_event(gpui::FileDropEvent::Submit {
        position: alpha,
        modifiers: Default::default(),
        operations: copy_only,
    });
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "a copy-only source still lands");
    assert!(root.join("notes.txt").exists(), "…and is not moved");
}

#[gpui::test]
fn a_drop_before_the_stationary_delay_does_not_spring_or_add_history(cx: &mut TestAppContext) {
    let root = fixture("drop-before-spring");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    let pane = pane(&view, &cx);
    cx.simulate_event(external_entered(alpha, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(alpha, Default::default()));
    cx.simulate_event(external_submit(alpha, Default::default()));
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "the drop still lands in the row's folder");
    assert_eq!(pane.read_with(&cx, |pane, cx| pane.current_dir(cx)), root.to_path_buf(), "no spring ran");
    assert!(!pane.read_with(&cx, |pane, _| pane.can_go_back()), "no spring means no extra Back step");
}

#[gpui::test]
fn switching_tabs_cancels_the_previous_tabs_spring(cx: &mut TestAppContext) {
    let root = fixture("drop-spring-tab");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    let pane = pane(&view, &cx);
    cx.simulate_event(external_entered(alpha, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(alpha, Default::default()));
    spring_delay(&mut cx, 601);
    assert_eq!(pane.read_with(&cx, |pane, cx| pane.current_dir(cx)), root.join("alpha"));

    cx.simulate_keystrokes("cmd-t");
    settle(&view, &mut cx);
    cx.simulate_mouse_move(gpui::point(px(400.), px(300.)), None, Default::default());
    cx.run_until_parked();
    assert_eq!(
        pane.read_with(&cx, |pane, cx| pane.current_dir(cx)),
        root.to_path_buf(),
        "the old tab is restored when its drag loses the active tab"
    );
}

#[gpui::test]
fn a_folded_path_segment_is_a_drop_target(cx: &mut TestAppContext) {
    let root = fixture("drop-folded-path");
    let deep = root.join("one/two/three/four/five");
    std::fs::create_dir_all(&deep).expect("deep fixture");
    let (view, mut cx) = open_sized(cx, &deep, 640., 500.);
    cx.run_until_parked();
    let folded = cx.debug_bounds("path-folded").expect("the narrow path folds");
    let hit = view
        .read_with(&cx, |window, _| window.path_hits.borrow().clone())
        .into_iter()
        .find(|hit| hit.bounds == folded)
        .expect("the folded ellipsis has a recorded target");
    assert!(hit.is_dir, "the ellipsis stands for the deepest hidden folder");
    assert!(deep.starts_with(&hit.path), "the target is an ancestor of the shown folder");
}

#[gpui::test]
fn dropping_on_a_folder_row_in_full_motion_moves_and_leaves_the_listing(cx: &mut TestAppContext) {
    let root = fixture("drop-row-full");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    drop_on(&mut cx, "row-alpha", vec![root.join("notes.txt")]);
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "dropped onto alpha: moved into it");
    assert!(!root.join("notes.txt").exists(), "…and left its old place");
    assert!(!names(&view, &cx).contains(&"notes.txt".to_owned()), "the source row left the list");
}

#[gpui::test]
fn a_move_starts_effects_on_the_source_and_the_target(cx: &mut TestAppContext) {
    let root = fixture("move-effects");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    let pane = pane(&view, &cx);
    cx.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            pane.start_effect(&[root.join("notes.txt")], Fx::MoveOut, cx);
            pane.start_effect(&[root.join("alpha")], Fx::Receive, cx);
        });
    });
    let effects = pane.read_with(&cx, |pane, cx| pane.effects(cx));
    assert!(effects.iter().any(|(name, fx)| name == "notes.txt" && *fx == Fx::MoveOut), "{effects:?}");
    assert!(effects.iter().any(|(name, fx)| name == "alpha" && *fx == Fx::Receive), "{effects:?}");
}

#[gpui::test]
fn dropping_on_a_folder_row_moves_into_that_folder(cx: &mut TestAppContext) {
    let root = fixture("drop-row");
    let (view, mut cx) = open(cx, &root);
    drop_on(&mut cx, "row-alpha", vec![root.join("notes.txt")]);
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "dropped onto alpha: moved into it");
    assert!(!root.join("notes.txt").exists(), "same volume: a move, like Finder");

    drop_on(&mut cx, "row-alpha", vec![root.join("alpha")]);
    settle(&view, &mut cx);
    assert!(root.join("alpha").is_dir(), "a folder dropped onto itself stays put");
    let message = cx.update(|_, cx| cx.global::<Operations>().message.clone());
    assert!(message.is_none_or(|(_, error)| !error), "…without an error");
}

#[gpui::test]
fn moving_the_selected_item_away_in_columns_selects_the_previous_row(cx: &mut TestAppContext) {
    let root = fixture("move-columns-selection");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("down down"); // notes.txt
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
    drop_on(&mut cx, "column-0-row-alpha", vec![root.join("notes.txt")]);
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "moved into alpha");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"), "the previous row is selected, as in Finder");
}

#[gpui::test]
fn dropping_on_the_list_moves_into_the_open_folder(cx: &mut TestAppContext) {
    let root = fixture("drop-list");
    let elsewhere = fixture("drop-elsewhere");
    let (view, mut cx) = open(cx, &root);
    drop_on(&mut cx, "row-notes.txt", vec![elsewhere.join("notes.txt")]);
    settle(&view, &mut cx);
    assert!(sheet_open(&view, &cx), "a file row is not a target: the drop lands in the folder, where the name clashes");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(root.join("notes 2.txt").exists(), "kept both");
    assert!(!elsewhere.join("notes.txt").exists(), "moved, not copied");
}

#[gpui::test]
fn dropping_in_column_view_targets_the_folder_under_the_pointer(cx: &mut TestAppContext) {
    let root = fixture("drop-columns");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    drop_on(&mut cx, "column-0-row-beta", vec![root.join("notes.txt")]);
    settle(&view, &mut cx);
    assert!(root.join("beta/notes.txt").exists());
}

// ----- U9: contextual tips -----

/// `root/` with `n` files, for the scroll trigger.
fn long_fixture(name: &str, n: usize) -> TestRoot {
    let root = TestRoot::new(&format!("crow-app-{name}-"));
    for i in 0..n {
        std::fs::write(root.join(format!("f{i:03}.txt")), "").expect("create fixture");
    }
    root
}

fn tip(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> Option<TipId> {
    view.read_with(cx, |w, _| w.tip)
}

fn tips_json(cx: &VisualTestContext) -> String {
    let file = cx.read(|cx| cx.global::<Ui>().state_dir.join(crow_core::TIPS_FILE));
    std::fs::read_to_string(file).unwrap_or_default()
}

/// A pointer scroll of `lines` up (negative delta) over `selector`.
fn scroll(cx: &mut VisualTestContext, selector: &'static str, lines: f32) {
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is laid out"));
    cx.simulate_event(gpui::ScrollEvent {
        position: bounds.center(),
        delta: gpui::ScrollDelta::Lines(gpui::point(0., -lines)),
        ..Default::default()
    });
}

/// Call `offer_tip` as a trigger would, with the test window.
fn offer(view: &Entity<CrowWindow>, id: TipId, cx: &mut VisualTestContext) {
    let window = cx.update(|_, cx| cx.windows()[0]);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.offer_tip(id, window, cx));
    })
    .expect("offer the tip");
}

#[gpui::test]
fn tip_got_it_retires_it(cx: &mut TestAppContext) {
    let root = long_fixture("tip-got-it", 250);
    let (view, mut cx) = open(cx, &root);
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter), "a long folder scroll suggests /");

    let button = cx.debug_bounds("tip-got-it").expect("the tip's button is laid out");
    cx.simulate_click(button.center(), Default::default());
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "Got it closes the tip");
    assert!(tips_json(&cx).contains("\"filter\""), "retired in the state file: {}", tips_json(&cx));

    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "shown once, never again");
}

#[gpui::test]
fn tip_no_tips_mutes_and_closes(cx: &mut TestAppContext) {
    let root = long_fixture("tip-no-tips", 250);
    let (view, mut cx) = open(cx, &root);
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter), "the scroll offers the tip");

    let elements = cx.update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec());
    let no = elements.iter().find(|element| element.selector.as_deref() == Some("tip-no-tips")).expect("the link");
    assert_eq!(no.role, Some(Role::Button));
    assert_eq!(no.label.as_deref(), Some("Don't show tips"));

    let button = cx.debug_bounds("tip-no-tips").expect("the link is laid out");
    cx.simulate_click(button.center(), Default::default());
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "the link closes the card");
    assert_eq!(cx.read_global::<Ui, _>(|ui, _| ui.settings.tips), TipsMode::Off);
    let settings = config_dir(&cx).join("settings.toml");
    wait_for_file(&mut cx, &settings, "tips = \"off\"");

    offer(&view, TipId::Search, &mut cx);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "the next tip does not appear");
}

#[gpui::test]
fn tip_does_not_cover_the_last_row(cx: &mut TestAppContext) {
    let root = long_fixture("tip-inset", 250);
    let (view, mut cx) = open(cx, &root);
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter), "the scroll offers the tip");
    // Reach the bottom: the last row is the list's bottom row.
    scroll(&mut cx, "file-list", 1000.);
    settle(&view, &mut cx);
    let tip = cx.debug_bounds("tip").expect("the tip card");
    let last = cx.debug_bounds("row-f249.txt").expect("the last row");
    assert!(last.bottom() <= tip.top() + px(1.), "last row {last:?} is above the tip {tip:?}");
}

#[gpui::test]
fn tip_closes_when_the_folder_changes(cx: &mut TestAppContext) {
    let root = long_fixture("tip-folder-change", 250);
    let (view, mut cx) = open(cx, &root);
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter));

    cx.simulate_keystrokes("cmd-up");
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "leaving the folder closes it");

    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "and it was already spent");
}

#[gpui::test]
fn tip_hints_off_suppresses_and_hides(cx: &mut TestAppContext) {
    let root = long_fixture("tip-hints-off", 250);
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "settings.toml", "hints = \"off\"\n");
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "hints = off shows no tips");

    write_config(&view, &mut cx, "settings.toml", "hints = \"auto\"\n");
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter), "auto allows tips");

    write_config(&view, &mut cx, "settings.toml", "hints = \"off\"\n");
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "turning hints off hides a tip on screen");
}

#[gpui::test]
fn tip_tips_off_suppresses_and_hides_but_keeps_hints(cx: &mut TestAppContext) {
    let root = long_fixture("tip-tips-off", 250);
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "settings.toml", "tips = \"off\"\n");
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "tips = off shows no tips");
    assert!(hint_labels(&bar_state(&view, &mut cx)).iter().any(|label| label == "filter"), "hints stay");

    write_config(&view, &mut cx, "settings.toml", "tips = \"auto\"\n");
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter), "auto allows tips");

    write_config(&view, &mut cx, "settings.toml", "tips = \"off\"\n");
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "turning tips off hides a tip on screen");
}

#[gpui::test]
fn tip_never_shows_while_busy(cx: &mut TestAppContext) {
    let root = long_fixture("tip-busy", 250);
    let (view, mut cx) = open(cx, &root);

    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(pane(&view, &cx).read_with(&cx, |pane, _| pane.is_renaming()), "a rename is open");
    offer(&view, TipId::Filter, &mut cx);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "no tip during a rename");
    assert!(!tips_json(&cx).contains("\"filter\""), "and it is not retired");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);

    for (open_keys, close_keys, open) in [("cmd-f", "escape", "search"), ("cmd-k", "escape", "palette")] {
        cx.simulate_keystrokes(open_keys);
        settle(&view, &mut cx);
        offer(&view, TipId::Filter, &mut cx);
        settle(&view, &mut cx);
        assert_eq!(tip(&view, &cx), None, "no tip while {open} is open");
        assert!(!tips_json(&cx).contains("\"filter\""), "{open} does not retire it");
        cx.simulate_keystrokes(close_keys);
        settle(&view, &mut cx);
    }

    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter), "the trigger still works after the overlays");

    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "opening search closes a shown tip");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
}

#[gpui::test]
fn tip_only_one_on_screen(cx: &mut TestAppContext) {
    let root = long_fixture("tip-one", 250);
    let (view, mut cx) = open(cx, &root);
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter));

    offer(&view, TipId::Search, &mut cx);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter), "the first tip stays; the second is refused");
}

#[gpui::test]
fn tip_scrolling_a_long_folder_suggests_the_filter_once(cx: &mut TestAppContext) {
    let root = long_fixture("tip-scroll", 250);
    let (view, mut cx) = open(cx, &root);
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter));

    let button = cx.debug_bounds("tip-got-it").expect("the tip's button");
    cx.simulate_click(button.center(), Default::default());
    settle(&view, &mut cx);
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None);
}

#[gpui::test]
fn tip_short_folder_scroll_does_nothing(cx: &mut TestAppContext) {
    let root = fixture("tip-short");
    let (view, mut cx) = open(cx, &root);
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "three entries are not a long folder");
}

#[gpui::test]
fn tip_using_the_key_retires_it(cx: &mut TestAppContext) {
    let root = long_fixture("tip-key", 250);
    let (view, mut cx) = open(cx, &root);
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter));

    cx.simulate_keystrokes("/");
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "using / closes the tip");
    assert!(tips_json(&cx).contains("\"filter\""), "and retires it");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
}

#[gpui::test]
fn tip_scroll_in_column_view(cx: &mut TestAppContext) {
    let root = long_fixture("tip-columns", 250);
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    scroll(&mut cx, "column-0", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter), "any column's scroll counts");
}

#[gpui::test]
fn tip_two_zero_match_filters_suggest_search(cx: &mut TestAppContext) {
    let root = fixture("tip-two-filters");
    let (view, mut cx) = open(cx, &root);
    for query in ["zzz", "qqq"] {
        cx.simulate_keystrokes("/");
        settle(&view, &mut cx);
        cx.simulate_input(query);
        settle(&view, &mut cx);
        cx.simulate_keystrokes("escape");
        settle(&view, &mut cx);
    }
    assert_eq!(tip(&view, &cx), Some(TipId::Search), "two zero-match filters suggest search");
    assert_eq!(
        view.read_with(&cx, |_, cx| crate::tips::key_text(TipId::Search, cx)),
        Some("⌘F".into()),
        "the tip shows the live key"
    );
}

#[gpui::test]
fn tip_zero_match_streak_resets_on_a_match(cx: &mut TestAppContext) {
    let root = fixture("tip-streak");
    let (view, mut cx) = open(cx, &root);
    for query in ["zzz", "al", "qqq"] {
        cx.simulate_keystrokes("/");
        settle(&view, &mut cx);
        cx.simulate_input(query);
        settle(&view, &mut cx);
        cx.simulate_keystrokes("escape");
        settle(&view, &mut cx);
    }
    assert_eq!(tip(&view, &cx), None, "a filter with matches resets the streak");
}

#[gpui::test]
fn tip_search_key_retires_it(cx: &mut TestAppContext) {
    let root = fixture("tip-search-key");
    let (view, mut cx) = open(cx, &root);
    for query in ["zzz", "qqq"] {
        cx.simulate_keystrokes("/");
        settle(&view, &mut cx);
        cx.simulate_input(query);
        settle(&view, &mut cx);
        cx.simulate_keystrokes("escape");
        settle(&view, &mut cx);
    }
    assert_eq!(tip(&view, &cx), Some(TipId::Search));

    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "using ⌘F closes the tip");
    assert!(tips_json(&cx).contains("\"search\""), "and retires it");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);

    for query in ["zzz", "qqq"] {
        cx.simulate_keystrokes("/");
        settle(&view, &mut cx);
        cx.simulate_input(query);
        settle(&view, &mut cx);
        cx.simulate_keystrokes("escape");
        settle(&view, &mut cx);
    }
    assert_eq!(tip(&view, &cx), None, "no second suggestion");
}

#[gpui::test]
fn tip_go_to_folder_for_a_recent_folder_suggests_the_palette(cx: &mut TestAppContext) {
    let root = fixture("tip-goto");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"), "visited alpha");
    cx.simulate_keystrokes("cmd-up");
    settle(&view, &mut cx);

    let recents = cx.read(|cx| cx.global::<Ui>().palette_recents.clone());
    assert!(recents.iter().any(|p| *p == root.join("alpha")), "alpha is recent: {recents:?}");
    cx.simulate_keystrokes("cmd-shift-g cmd-a");
    cx.simulate_input(&root.join("alpha").display().to_string());
    settle(&view, &mut cx);
    assert!(
        view.read_with(&cx, |w, _| w.palette.as_ref().is_some_and(|p| p.path.is_some())),
        "the typed path lists its parent"
    );
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
    assert_eq!(tip(&view, &cx), Some(TipId::GoTo), "a typed path for a recent folder suggests ⌘K");
    assert_eq!(view.read_with(&cx, |_, cx| crate::tips::key_text(TipId::GoTo, cx)), Some("⌘K".into()));
}

#[gpui::test]
fn tip_go_to_folder_for_a_new_folder_does_nothing(cx: &mut TestAppContext) {
    let root = fixture("tip-goto-new");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-shift-g cmd-a");
    cx.simulate_input(&root.join("beta").display().to_string());
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("beta"));
    assert_eq!(tip(&view, &cx), None, "a folder the palette did not know teaches nothing");
}

#[gpui::test]
fn tip_palette_key_retires_it(cx: &mut TestAppContext) {
    let root = fixture("tip-goto-key");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-down");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-up");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-shift-g cmd-a");
    cx.simulate_input(&root.join("alpha").display().to_string());
    settle(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::GoTo));

    cx.simulate_keystrokes("cmd-k");
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "using ⌘K closes the tip");
    assert!(tips_json(&cx).contains("\"go-to\""), "and retires it");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
}

#[gpui::test]
fn tip_state_survives_reload(cx: &mut TestAppContext) {
    let root = long_fixture("tip-reload", 250);
    let (view, mut cx) = open(cx, &root);
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter));
    let button = cx.debug_bounds("tip-got-it").expect("the tip's button");
    cx.simulate_click(button.center(), Default::default());
    settle(&view, &mut cx);
    assert!(tips_json(&cx).contains("\"filter\""));

    cx.update(|_, cx| crate::tips::reload_for_tests(cx));
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "the retired set survives a relaunch");

    // The relaunch cleared the cooldown, so a never-shown tip can still appear.
    for query in ["zzz", "qqq"] {
        cx.simulate_keystrokes("/");
        settle(&view, &mut cx);
        cx.simulate_input(query);
        settle(&view, &mut cx);
        cx.simulate_keystrokes("escape");
        settle(&view, &mut cx);
    }
    assert_eq!(tip(&view, &cx), Some(TipId::Search));
}

#[gpui::test]
fn tip_filter_dropped_by_navigation_counts(cx: &mut TestAppContext) {
    let root = fixture("tip-filter-nav");
    let (view, mut cx) = open(cx, &root);
    for _ in 0..2 {
        cx.simulate_keystrokes("/");
        settle(&view, &mut cx);
        cx.simulate_input("zzz");
        settle(&view, &mut cx);
        cx.simulate_keystrokes("cmd-up");
        settle(&view, &mut cx);
    }
    assert_eq!(tip(&view, &cx), Some(TipId::Search), "a filter dropped by navigation ends the session too");
}

#[gpui::test]
fn tip_closes_when_a_tab_is_clicked(cx: &mut TestAppContext) {
    let root = long_fixture("tip-tab-click", 250);
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-t");
    settle(&view, &mut cx);
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), Some(TipId::Filter));

    let bounds = cx.debug_bounds("tab-0").expect("other tab on screen");
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert_eq!(tip(&view, &cx), None, "switching tabs by click closes the tip");
    assert_eq!(view.read_with(&cx, |_, cx| crate::tips::owner(cx)), None, "and frees it app-wide");
}

#[gpui::test]
fn cursor_glide_sits_on_the_cursor_row(cx: &mut TestAppContext) {
    let root = long_fixture("glide", 50);
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    cx.simulate_keystrokes("down down");
    settle(&view, &mut cx);
    for _ in 0..20 {
        cx.executor().advance_clock(std::time::Duration::from_millis(50));
        cx.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        cx.run_until_parked();
    }
    let glide = cx.debug_bounds("glide").expect("the glide fill");
    let row = cx.debug_bounds("row-f002.txt").expect("the cursor row");
    assert!((glide.top() - row.top()).abs() <= px(1.), "glide {glide:?} vs row {row:?}");
}

#[gpui::test]
fn cursor_glide_stays_on_its_row_while_the_trackpad_scrolls(cx: &mut TestAppContext) {
    let root = long_fixture("glide-scroll", 80);
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    cx.simulate_keystrokes("down down down down down");
    settle(&view, &mut cx);
    let frames = |cx: &mut VisualTestContext, n: usize| {
        for _ in 0..n {
            cx.executor().advance_clock(std::time::Duration::from_millis(16));
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
            });
            cx.run_until_parked();
        }
    };
    frames(&mut cx, 30);
    let before = selected(&view, &cx);
    assert_eq!(before.as_deref(), Some("f005.txt"));
    let row = cx.debug_bounds("row-f005.txt").expect("the cursor row");
    // A trackpad scroll: precise pixel deltas, a few frames apart.
    for _ in 0..4 {
        cx.simulate_event(gpui::ScrollEvent {
            position: row.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-10.))),
            touch_phase: gpui::TouchPhase::Moved,
            ..Default::default()
        });
        frames(&mut cx, 1);
        let glide = cx.debug_bounds("glide").expect("the glide fill");
        let row = cx.debug_bounds("row-f005.txt").expect("the cursor row");
        assert!((glide.top() - row.top()).abs() <= px(1.), "mid-scroll: glide {glide:?} vs row {row:?}");
    }
    assert_eq!(selected(&view, &cx), before, "scrolling never moves the cursor");
    let moved = cx.debug_bounds("row-f005.txt").expect("the cursor row");
    assert!(moved.top() < row.top(), "the view scrolled: {moved:?} vs {row:?}");
}

#[gpui::test]
fn cursor_glide_stays_put_when_a_short_list_cannot_scroll(cx: &mut TestAppContext) {
    let root = long_fixture("glide-short", 6);
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    cx.simulate_keystrokes("down down");
    settle(&view, &mut cx);
    let frames = |cx: &mut VisualTestContext, n: usize| {
        for _ in 0..n {
            cx.executor().advance_clock(std::time::Duration::from_millis(16));
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
            });
            cx.run_until_parked();
        }
    };
    frames(&mut cx, 30);
    let row = cx.debug_bounds("row-f002.txt").expect("the cursor row");
    // Trackpad scrolls both ways on a list that fits: nothing may move.
    for dy in [-15., -15., 40., 40.] {
        cx.simulate_event(gpui::ScrollEvent {
            position: row.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(dy))),
            touch_phase: gpui::TouchPhase::Moved,
            ..Default::default()
        });
        frames(&mut cx, 1);
        let glide = cx.debug_bounds("glide").expect("the glide fill");
        let now = cx.debug_bounds("row-f002.txt").expect("the cursor row");
        assert_eq!(now.top(), row.top(), "the list cannot scroll");
        assert!((glide.top() - now.top()).abs() <= px(1.), "after {dy}: glide {glide:?} vs row {now:?}");
    }
}

fn disclose(mode: &str, cx: &mut TestAppContext) -> (Entity<CrowWindow>, VisualTestContext, PathBuf) {
    let root = fixture(&format!("disclose-{mode}"));
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, mode);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    assert_eq!(names(&view, &cx), ["alpha", "inner", "beta", "notes.txt"], "{mode}: alpha is open");
    (view, cx, root.to_path_buf())
}

#[gpui::test]
fn opening_a_folder_in_full_reveals_its_rows_and_slides_the_rest_down(cx: &mut TestAppContext) {
    use std::time::Duration;
    let (view, cx, root) = disclose("full", cx);
    let alpha = root.join("alpha");
    let probe =
        |ix, ms| pane(&view, &cx).read_with(&cx, |p, cx| p.disclosure_probe(&alpha, ix, Duration::from_millis(ms), cx));
    let (beta_shift, _, turn) = probe(2, 0).expect("a disclosure for alpha");
    assert_eq!(beta_shift, -1.0, "beta starts where inner lands");
    assert_eq!(turn, Some(0.0), "the chevron starts closed");
    let (_, inner_opacity, _) = probe(1, 0).expect("disclosure");
    assert_eq!(inner_opacity, 0.0, "inner shows as the gap opens");
    let (beta_mid, _, turn_mid) = probe(2, 60).expect("disclosure");
    assert!(beta_mid > -1.0 && beta_mid < 0.0, "beta slides down: {beta_mid}");
    let inner_mid = probe(1, 60).expect("disclosure").1;
    assert!(inner_mid > 0.0, "inner has started to show: {inner_mid}");
    assert!(turn_mid.is_some_and(|t| t > 0.0 && t < 1.0), "the chevron turns: {turn_mid:?}");
    assert_eq!(probe(2, 400).expect("disclosure"), (0.0, 1.0, None), "settled");
    assert!(pane(&view, &cx).read_with(&cx, |p, cx| p.animating(cx)), "frames keep coming while it moves");
}

#[gpui::test]
fn closing_a_folder_in_full_slides_the_rows_below_up(cx: &mut TestAppContext) {
    use std::time::Duration;
    let (view, mut cx, root) = disclose("full", cx);
    cx.simulate_keystrokes("left");
    settle(&view, &mut cx);
    assert_eq!(names(&view, &cx), ["alpha", "beta", "notes.txt"], "alpha is closed");
    let alpha = root.join("alpha");
    let probe =
        |ix, ms| pane(&view, &cx).read_with(&cx, |p, cx| p.disclosure_probe(&alpha, ix, Duration::from_millis(ms), cx));
    let (beta_shift, _, turn) = probe(1, 0).expect("a disclosure for alpha");
    assert_eq!(beta_shift, 1.0, "beta starts where it was");
    assert_eq!(turn, Some(1.0), "the chevron starts open");
    assert_eq!(probe(0, 0).expect("disclosure").0, 0.0, "alpha itself stays");
    assert_eq!(probe(1, 400).expect("disclosure"), (0.0, 1.0, None), "settled");
}

#[gpui::test]
fn opening_a_folder_in_low_fades_without_moving(cx: &mut TestAppContext) {
    use std::time::Duration;
    let (view, cx, root) = disclose("low", cx);
    let alpha = root.join("alpha");
    let probe =
        |ix, ms| pane(&view, &cx).read_with(&cx, |p, cx| p.disclosure_probe(&alpha, ix, Duration::from_millis(ms), cx));
    let (_, inner_opacity, turn) = probe(1, 40).expect("a disclosure for alpha");
    assert!(inner_opacity > 0.0 && inner_opacity < 1.0, "inner fades in: {inner_opacity}");
    assert_eq!(turn, None, "Low turns the chevron at once");
    assert_eq!(probe(2, 0).expect("disclosure").0, 0.0, "Low moves nothing");
}

#[gpui::test]
fn opening_a_folder_with_motion_off_changes_in_one_frame(cx: &mut TestAppContext) {
    let (view, cx, root) = disclose("off", cx);
    let alpha = root.join("alpha");
    let probe = pane(&view, &cx).read_with(&cx, |p, cx| p.disclosure_probe(&alpha, 1, std::time::Duration::ZERO, cx));
    assert_eq!(probe, None, "off records nothing");
    assert!(!pane(&view, &cx).read_with(&cx, |p, cx| p.animating(cx)), "and asks for no frames");
}

#[gpui::test]
fn cursor_glide_lags_at_most_one_row(cx: &mut TestAppContext) {
    let root = long_fixture("glide-lag", 50);
    let (_view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    // Hold ↓ at the usual repeat: one row every 30 ms.
    for _ in 0..5 {
        cx.simulate_keystrokes("down");
        cx.executor().advance_clock(std::time::Duration::from_millis(30));
        cx.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        cx.run_until_parked();
    }
    let glide = cx.debug_bounds("glide").expect("the glide fill");
    let row = cx.debug_bounds("row-f005.txt").expect("the cursor row");
    let lag = f32::from(row.top()) - f32::from(glide.top());
    assert!(lag.abs() <= crate::pane::ROW_HEIGHT + 1.0, "the fill lags {lag} px: {glide:?} vs {row:?}");
}

#[gpui::test]
fn tip_sits_above_the_bar_at_the_right_edge(cx: &mut TestAppContext) {
    let root = long_fixture("tip-layout", 250);
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    scroll(&mut cx, "file-list", 60.);
    settle(&view, &mut cx);
    let tip = cx.debug_bounds("tip").expect("the tip is laid out");
    let viewport = cx.update(|window, _| window.viewport_size());
    assert_eq!(tip.right(), viewport.width - px(12.), "12 px from the right edge");
    assert_eq!(tip.bottom(), viewport.height - px(crate::bottom_bar::HEIGHT + 8.), "8 px above the bottom bar");
    assert!(tip.size.width >= px(280.) && tip.size.width <= px(440.), "{:?}", tip.size);
}

// ----- click on empty space -----

fn list_focused(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) -> bool {
    let focus = pane(view, cx).read_with(cx, |p, _| p.focus_handle().clone());
    cx.update(|window, _| focus.is_focused(window))
}

/// A point in the list body below the last row.
fn below_rows(cx: &mut VisualTestContext, last_row: &'static str) -> gpui::Point<gpui::Pixels> {
    let row = cx.debug_bounds(last_row).unwrap_or_else(|| panic!("{last_row} is on screen"));
    point(row.center().x, row.bottom() + px(40.))
}

#[gpui::test]
fn click_below_rows_clears_the_selection(cx: &mut TestAppContext) {
    let root = fixture("empty-click-list");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down shift-down");
    assert_eq!(selected_names(&view, &cx), ["beta", "notes.txt"]);

    let empty = below_rows(&mut cx, "row-notes.txt");
    cx.simulate_click(empty, gpui::Modifiers::default());
    assert!(selected_names(&view, &cx).is_empty(), "a click on empty space deselects");
    assert_eq!(selected(&view, &cx), None, "…and leaves no cursor");
    assert!(list_focused(&view, &mut cx), "focus stays on the list");

    cx.simulate_keystrokes("down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "↓ starts again from the first row");
}

#[gpui::test]
fn escape_clears_the_selection_when_nothing_else_is_open(cx: &mut TestAppContext) {
    let root = fixture("escape-deselect");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"));

    cx.simulate_keystrokes("escape");
    assert_eq!(selected(&view, &cx), None, "Escape clears the cursor");
    assert!(selected_names(&view, &cx).is_empty(), "and the selection");

    // The filter owns the first Escape; the next one clears the selection.
    cx.simulate_keystrokes("down /");
    cx.simulate_input("a");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.is_filtering()), "Escape closed the filter");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "the selection survived the filter close");
    cx.simulate_keystrokes("escape");
    assert_eq!(selected(&view, &cx), None, "the next Escape cleared it");
}

#[gpui::test]
fn escape_cancels_a_pending_vim_mark_before_deselecting(cx: &mut TestAppContext) {
    let root = fixture("escape-vim-mark");
    let (view, mut cx) = open(cx, &root);
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("down m");
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, _| p.pending_hint()), Some("Mark this folder: type a letter"));

    cx.simulate_keystrokes("escape");
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, _| p.pending_hint()), None, "Escape cancelled the mark");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"), "and kept the selection");

    cx.simulate_keystrokes("escape");
    assert_eq!(selected(&view, &cx), None, "the next Escape clears the selection");
}

#[gpui::test]
fn click_in_the_row_gutter_clears_the_selection(cx: &mut TestAppContext) {
    let root = fixture("empty-click-gutter");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down");
    let row = cx.debug_bounds("row-beta").expect("beta row");
    cx.simulate_click(point(row.left() - px(4.), row.center().y), gpui::Modifiers::default());
    assert!(selected_names(&view, &cx).is_empty(), "the gutter beside a row is empty space");
}

#[gpui::test]
fn click_on_a_row_still_selects_it(cx: &mut TestAppContext) {
    let root = fixture("empty-click-row");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down");
    click_selector(&mut cx, "row-notes.txt");
    assert_eq!(selected_names(&view, &cx), ["notes.txt"]);
    // The row's press must not leave the next empty-space click ignored.
    let empty = below_rows(&mut cx, "row-notes.txt");
    cx.simulate_click(empty, gpui::Modifiers::default());
    assert!(selected_names(&view, &cx).is_empty());
}

#[gpui::test]
fn cmd_or_shift_click_on_empty_space_keeps_the_selection(cx: &mut TestAppContext) {
    let root = fixture("empty-click-modifiers");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down shift-down");
    let empty = below_rows(&mut cx, "row-notes.txt");
    cx.simulate_click(empty, gpui::Modifiers::command());
    assert_eq!(selected_names(&view, &cx), ["beta", "notes.txt"], "Cmd-click on empty space");
    cx.simulate_click(empty, gpui::Modifiers::shift());
    assert_eq!(selected_names(&view, &cx), ["beta", "notes.txt"], "Shift-click on empty space");
}

#[gpui::test]
fn click_on_empty_space_in_a_column_closes_the_columns_right_of_it(cx: &mut TestAppContext) {
    let root = fixture("empty-click-columns");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3 right");
    settle(&view, &mut cx);
    // alpha is selected in column 0 and its contents are column 1, with focus there and
    // its first item (the folder inner) selected, so inner's contents are column 2.
    let count = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.folder_count());
    let focused = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.focused_index());
    assert_eq!((count(&cx), focused(&cx)), (3, 1));

    let empty = below_rows(&mut cx, "column-1-row-inner");
    cx.simulate_click(empty, gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert_eq!((count(&cx), focused(&cx)), (2, 1), "inner's column closes; alpha's stays focused");
    assert!(selected_names(&view, &cx).is_empty());

    let empty = below_rows(&mut cx, "column-0-row-notes.txt");
    cx.simulate_click(empty, gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert_eq!(focused(&cx), 0, "the clicked column takes focus");
    assert_eq!(count(&cx), 1, "the columns to its right close");
    assert!(selected_names(&view, &cx).is_empty(), "nothing is selected in it");
    assert!(list_focused(&view, &mut cx));
    cx.simulate_keystrokes("down");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));
}

#[gpui::test]
fn click_on_empty_space_commits_a_rename(cx: &mut TestAppContext) {
    let root = fixture("rename-empty-click");
    let (view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "row-notes.txt");
    cx.simulate_keystrokes("enter");
    cx.simulate_input("renamed");
    let empty = below_rows(&mut cx, "row-notes.txt");
    cx.simulate_click(empty, gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.is_renaming()), "the rename closed");
    assert!(root.join("renamed.txt").exists(), "and was applied");
    assert!(!root.join("notes.txt").exists());
}

#[gpui::test]
fn click_inside_the_rename_field_keeps_it_open(cx: &mut TestAppContext) {
    let root = fixture("rename-field-click");
    let (view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "row-notes.txt");
    cx.simulate_keystrokes("enter");
    cx.simulate_input("renamed");
    // Render the field as focused so Escape reaches it.
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let field = cx.debug_bounds("row-name-notes.txt").expect("the rename field").center();
    cx.simulate_click(field, gpui::Modifiers::default());
    settle(&view, &mut cx);
    assert!(pane(&view, &cx).read_with(&cx, |p, _| p.is_renaming()), "clicking the field keeps the rename");
    assert!(root.join("notes.txt").exists(), "and does not apply it");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(!pane(&view, &cx).read_with(&cx, |p, _| p.is_renaming()));
}

#[gpui::test]
fn rename_field_in_the_list_has_room_for_its_text(cx: &mut TestAppContext) {
    let root = fixture("rename-field-width");
    let (view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "row-notes.txt");
    cx.simulate_keystrokes("enter");
    cx.simulate_input("renamed");
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let field = cx.debug_bounds("row-name-notes.txt").expect("the rename field");
    assert!(field.size.width > px(40.), "the field is wide enough for the typed name; got {:?}", field.size);
    assert!(pane(&view, &cx).read_with(&cx, |p, _| p.is_renaming()), "the rename is still open");
}

// ----- context menu -----

use crate::palette::CommandId;

fn right_click(cx: &mut VisualTestContext, at: gpui::Point<gpui::Pixels>) {
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
    cx.simulate_mouse_up(at, gpui::MouseButton::Right, gpui::Modifiers::default());
}

fn row_center(cx: &mut VisualTestContext, selector: &'static str) -> gpui::Point<gpui::Pixels> {
    cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is on screen")).center()
}

fn open_menu(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> Option<crate::context_menu::MenuKind> {
    pane(view, cx).read_with(cx, |p, _| p.context_menu())
}

/// Pick the menu line running `id`, as a click on it would.
fn choose(view: &Entity<CrowWindow>, cx: &mut VisualTestContext, id: CommandId) {
    let kind = open_menu(view, cx).expect("a menu is open");
    let ix = crate::context_menu::slots(kind).iter().position(|slot| *slot == Some(id)).expect("in the menu");
    let pane = pane(view, cx);
    pane.update_in(cx, |p, window, cx| p.choose_context_item(Some(ix), window, cx));
    cx.run_until_parked();
}

#[gpui::test]
fn right_click_on_an_unselected_row_selects_it_first(cx: &mut TestAppContext) {
    use crate::context_menu::MenuKind;
    let root = fixture("context-row");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down shift-down");
    let alpha = row_center(&mut cx, "row-alpha");
    right_click(&mut cx, alpha);
    assert_eq!(selected_names(&view, &cx), ["alpha"], "Finder selects the row it opens the menu for");
    assert_eq!(open_menu(&view, &cx), Some(MenuKind::Items));
    assert!(list_focused(&view, &mut cx));
}

#[gpui::test]
fn right_click_inside_the_selection_keeps_it(cx: &mut TestAppContext) {
    use crate::context_menu::MenuKind;
    let root = fixture("context-selection");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down shift-down");
    let beta = row_center(&mut cx, "row-beta");
    right_click(&mut cx, beta);
    assert_eq!(selected_names(&view, &cx), ["beta", "notes.txt"]);
    assert_eq!(open_menu(&view, &cx), Some(MenuKind::Items));

    choose(&view, &mut cx, CommandId::MoveToTrash);
    settle(&view, &mut cx);
    assert!(!root.join("beta").exists() && !root.join("notes.txt").exists(), "both went to the Trash");
    assert!(root.join("alpha").exists());
    assert_eq!(open_menu(&view, &cx), None, "the menu is closed");
}

#[gpui::test]
fn ctrl_click_opens_the_menu_like_a_right_click(cx: &mut TestAppContext) {
    use crate::context_menu::MenuKind;
    let root = fixture("context-ctrl");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down");
    let notes = row_center(&mut cx, "row-notes.txt");
    cx.simulate_click(notes, gpui::Modifiers::control());
    assert_eq!(selected_names(&view, &cx), ["notes.txt"]);
    assert_eq!(open_menu(&view, &cx), Some(MenuKind::Items));

    // Dismissing the menu runs nothing.
    let pane = pane(&view, &cx);
    pane.update_in(&mut cx, |p, window, cx| p.choose_context_item(None, window, cx));
    cx.run_until_parked();
    assert_eq!(open_menu(&view, &cx), None);
    assert_eq!(selected_names(&view, &cx), ["notes.txt"]);

    let empty = below_rows(&mut cx, "row-notes.txt");
    cx.simulate_click(empty, gpui::Modifiers::control());
    assert_eq!(open_menu(&view, &cx), Some(MenuKind::Folder), "Ctrl-click on empty space");
    assert!(selected_names(&view, &cx).is_empty());
}

#[gpui::test]
fn right_click_on_empty_space_offers_new_folder(cx: &mut TestAppContext) {
    use crate::context_menu::MenuKind;
    let root = fixture("context-empty");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down");
    let empty = below_rows(&mut cx, "row-notes.txt");
    right_click(&mut cx, empty);
    assert!(selected_names(&view, &cx).is_empty(), "empty space deselects, as in Finder");
    assert_eq!(open_menu(&view, &cx), Some(MenuKind::Folder));

    choose(&view, &mut cx, CommandId::NewFolder);
    settle(&view, &mut cx);
    cx.run_until_parked();
    let renaming = pane(&view, &cx).read_with(&cx, |p, cx| p.rename_text(cx));
    assert_eq!(renaming.as_deref(), Some("untitled folder"), "created, and its rename started as with ⇧⌘N");
    assert!(root.join("untitled folder").is_dir());
}

#[gpui::test]
fn right_click_in_a_column_works_on_that_column(cx: &mut TestAppContext) {
    use crate::context_menu::MenuKind;
    let root = fixture("context-columns");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-3 right");
    settle(&view, &mut cx);
    let count = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.folder_count());
    let focused = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.focused_index());

    let notes = row_center(&mut cx, "column-0-row-notes.txt");
    right_click(&mut cx, notes);
    settle(&view, &mut cx);
    assert_eq!((focused(&cx), count(&cx)), (0, 1), "the first column takes focus; a file opens no column");
    assert_eq!(selected_names(&view, &cx), ["notes.txt"]);
    assert_eq!(open_menu(&view, &cx), Some(MenuKind::Items));

    choose(&view, &mut cx, CommandId::Duplicate);
    settle(&view, &mut cx);
    assert!(root.join("notes copy.txt").exists(), "Duplicate ran on the column's selection");

    let empty = below_rows(&mut cx, "column-0-row-notes.txt");
    right_click(&mut cx, empty);
    assert_eq!(open_menu(&view, &cx), Some(MenuKind::Folder));
    assert!(selected_names(&view, &cx).is_empty());
}

#[gpui::test]
fn copy_path_puts_the_selected_paths_on_the_clipboard(cx: &mut TestAppContext) {
    let root = fixture("copy-path");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down shift-down cmd-alt-c");
    let text = cx.read(|cx| crate::effects::recording(cx).and_then(|recorder| recorder.text()));
    let expected = format!("{}\n{}", root.join("beta").display(), root.join("notes.txt").display());
    assert_eq!(text.as_deref(), Some(expected.as_str()), "⌥⌘C copies one path per line");
    let message = cx.read(|cx| cx.global::<Operations>().message.clone());
    assert_eq!(message.map(|(text, _)| text.to_string()).as_deref(), Some("Copied 2 paths"));

    // With nothing selected it copies the folder's own path, as Finder does.
    let empty = below_rows(&mut cx, "row-notes.txt");
    cx.simulate_click(empty, gpui::Modifiers::default());
    cx.simulate_keystrokes("cmd-alt-c");
    let text = cx.read(|cx| crate::effects::recording(cx).and_then(|recorder| recorder.text()));
    assert_eq!(text, Some(root.display().to_string()));

    // And from the menu.
    let alpha = row_center(&mut cx, "row-alpha");
    right_click(&mut cx, alpha);
    choose(&view, &mut cx, CommandId::CopyPath);
    let text = cx.read(|cx| crate::effects::recording(cx).and_then(|recorder| recorder.text()));
    assert_eq!(text, Some(root.join("alpha").display().to_string()));

    // The empty-space menu offers it too, and copies the shown folder.
    let empty = below_rows(&mut cx, "row-notes.txt");
    right_click(&mut cx, empty);
    choose(&view, &mut cx, CommandId::CopyPath);
    let text = cx.read(|cx| crate::effects::recording(cx).and_then(|recorder| recorder.text()));
    assert_eq!(text, Some(root.display().to_string()), "empty space copies the folder shown");
}

#[gpui::test]
fn context_menu_lines_use_the_menu_bar_names_and_keys(cx: &mut TestAppContext) {
    use crate::context_menu::{MenuKind, MenuState, entries};
    use crow_macos::{ContextMenuEntry, MenuShortcut};
    let root = fixture("context-lines");
    let (view, mut cx) = open(cx, &root);
    let line = |cx: &mut VisualTestContext, title: &str| {
        let state = MenuState { selected: 1, selected_folders: 0, can_paste: false, ..MenuState::default() };
        cx.update(|_, cx| entries(MenuKind::Items, state, crate::keys::KeyScope::List, cx))
            .into_iter()
            .find(|entry| matches!(entry, ContextMenuEntry::Item { title: t, .. } if t == title))
            .unwrap_or_else(|| panic!("{title} is in the menu"))
    };
    let shortcut =
        |key: &str, cmd: bool, alt: bool| Some(MenuShortcut { key: key.into(), cmd, alt, ..Default::default() });
    assert_eq!(
        line(&mut cx, "Move to Trash"),
        ContextMenuEntry::Item {
            title: "Move to Trash".into(),
            shortcut: shortcut("backspace", true, false),
            enabled: true,
            checked: false
        }
    );
    assert_eq!(
        line(&mut cx, "Paste"),
        ContextMenuEntry::Item {
            title: "Paste".into(),
            shortcut: shortcut("v", true, false),
            enabled: false,
            checked: false
        },
        "nothing to paste"
    );
    assert_eq!(
        line(&mut cx, "Copy Path"),
        ContextMenuEntry::Item {
            title: "Copy Path".into(),
            shortcut: shortcut("c", true, true),
            enabled: true,
            checked: false
        }
    );
    assert_eq!(
        line(&mut cx, "Show Info"),
        ContextMenuEntry::Item {
            title: "Show Info".into(),
            shortcut: shortcut("i", true, false),
            enabled: true,
            checked: false
        }
    );
    // The Vim layer's `y y` can't be shown in a native menu; ⌘C still is.
    use_vim(&view, &mut cx);
    assert_eq!(
        line(&mut cx, "Copy"),
        ContextMenuEntry::Item {
            title: "Copy".into(),
            shortcut: shortcut("c", true, false),
            enabled: true,
            checked: false
        }
    );
}

// ----- fuzzer runner -----

/// Recreate the H1 tree from scratch: the usual fixture plus a few hundred files,
/// then the edge kinds. Every seed and every shrink trial starts here, so one
/// run's trash, rename or mode-000 folder cannot change the next one.
fn reset_tree(root: &Path, files: usize, edge: &EdgeTree, seed: u64) {
    crow_fs::testing::remove_tree(root).expect("reset fuzz tree");
    std::fs::create_dir_all(root.join("alpha/inner")).expect("fuzz tree");
    std::fs::create_dir_all(root.join("beta")).expect("fuzz tree");
    std::fs::write(root.join("notes.txt"), "hello\n").expect("fuzz tree");
    for i in 0..files {
        std::fs::write(root.join(format!("file-{i:03}.txt")), "x").expect("fuzz file");
    }
    for i in 0..20 {
        std::fs::create_dir_all(root.join(format!("dir-{i:02}/inner"))).expect("fuzz dir");
    }
    if !edge.is_empty() {
        crow_fs::testing::make_tree(root, edge, seed).expect("edge tree");
    }
}

fn fuzz_sidebar_toml(root: &Path) -> String {
    format!(
        "pinned_tags = [\"Red\"]\n[[group]]\nname = \"Favorites\"\nitems = [\n  {{ path = \"{}\" }},\n  {{ path = \"{}\" }},\n]\n[recent]\nshow = false\n[locations]\nshow = false\n[projects]\nroot = \"{}\"\n",
        root.join("alpha").display(),
        root.join("beta").display(),
        root.display()
    )
}

/// The M9 surfaces a run should find on screen: one saved query, a local icon
/// pack the settings select, and the Explorer-style path field. (The pinned
/// tag lives in `fuzz_sidebar_toml`.)
fn fuzz_seed_m9(view: &Entity<CrowWindow>, tree: &Path, cx: &mut VisualTestContext) {
    let config = config_dir(cx);
    let pack = config.join("icon-packs/fuzz");
    std::fs::create_dir_all(&pack).expect("pack dir");
    std::fs::write(
        pack.join("pack.toml"),
        "api = 1\nname = \"Fuzz\"\n[generic]\nfile = { icon = \"glyph.svg\", color = \"accent\" }\nfolder = { icon = \"glyph.svg\", color = \"base0D\" }\n",
    )
    .expect("pack");
    std::fs::write(
        pack.join("glyph.svg"),
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 4h16v16H4z"/></svg>"#,
    )
    .expect("glyph");
    std::fs::write(config.join("settings.toml"), "icon_pack = \"fuzz\"\npath_bar = \"explorer\"\n").expect("settings");
    write_config(
        view,
        cx,
        "saved-queries.toml",
        &format!(
            "[[query]]\nid = \"fuzz-notes\"\nname = \"Fuzz notes\"\nscope = \"folder\"\nroot = \"{}\"\ntext = \"file\"\nmatch = \"names\"\n",
            tree.display()
        ),
    );
}

/// A fuzz tree that restores mode-000 entries before deleting, including when a
/// run fails or unwinds.
struct FuzzRoot {
    path: PathBuf,
    _guard: TestParent,
}

impl std::ops::Deref for FuzzRoot {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for FuzzRoot {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for FuzzRoot {
    fn drop(&mut self) {
        let _ = crow_fs::testing::remove_tree(&self.path);
    }
}

fn fuzz_tree(name: &str, files: usize) -> FuzzRoot {
    let (guard, root) = temp_root(&format!("crow-app-{name}-"));
    reset_tree(&root, files, &EdgeTree::default(), 0);
    FuzzRoot { path: root, _guard: guard }
}

/// What a run builds and how it behaves. The seed stays a separate argument so
/// the shrinker can replay a candidate under the same tree and churn setting.
#[derive(Clone)]
struct FuzzOptions {
    files: usize,
    edge: EdgeTree,
    churn: bool,
}

impl FuzzOptions {
    fn new(files: usize, edge: EdgeTree, churn: bool) -> Self {
        FuzzOptions { files, edge, churn }
    }

    fn without_churn(&self) -> Self {
        FuzzOptions { churn: false, ..self.clone() }
    }
}

fn close_all_windows(cx: &mut TestAppContext) {
    for _ in 0..3 {
        let handles = cx.update(|cx| cx.windows());
        if handles.is_empty() {
            return;
        }
        for handle in handles {
            handle.update(cx, |_, window, _| window.remove_window()).ok();
        }
        cx.run_until_parked();
    }
    assert!(cx.update(|cx| cx.windows().is_empty()), "windows did not close");
}

/// `debug_bounds` wants `&'static str`; fixed chrome selectors are matched here.
fn static_selector(selector: &str) -> Option<&'static str> {
    Some(match selector {
        "toolbar" => "toolbar",
        "toolbar-go-to" => "toolbar-go-to",
        "toolbar-search" => "toolbar-search",
        "path-bar" => "path-bar",
        "file-list" => "file-list",
        "table-header" => "table-header",
        "columns" => "columns",
        "preview" => "preview",
        "filter-field" => "filter-field",
        "filter-search-footer" => "filter-search-footer",
        "search-field" => "search-field",
        "search-done" => "search-done",
        "search-scope-bar" => "search-scope-bar",
        "search-skip-switch" => "search-skip-switch",
        "search-footer" => "search-footer",
        "search-skipped-link" => "search-skipped-link",
        "search-idle" => "search-idle",
        "palette-commands-token" => "palette-commands-token",
        "palette-empty" => "palette-empty",
        "sheet-panel" => "sheet-panel",
        "sheet-scrim" => "sheet-scrim",
        "sheet-confirm" => "sheet-confirm",
        "sheet-cancel" => "sheet-cancel",
        "theme-list" => "theme-list",
        "tip" => "tip",
        "tip-got-it" => "tip-got-it",
        _ => return None,
    })
}

fn selector_bounds(
    view: &Entity<CrowWindow>,
    selector: &str,
    cx: &mut VisualTestContext,
) -> Option<gpui::Bounds<gpui::Pixels>> {
    if let Some(bounds) = view.read_with(cx, |window, cx| window.debug_selector_bounds(selector, cx)) {
        return Some(bounds);
    }
    if let Some(selector) = static_selector(selector) {
        return cx.debug_bounds(selector);
    }
    cx.update(|window, _| window.debug_bounds(selector))
}

fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "panic".to_owned()
    }
}

fn apply_step(
    view: &Entity<CrowWindow>,
    step: &crate::fuzz::Step,
    tree: &Path,
    cx: &mut VisualTestContext,
) -> Result<(), crate::fuzz::Violation> {
    use crate::fuzz::Step;
    if let Step::Keys(keys) = step
        && keys == "cmd-w"
        && view.read_with(cx, |window, _| window.tab_count()) <= 1
    {
        return Ok(());
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match step {
        Step::Keys(keys) => cx.simulate_keystrokes(keys),
        Step::Type(text) => cx.simulate_input(text),
        Step::Click(selector) => {
            if let Some(bounds) = selector_bounds(view, selector, cx) {
                cx.simulate_click(bounds.center(), gpui::Modifiers::default());
            }
        }
        Step::ClickWith(selector, mods) => {
            if let Some(bounds) = selector_bounds(view, selector, cx) {
                cx.simulate_click(bounds.center(), crate::fuzz::modifiers(*mods));
            }
        }
        Step::Drag(from, to, mods) => {
            if let (Some(from), Some(to)) = (selector_bounds(view, from, cx), selector_bounds(view, to, cx)) {
                let modifiers = crate::fuzz::modifiers(*mods);
                let (start, end) = (from.center(), to.center());
                cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
                cx.simulate_mouse_move(start + (end - start) * 0.5, Some(gpui::MouseButton::Left), modifiers);
                cx.simulate_mouse_move(end, Some(gpui::MouseButton::Left), modifiers);
                cx.simulate_mouse_up(end, gpui::MouseButton::Left, modifiers);
            }
        }
        Step::RightClick(selector, choice) => {
            if let Some(bounds) = selector_bounds(view, selector, cx) {
                let at = bounds.center();
                let menu = |choice: Option<usize>, cx: &mut VisualTestContext| {
                    cx.update(|_, cx| {
                        crate::effects::recording(cx).expect("recording effects").set_context_menu_choice(choice)
                    })
                };
                menu(*choice, cx);
                cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
                cx.simulate_mouse_up(at, gpui::MouseButton::Right, gpui::Modifiers::default());
                menu(None, cx);
            }
        }
        Step::Resize(width, height) => cx.simulate_resize(gpui::size(gpui::px(*width), gpui::px(*height))),
        Step::Settle => crate::fuzz::settle(view, cx),
        Step::AdvanceClock(ms) => cx.executor().advance_clock(Duration::from_millis(*ms)),
        Step::DeleteShownFolder => {
            let dir = view.read_with(cx, |window, cx| window.pane().read(cx).current_dir(cx));
            if dir.starts_with(tree) {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        Step::ReplaceShownFolder => {
            let dir = view.read_with(cx, |window, cx| window.pane().read(cx).current_dir(cx));
            if dir.starts_with(tree) {
                let _ = std::fs::remove_dir_all(&dir);
                let _ = std::fs::create_dir_all(&dir);
                for i in 0..3 {
                    let _ = std::fs::write(dir.join(format!("replaced-{i}.txt")), "replaced\n");
                }
            }
        }
    }));
    match result {
        Ok(()) => Ok(()),
        Err(payload) => Err(crate::fuzz::Violation::new("panic", panic_text(payload))),
    }
}

fn check_windows(cx: &mut VisualTestContext, deep: bool, root: Option<&Path>) -> Vec<crate::fuzz::Violation> {
    let handles = cx.update(|_, cx| cx.windows());
    let mut out = Vec::new();
    for handle in handles {
        if let Some(view) = handle.downcast::<CrowWindow>()
            && let Ok(found) = view.update(&mut cx.cx, |window_view, window, cx| {
                // Only the window in front has a focus to check: another window (Settings,
                // a second Crow window) being key leaves this one's handle stale by design.
                window_view.check_invariants_with_focus(window, cx, deep, root, window.is_window_active())
            })
        {
            out.extend(found);
        } else if let Some(view) = handle.downcast::<crate::settings_window::SettingsWindow>()
            && let Ok(found) = view.update(&mut cx.cx, |settings, window, cx| settings.check_invariants(window, cx))
        {
            out.extend(found);
        }
    }
    out
}

/// A deep listing mismatch gets a bounded retry: the trash watcher and the
/// folder poll can land a few frames after the operation itself finishes.
fn check_all_windows(cx: &mut VisualTestContext, deep: bool, root: Option<&Path>) -> Vec<crate::fuzz::Violation> {
    let mut found = check_windows(cx, deep, root);
    if deep && found.iter().any(|violation| violation.check == "listing") {
        for _ in 0..25 {
            std::thread::sleep(Duration::from_millis(20));
            cx.executor().advance_clock(Duration::from_millis(50));
            cx.run_until_parked();
            found = check_windows(cx, deep, root);
            if !found.iter().any(|violation| violation.check == "listing") {
                break;
            }
        }
    }
    found
}

/// Typed paths and the palette can leave the temp tree; bring the pane back so
/// the rest of the run (and the listing check) stays in H1's tree.
fn keep_in_tree(view: &Entity<CrowWindow>, tree: &Path, cx: &mut VisualTestContext) {
    let dir = view.read_with(cx, |window, cx| window.pane().read(cx).current_dir(cx));
    if dir.starts_with(tree) {
        return;
    }
    view.update(cx, |window, cx| {
        let pane = window.pane().clone();
        pane.update(cx, |pane, cx| pane.navigate(tree.to_path_buf(), cx));
    });
    crate::fuzz::settle(view, cx);
}

fn apply_and_check(
    view: &Entity<CrowWindow>,
    step: &crate::fuzz::Step,
    tree: &Path,
    churn: Option<&ChurnHandle>,
    cx: &mut VisualTestContext,
) -> Result<(), crate::fuzz::Violation> {
    crate::fuzz::logs::reset();
    let deep = matches!(step, crate::fuzz::Step::Settle);
    // A deep listing check compares the pane to the disk: quiet the churn first.
    if deep && let Some(churn) = churn {
        churn.pause();
    }
    let result: Result<(), crate::fuzz::Violation> = (|| {
        apply_step(view, step, tree, cx)?;
        // The step ran with churn active; `keep_in_tree` may navigate back and
        // settle, and churn would keep the folder busy until the 6 s bound
        // (seed 1794851559033176001, churn on). Quiet the disk for the check.
        if !deep && let Some(churn) = churn {
            churn.pause();
        }
        keep_in_tree(view, tree, cx);
        cx.run_until_parked();
        if deep {
            // Panels slide; the layout oracle judges the layout at rest.
            for _ in 0..3 {
                cx.executor().advance_clock(Duration::from_millis(400));
                cx.update(|window, _| window.refresh());
                cx.run_until_parked();
            }
        }
        if let Some(violation) = check_all_windows(cx, deep, Some(tree)).into_iter().next() {
            return Err(violation);
        }
        if crate::fuzz::logs::errors() > 0 {
            return Err(crate::fuzz::Violation::new("log", "an error was logged"));
        }
        Ok(())
    })();
    if let Some(churn) = churn {
        churn.resume();
    }
    // The recorder is a test observation buffer; a run does not read it, so
    // drop each step's calls instead of letting them pile up.
    cx.update(|_, cx| {
        if let Some(recorder) = crate::effects::recording(cx) {
            recorder.clear();
        }
    });
    result
}

/// Confine a fuzz run to `tree`:
/// - every file operation outside it is refused (and reported as `jail`);
/// - "home" is the tree, so Go Home, `~` and search's Home scope stay inside;
/// - a right-click's menu closes unless the step picks an item (the native
///   menu always closes; unanswered, the pane or sidebar would stay "menu open").
fn fuzz_confine(tree: &Path, cx: &mut VisualTestContext) {
    cx.update(|_, cx| {
        cx.global_mut::<crate::operations::Operations>().jail = Some(tree.to_path_buf());
        cx.global_mut::<Ui>().home = tree.to_path_buf();
        crate::effects::recording(cx).expect("recording effects").set_context_menu_choice(None);
    });
}

fn fuzz_setup(
    tree: &Path,
    seed: u64,
    options: &FuzzOptions,
    cx: &mut TestAppContext,
) -> (Entity<CrowWindow>, VisualTestContext) {
    close_all_windows(cx);
    reset_tree(tree, options.files, &options.edge, seed);
    let (view, mut cx) = open(cx, tree);
    // The Projects section lists Git repositories directly inside the root: two real ones.
    for repo in ["alpha", "beta"] {
        let status = std::process::Command::new("git").arg("-C").arg(tree.join(repo)).args(["init", "-q"]).status();
        assert!(status.is_ok_and(|status| status.success()), "git init {repo}");
    }
    cx.update(|_, cx| {
        crate::git::set_enabled_for_test(cx, true);
        cx.global_mut::<crate::operations::Operations>().disk_churn = options.churn;
    });
    write_config(&view, &mut cx, "sidebar.toml", &fuzz_sidebar_toml(tree));
    fuzz_seed_m9(&view, tree, &mut cx);
    fuzz_confine(tree, &mut cx);
    crate::fuzz::logs::install();
    // Both runs and replays start with the icon pack loaded, even when the
    // pack scan finishes after the saved-query reload.
    for _ in 0..100 {
        cx.run_until_parked();
        let ready = cx.read(|cx| {
            cx.global::<crate::icon_packs::IconPacks>().snapshot().choices().iter().any(|choice| choice.id == "fuzz")
        });
        if ready {
            return (view, cx);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("the seeded icon pack never loaded");
}

fn replay_script(
    script: &[crate::fuzz::Step],
    tree: &Path,
    seed: u64,
    options: &FuzzOptions,
    cx: &mut TestAppContext,
) -> Result<(), crate::fuzz::Violation> {
    let (view, mut cx) = fuzz_setup(tree, seed, options, cx);
    let churn_handle = options.churn.then(|| Churn::start(tree, seed));
    for step in script {
        apply_and_check(&view, step, tree, churn_handle.as_ref(), &mut cx)?;
    }
    if let Some(churn) = &churn_handle {
        churn.pause();
    }
    crate::fuzz::settle(&view, &mut cx);
    let found = check_all_windows(&mut cx, true, Some(tree)).into_iter().next();
    drop(churn_handle);
    found.map_or(Ok(()), Err)
}

fn fuzz_run(
    seed: u64,
    steps: usize,
    tree: &Path,
    options: &FuzzOptions,
    cx: &mut TestAppContext,
) -> Result<crate::fuzz::Script, Box<crate::fuzz::Failure>> {
    use crate::fuzz::{Failure, Script, StepGen, state};
    let (view, mut cx) = fuzz_setup(tree, seed, options, cx);
    let mut churn_handle = options.churn.then(|| Churn::start(tree, seed));
    let mut generator = StepGen::new(seed);
    let mut script = Vec::new();
    for index in 0..steps {
        let state = state(&view, &mut cx);
        let step = generator.next(&state);
        script.push(step.clone());
        if let Err(violation) = apply_and_check(&view, &step, tree, churn_handle.as_ref(), &mut cx) {
            // Printed before shrinking, which can take long: a killed run still names the seed.
            println!(
                "seed {seed} step {index}: {} — {} (tree {}, churn {}; shrinking…)",
                violation.check,
                violation.detail,
                options.edge.label(),
                options.churn
            );
            drop(churn_handle.take());
            let shrunk = shrink(&script, &violation, tree, seed, options, &mut cx.cx);
            let reproduces =
                !options.churn || fails_without_churn(&shrunk, &violation, tree, seed, options, &mut cx.cx);
            return Err(Box::new(Failure {
                seed,
                step: index,
                violation,
                script: shrunk,
                original: Script(script),
                tree: options.edge.spec(),
                churn: options.churn,
                reproduces_without_churn: reproduces,
            }));
        }
    }
    if let Some(churn) = &churn_handle {
        churn.pause();
    }
    crate::fuzz::settle(&view, &mut cx);
    let found = check_all_windows(&mut cx, true, Some(tree)).into_iter().next();
    drop(churn_handle);
    if let Some(violation) = found {
        println!(
            "seed {seed} step {steps}: {} — {} (tree {}, churn {}; shrinking…)",
            violation.check,
            violation.detail,
            options.edge.label(),
            options.churn
        );
        let shrunk = shrink(&script, &violation, tree, seed, options, &mut cx.cx);
        let reproduces = !options.churn || fails_without_churn(&shrunk, &violation, tree, seed, options, &mut cx.cx);
        return Err(Box::new(Failure {
            seed,
            step: steps,
            violation,
            script: shrunk,
            original: Script(script),
            tree: options.edge.spec(),
            churn: options.churn,
            reproduces_without_churn: reproduces,
        }));
    }
    Ok(Script(script))
}

fn settings_handle(cx: &mut TestAppContext) -> Option<WindowHandle<crate::settings_window::SettingsWindow>> {
    cx.update(|cx| cx.windows().into_iter().find_map(|handle| handle.downcast()))
}

fn settings_state(
    view: &Entity<crate::settings_window::SettingsWindow>,
    cx: &mut VisualTestContext,
) -> crate::fuzz::GenState {
    cx.update(|window, cx| crate::fuzz::settings_state_for(view.read(cx), window, cx))
}

/// The window's shown settings versus `settings.toml`. A write can land a few
/// turns after the control changes, so the settle step retries; this is the
/// final answer.
fn settings_file_mismatch(cx: &mut VisualTestContext) -> Option<crate::fuzz::Violation> {
    let config = cx.read_global::<Ui, _>(|ui, _| ui.config_dir.clone());
    let shown = cx.read_global::<Ui, _>(|ui, _| ui.settings.clone());
    match crow_core::load_settings(&config) {
        Ok(file) if file == shown => None,
        Ok(file) => Some(crate::fuzz::Violation::new(
            "settings file",
            format!("the window shows {shown:?} but settings.toml says {file:?}"),
        )),
        Err(error) => {
            Some(crate::fuzz::Violation::new("settings file", format!("settings.toml does not load: {error}")))
        }
    }
}

fn apply_settings_step(step: &crate::fuzz::Step, cx: &mut VisualTestContext) -> Result<(), crate::fuzz::Violation> {
    use crate::fuzz::Step;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match step {
        Step::Keys(keys) => cx.simulate_keystrokes(keys),
        Step::Type(text) => cx.simulate_input(text),
        Step::Click(selector) => {
            if let Some(bounds) = cx.update(|window, _| window.debug_bounds(selector)) {
                cx.simulate_click(bounds.center(), gpui::Modifiers::default());
            }
        }
        Step::Settle => {
            cx.run_until_parked();
            for _ in 0..40 {
                if settings_file_mismatch(cx).is_none() {
                    break;
                }
                cx.executor().advance_clock(Duration::from_millis(10));
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        Step::AdvanceClock(ms) => cx.executor().advance_clock(Duration::from_millis(*ms)),
        _ => {}
    }));
    match result {
        Ok(()) => Ok(()),
        Err(payload) => Err(crate::fuzz::Violation::new("panic", panic_text(payload))),
    }
}

fn apply_settings_and_check(
    view: &Entity<crate::settings_window::SettingsWindow>,
    step: &crate::fuzz::Step,
    cx: &mut VisualTestContext,
) -> Result<(), crate::fuzz::Violation> {
    crate::fuzz::logs::reset();
    apply_settings_step(step, cx)?;
    cx.run_until_parked();
    if let Some(violation) = cx.update(|window, cx| view.read(cx).check_invariants(window, cx)).into_iter().next() {
        return Err(violation);
    }
    if matches!(step, crate::fuzz::Step::Settle)
        && let Some(violation) = settings_file_mismatch(cx)
    {
        return Err(violation);
    }
    if crate::fuzz::logs::errors() > 0 {
        return Err(crate::fuzz::Violation::new("log", "an error was logged"));
    }
    Ok(())
}

#[gpui::test]
fn settings_shortcut_captures_the_invoking_browser_folder(cx: &mut TestAppContext) {
    let tree = fuzz_tree("settings-invoking-folder", 1);
    let (_, mut bcx) = open(cx, &tree.path);
    bcx.simulate_keystrokes("cmd-,");
    assert_eq!(bcx.read_global::<crate::ui::Ui, _>(|ui, _| ui.settings_folder.clone()), Some(tree.path.clone()));
}

#[gpui::test]
fn settings_default_view_reaches_two_browser_windows(cx: &mut TestAppContext) {
    let tree = fuzz_tree("settings-two-windows", 4);
    let (first, fcx) = open(cx, &tree.path);
    let second_dir = tree.path.join("second");
    std::fs::create_dir_all(&second_dir).unwrap();
    let second: WindowHandle<CrowWindow> = fcx
        .cx
        .update(|cx| {
            cx.open_window(WindowOptions::default(), |window, cx| {
                cx.new(|cx| CrowWindow::new(second_dir.clone(), false, None, window, cx))
            })
        })
        .expect("second window");
    let mut scx = VisualTestContext::from_window(second.into(), &fcx.cx);
    let second_view = second.root(&mut scx).expect("second root");
    settle(&second_view, &mut scx);
    assert_eq!(pane(&first, &fcx).read_with(&fcx, |pane, _| pane.mode()), ViewMode::List);
    assert_eq!(pane(&second_view, &scx).read_with(&scx, |pane, _| pane.mode()), ViewMode::List);

    fcx.cx.update(|cx| crate::ui::save_defaults_change(crow_core::DefaultsChange::View(ViewMode::Gallery), None, cx));
    for _ in 0..400 {
        fcx.cx.run_until_parked();
        if pane(&first, &fcx).read_with(&fcx, |pane, _| pane.mode()) == ViewMode::Gallery
            && pane(&second_view, &scx).read_with(&scx, |pane, _| pane.mode()) == ViewMode::Gallery
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(pane(&first, &fcx).read_with(&fcx, |pane, _| pane.mode()), ViewMode::Gallery);
    assert_eq!(
        pane(&second_view, &scx).read_with(&scx, |pane, _| pane.mode()),
        ViewMode::Gallery,
        "gallery as defaults reaches every browser window"
    );

    fcx.cx.update(|cx| crate::ui::save_defaults_change(crow_core::DefaultsChange::View(ViewMode::Columns), None, cx));
    for _ in 0..400 {
        fcx.cx.run_until_parked();
        if pane(&first, &fcx).read_with(&fcx, |pane, _| pane.mode()) == ViewMode::Columns
            && pane(&second_view, &scx).read_with(&scx, |pane, _| pane.mode()) == ViewMode::Columns
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(pane(&first, &fcx).read_with(&fcx, |pane, _| pane.mode()), ViewMode::Columns);
    assert_eq!(
        pane(&second_view, &scx).read_with(&scx, |pane, _| pane.mode()),
        ViewMode::Columns,
        "the published views generation reaches every browser window"
    );
}

#[gpui::test]
fn settings_keyboard_search_categories_and_edits(cx: &mut TestAppContext) {
    close_all_windows(cx);
    let tree = fuzz_tree("settings-keyboard", 4);
    let (_browser, mut bcx) = open(cx, &tree.path);
    bcx.update(|_, cx| crate::settings_window::open(cx));
    bcx.run_until_parked();
    let handle = settings_handle(&mut bcx.cx).expect("settings window");
    let mut scx = VisualTestContext::from_window(handle.into(), &bcx.cx);
    let view = handle.root(&mut scx).expect("settings root");
    let draw = |scx: &mut VisualTestContext| {
        scx.update(|window, cx| {
            let clear = window.draw(cx);
            clear.clear(cx);
        });
        scx.run_until_parked();
    };
    draw(&mut scx);
    assert!(scx.update(|window, cx| view.read(cx).search_focused_for_tests(window, cx)), "⌘, focuses search");

    scx.simulate_input("vim");
    draw(&mut scx);
    assert_eq!(view.read_with(&scx, |view, _| view.query_for_tests().to_owned()), "vim");
    assert!(scx.update(|window, _| window.debug_bounds("settings-keymap-control").is_some()), "the result paints");
    assert!(
        scx.update(|window, _| window.debug_bounds("settings-theme-control").is_none()),
        "nonmatching controls are not mounted"
    );

    scx.simulate_keystrokes("tab");
    // Vim motions is a switch: Space flips it.
    scx.simulate_keystrokes("space");
    let config = scx.read_global::<crate::ui::Ui, _>(|ui, _| ui.config_dir.clone());
    for _ in 0..100 {
        scx.run_until_parked();
        if std::fs::read_to_string(config.join("settings.toml")).is_ok_and(|text| text.contains("keymap = \"vim\"")) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        std::fs::read_to_string(config.join("settings.toml")).unwrap().contains("keymap = \"vim\""),
        "a result edits the same file the category page would"
    );

    scx.simulate_keystrokes("escape");
    draw(&mut scx);
    assert_eq!(view.read_with(&scx, |view, _| view.query_for_tests().to_owned()), "", "the first Esc clears search");
    assert!(
        scx.update(|window, cx| view.read(cx).search_focused_for_tests(window, cx)),
        "clearing returns focus to search"
    );

    scx.simulate_keystrokes("tab");
    scx.simulate_keystrokes("down");
    scx.simulate_keystrokes("enter");
    assert_eq!(
        view.read_with(&scx, |view, _| view.category_id_for_tests()),
        "appearance",
        "arrows choose sidebar rows"
    );

    scx.simulate_keystrokes("tab");
    scx.simulate_keystrokes("cmd-f");
    draw(&mut scx);
    assert!(
        scx.update(|window, cx| view.read(cx).search_focused_for_tests(window, cx)),
        "⌘F returns to Settings search from a control"
    );
}

/// I2b: drive the Settings window as a second fuzz surface. Same generator,
/// caps and error-log recorder as H1; its own keymap and control selectors.
fn settings_run(seed: u64, steps: usize, cx: &mut TestAppContext) -> Result<(), Box<crate::fuzz::Failure>> {
    use crate::fuzz::{Failure, Script, StepGen};
    close_all_windows(cx);
    let tree = fuzz_tree(&format!("settings-{seed}"), 6);
    let (browser, mut bcx) = open(cx, &tree);
    bcx.update(|_, cx| crate::settings_window::open(cx));
    bcx.run_until_parked();
    let handle = settings_handle(&mut bcx.cx).expect("settings window");
    let mut scx = VisualTestContext::from_window(handle.into(), &bcx.cx);
    let view = handle.root(&mut scx).expect("settings root");
    scx.update(|window, cx| {
        let clear = window.draw(cx);
        clear.clear(cx);
    });
    scx.run_until_parked();
    let painted = scx.update(|window, _| window.debug_interactive_elements().expect("recorded").len());
    assert!(painted > 0, "the Settings window painted no interactive elements");
    crate::fuzz::logs::install();
    let mut generator = StepGen::new(seed);
    let mut script = Vec::new();
    let failure = |step: usize, violation: crate::fuzz::Violation, script: Vec<crate::fuzz::Step>| {
        Box::new(Failure {
            seed,
            step,
            violation,
            script: Script(script.clone()),
            original: Script(script),
            tree: "settings".to_owned(),
            churn: false,
            reproduces_without_churn: true,
        })
    };
    for index in 0..steps {
        let state = settings_state(&view, &mut scx);
        let step = generator.next_settings(&state);
        script.push(step.clone());
        if let Err(violation) = apply_settings_and_check(&view, &step, &mut scx) {
            println!("settings seed {seed} step {index}: {} — {}", violation.check, violation.detail);
            return Err(failure(index, violation, script));
        }
    }
    crate::fuzz::settle(&browser, &mut bcx);
    // The last step may have started a write; settle it like any other step.
    if let Err(violation) = apply_settings_and_check(&view, &crate::fuzz::Step::Settle, &mut scx) {
        println!("settings seed {seed} step {steps}: {} — {}", violation.check, violation.detail);
        return Err(failure(steps, violation, script));
    }
    Ok(())
}

/// The plan asks whether a churn finding still fails without churn.
fn fails_without_churn(
    script: &crate::fuzz::Script,
    target: &crate::fuzz::Violation,
    tree: &Path,
    seed: u64,
    options: &FuzzOptions,
    cx: &mut TestAppContext,
) -> bool {
    let quiet = options.without_churn();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| replay_script(&script.0, tree, seed, &quiet, cx))) {
        Ok(Err(found)) => found.check == target.check,
        Ok(Ok(())) => false,
        Err(_) => target.check == "panic",
    }
}

/// Delta debugging: drop halves, then single steps, then shorten `Type` strings.
/// Each candidate runs in a fresh window; the trial cap keeps a finding bounded.
/// A candidate counts only when it fails the same check as `target`, so the
/// shrink cannot slip to a different bug. A trial replays the whole candidate,
/// so long scripts are slow: the shrink stops after `CROW_FUZZ_SHRINK_SECS`
/// (default 60) and returns the shortest failing script found so far.
fn shrink(
    script: &[crate::fuzz::Step],
    target: &crate::fuzz::Violation,
    tree: &Path,
    seed: u64,
    options: &FuzzOptions,
    cx: &mut TestAppContext,
) -> crate::fuzz::Script {
    use crate::fuzz::{Script, Step};
    let mut best = script.to_vec();
    let trials = std::cell::Cell::new(0usize);
    let budget = std::env::var("CROW_FUZZ_SHRINK_SECS").ok().and_then(|value| value.parse().ok()).unwrap_or(60);
    let deadline = Instant::now() + Duration::from_secs(budget);
    let best_len = std::cell::Cell::new(best.len());
    let fails = |candidate: &[Step], cx: &mut TestAppContext| {
        if candidate.is_empty() || trials.get() >= 300 {
            return false;
        }
        if Instant::now() >= deadline {
            // Out of time: stop every loop below and keep the best so far.
            trials.set(300);
            println!("shrink stopped after {budget} s at {} steps", best_len.get());
            return false;
        }
        trials.set(trials.get() + 1);
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            replay_script(candidate, tree, seed, options, cx)
        })) {
            Ok(Err(found)) => found.check == target.check,
            Ok(Ok(())) => false,
            Err(_) => target.check == "panic",
        }
    };
    let mut changed = true;
    while changed && trials.get() < 300 {
        changed = false;
        let mut chunk = best.len() / 2;
        while chunk >= 1 && trials.get() < 300 {
            let mut i = 0;
            while i < best.len() && trials.get() < 300 {
                let mut candidate = best.clone();
                candidate.drain(i..(i + chunk).min(best.len()));
                if fails(&candidate, cx) {
                    best = candidate;
                    best_len.set(best.len());
                    changed = true;
                } else {
                    i += chunk;
                }
            }
            chunk /= 2;
        }
        let mut i = 0;
        while i < best.len() && trials.get() < 300 {
            let mut candidate = best.clone();
            candidate.remove(i);
            if fails(&candidate, cx) {
                best = candidate;
                best_len.set(best.len());
                changed = true;
            } else {
                i += 1;
            }
        }
        for i in 0..best.len() {
            if trials.get() >= 300 {
                break;
            }
            if let Step::Type(text) = &best[i] {
                for shorter in [String::new(), text.chars().next().map(|c| c.to_string()).unwrap_or_default()] {
                    if shorter == *text {
                        continue;
                    }
                    let mut candidate = best.clone();
                    candidate[i] = Step::Type(shorter);
                    if fails(&candidate, cx) {
                        best = candidate;
                        changed = true;
                        break;
                    }
                }
            }
        }
    }
    Script(best)
}

/// The replay entry point the printed scripts use.
fn replay(
    cx: &mut TestAppContext,
    tree: &Path,
    files: usize,
    script: crate::fuzz::Script,
) -> Vec<crate::fuzz::Violation> {
    let options = FuzzOptions::new(files, EdgeTree::default(), false);
    replay_script(&script.0, tree, 0, &options, cx).err().into_iter().collect()
}

/// The replay entry point for edge-tree and churn findings.
fn replay_with(
    cx: &mut TestAppContext,
    tree: &Path,
    files: usize,
    edge: &EdgeTree,
    seed: u64,
    churn: bool,
    script: crate::fuzz::Script,
) -> Vec<crate::fuzz::Violation> {
    let options = FuzzOptions::new(files, edge.clone(), churn);
    replay_script(&script.0, tree, seed, &options, cx).err().into_iter().collect()
}

#[gpui::test]
fn the_fuzz_jail_refuses_operations_outside_the_tree(cx: &mut TestAppContext) {
    let root = fixture("fuzz-jail");
    let (view, mut cx) = open(cx, &root);
    // Jail to alpha/: notes.txt, in the root, is outside it.
    fuzz_confine(&root.join("alpha"), &mut cx);
    click_selector(&mut cx, "row-notes.txt");
    cx.simulate_keystrokes("cmd-backspace");
    settle(&view, &mut cx);
    assert!(root.join("notes.txt").exists(), "the trash was refused");
    let found = violations(&view, &mut cx);
    assert!(found.iter().any(|violation| violation.check == "jail"), "{found:?}");
}

#[gpui::test]
fn fuzzed_right_click_runs_the_chosen_item(cx: &mut TestAppContext) {
    use crate::context_menu::{MenuKind, slots};
    use crate::fuzz::Step;
    use crate::palette::CommandId;
    let tree = fuzz_tree("fuzz-menu", 40);
    let trash = slots(MenuKind::Items).iter().position(|slot| *slot == Some(CommandId::MoveToTrash));
    let found = replay(
        cx,
        &tree,
        40,
        crate::script![
            Step::RightClick("row-file-000.txt".into(), trash),
            Step::RightClick("row-file-001.txt".into(), None)
        ],
    );
    assert!(found.is_empty(), "{found:?}");
    assert!(!tree.join("file-000.txt").exists(), "the chosen item ran");
    assert!(tree.join("file-001.txt").exists(), "a dismissed menu does nothing");
}

#[gpui::test]
fn deleting_the_shown_folder_keeps_the_invariants(cx: &mut TestAppContext) {
    use crate::fuzz::Step;
    let tree = fuzz_tree("fuzz-delete", 40);
    let found = replay(
        cx,
        &tree,
        40,
        crate::script![
            Step::Click("row-alpha".into()),
            Step::Keys("cmd-down".into()),
            Step::DeleteShownFolder,
            Step::Settle
        ],
    );
    assert!(found.is_empty(), "{found:?}");
    assert!(!tree.join("alpha").exists(), "the shown folder is gone");
}

#[gpui::test]
fn a_replaced_root_lists_the_disk_after_a_new_window(cx: &mut TestAppContext) {
    // fuzz_long seed 1795350625255522000, shrunk: the listing kept the replaced files
    // while the disk held only `alpha`.
    use crate::fuzz::Step;
    let tree = fuzz_tree("fuzz-replace-root", 40);
    let found = replay(
        cx,
        &tree,
        40,
        crate::script![
            Step::DeleteShownFolder,
            Step::Keys("cmd-n".into()),
            Step::ReplaceShownFolder,
            Step::Keys("cmd-shift-.".into()),
            Step::Keys("cmd-k".into()),
            Step::Keys("enter".into()),
            Step::ReplaceShownFolder
        ],
    );
    assert!(found.is_empty(), "{found:?}");
}

#[gpui::test]
fn replace_shown_folder_reloads(cx: &mut TestAppContext) {
    use crate::fuzz::Step;
    let tree = fuzz_tree("fuzz-replace", 40);
    let found = replay(
        cx,
        &tree,
        40,
        crate::script![
            Step::Click("row-alpha".into()),
            Step::Keys("cmd-down".into()),
            Step::ReplaceShownFolder,
            Step::Settle
        ],
    );
    assert!(found.is_empty(), "{found:?}");
    let mut names: Vec<String> = std::fs::read_dir(tree.join("alpha"))
        .expect("the folder was recreated")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["replaced-0.txt", "replaced-1.txt", "replaced-2.txt"]);
}

/// I2's test: churn for 2 s on a 1k tree, then pause and compare the listing to
/// the disk (H1's invariant 6 on purpose).
#[gpui::test]
fn churn_run_then_settle_listing_equals_disk(cx: &mut TestAppContext) {
    let tree = fuzz_tree("fuzz-churn", 1000);
    let (view, mut cx) = open(cx, &tree);
    write_config(&view, &mut cx, "sidebar.toml", &fuzz_sidebar_toml(&tree));
    fuzz_confine(&tree, &mut cx);
    crate::fuzz::logs::install();
    let churn = Churn::start(&tree, 7);
    std::thread::sleep(Duration::from_secs(2));
    assert!(churn.operations() > 0, "churn ran");
    churn.pause();
    crate::fuzz::settle(&view, &mut cx);
    let found = check_all_windows(&mut cx, true, Some(&tree));
    assert!(found.is_empty(), "{found:?}");
}

#[gpui::test]
fn edge_tree_replay_lists_a_long_name(cx: &mut TestAppContext) {
    use crate::fuzz::Step;
    let edge = EdgeTree::single(crow_fs::testing::EdgeKind::LongName);
    let tree = fuzz_tree("fuzz-edge-replay", 40);
    let found = replay_with(cx, &tree, 40, &edge, 1, false, crate::script![Step::Settle]);
    assert!(found.is_empty(), "{found:?}");
    assert!(tree.join(format!("{}.txt", "a".repeat(251))).exists(), "the edge tree was built");
}

/// H4 #7: replacing the shown root left some old rows, because a watcher event
/// naming the root is not a child change. FSEvents delivers that event on its
/// own schedule: the bug failed 2 of 17 runs before the fix, so loop to make the
/// guard reliable rather than depending on one lucky run.
#[gpui::test]
fn replacing_the_shown_folder_reloads(cx: &mut TestAppContext) {
    use crate::fuzz::Step;
    let tree = fuzz_tree("fuzz-replace-root", 40);
    for run in 0..20 {
        let found = replay(cx, &tree, 40, crate::script![Step::ReplaceShownFolder, Step::Settle]);
        assert!(found.is_empty(), "run {run}: {found:?}");
    }
}

/// H4 #6: a name with a newline used to panic GPUI's text shaping when its row
/// was drawn. The tall window draws every row; `alt-down` forces a frame.
#[gpui::test]
fn newline_in_a_name_does_not_panic_the_list(cx: &mut TestAppContext) {
    use crate::fuzz::Step;
    let tree = fuzz_tree("fuzz-newline-name", 40);
    let edge = EdgeTree::single(crow_fs::testing::EdgeKind::Newline);
    let found = replay_with(
        cx,
        &tree,
        0,
        &edge,
        1,
        false,
        crate::script![Step::Resize(1280.0, 1000.0), Step::Keys("alt-down".into())],
    );
    assert!(found.is_empty(), "{found:?}");
}

/// H4 #6 follow-up: the delete sheet names the file, and the bar draws operation
/// errors that name it. Both used to reach GPUI's text shaping raw.
#[gpui::test]
fn newline_in_a_name_does_not_panic_the_sheet_or_the_bar(cx: &mut TestAppContext) {
    let root = fixture("newline-sheet-bar");
    std::fs::write(root.join("line\nbreak.txt"), "x").expect("write");
    let (view, mut cx) = open(cx, &root);
    // Rows: alpha, beta, line\nbreak.txt, notes.txt.
    cx.simulate_keystrokes("down down cmd-alt-backspace");
    settle(&view, &mut cx);
    assert!(sheet_open(&view, &cx), "the delete sheet is open");
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    cx.update(|_, cx| crate::operations::message("“line\nbreak.txt” no longer exists", true, cx));
    settle(&view, &mut cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let message = cx.update(|_, cx| {
        cx.global::<crate::operations::Operations>().message.as_ref().map(|(text, _)| text.to_string())
    });
    assert_eq!(message.as_deref(), Some("“line break.txt” no longer exists"));
}

/// H4 #6 follow-up: a folder that fails to open names itself in the bar's error.
#[gpui::test]
fn newline_in_a_folder_error_does_not_panic_the_bar(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt;

    let root = fixture("newline-folder-error");
    let unreadable = root.join("no\nread");
    std::fs::create_dir(&unreadable).expect("mkdir");
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    let (view, mut cx) = open(cx, &root);
    // Rows: alpha, beta, no\nread, notes.txt.
    cx.simulate_keystrokes("down down cmd-down");
    settle(&view, &mut cx);
    let error = bar_state(&view, &mut cx).error.map(|error| error.text.to_string());
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o755)).ok();
    let error = error.expect("the bar shows the load error");
    assert!(error.contains("no read"), "{error:?}");
    assert!(!error.contains('\n'), "{error:?}");
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

/// H4 #6 follow-up: the activity sheet draws a rename's old and new names.
#[gpui::test]
fn newline_in_a_rename_label_does_not_panic_the_activity(cx: &mut TestAppContext) {
    let root = fixture("newline-activity");
    std::fs::write(root.join("line\nbreak.txt"), "x").expect("write");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down down enter");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-a");
    cx.simulate_input("renamed.txt");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(!root.join("line\nbreak.txt").exists(), "the rename applied");
    cx.simulate_keystrokes("alt-cmd-l");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, cx| w.activity_open(cx)), "the activity sheet is open");
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

#[gpui::test]
fn fuzz_run_and_replay_start_from_the_same_seeded_surfaces(cx: &mut TestAppContext) {
    let tree = fuzz_tree("fuzz-setup-parity", 10);
    let options = FuzzOptions::new(10, EdgeTree::default(), false);
    let seed = 1;
    let script = fuzz_run(seed, 1, &tree, &options, cx).unwrap_or_else(|failure| panic!("{}", failure.print()));
    let assert_seeded = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let ui = cx.global::<Ui>();
            assert_eq!(ui.settings.icon_pack, "fuzz");
            assert_eq!(ui.settings.path_bar, crow_core::PathBarMode::Explorer);
            assert!(ui.saved_queries.queries.iter().any(|query| query.id.as_str() == "fuzz-notes"));
            let choices = cx.global::<crate::icon_packs::IconPacks>().snapshot().choices();
            assert!(choices.iter().any(|choice| choice.id == "fuzz"));
        });
    };
    let state = |cx: &mut TestAppContext| {
        let window = cx.read(|cx| cx.windows().iter().find_map(|w| w.downcast::<CrowWindow>())).unwrap();
        window.update(cx, |w, window, cx| crate::fuzz::state_for(w, window, cx)).expect("read fuzz window")
    };
    assert_seeded(cx);
    let run = state(cx);
    replay_script(&script.0, &tree, seed, &options, cx).expect("replay recorded first step");
    assert_seeded(cx);
    let replay = state(cx);
    assert_eq!(run.selectors, replay.selectors);
    assert_eq!(run.active_keys, replay.active_keys);
    assert_eq!((run.tabs, run.windows, run.text_focused), (replay.tabs, replay.windows, replay.text_focused));
}

/// A run that drives every open browser window, not only the first. Opens a second
/// window with the first step, then each step goes to a window picked from the
/// seed; the invariants already cover every window. TST-6: the second window used
/// to be passive.
fn fuzz_run_two_windows(
    seed: u64,
    steps: usize,
    tree: &Path,
    options: &FuzzOptions,
    cx: &mut TestAppContext,
) -> Result<(), Box<crate::fuzz::Violation>> {
    use crate::fuzz::{Step, StepGen, state};
    let (first, mut first_cx) = fuzz_setup(tree, seed, options, cx);
    apply_and_check(&first, &Step::Keys("cmd-n".into()), tree, None, &mut first_cx).map_err(Box::new)?;
    settle(&first, &mut first_cx);
    let mut generator = StepGen::new(seed);
    for index in 0..steps {
        let windows: Vec<WindowHandle<CrowWindow>> =
            cx.read(|cx| cx.windows().into_iter().filter_map(|window| window.downcast::<CrowWindow>()).collect());
        assert!(!windows.is_empty(), "seed {seed} step {index}: every browser window closed");
        let chosen = windows[(seed as usize).wrapping_add(index * 7) % windows.len()];
        let mut window_cx = VisualTestContext::from_window(chosen.into(), cx);
        let view = chosen.root(&mut window_cx).expect("root view");
        let current = state(&view, &mut window_cx);
        let step = generator.next(&current);
        println!("seed {seed} step {index} ({} windows): {step:?}", windows.len());
        apply_and_check(&view, &step, tree, None, &mut window_cx).map_err(Box::new)?;
    }
    Ok(())
}

#[gpui::test]
fn fuzz_two_windows_smoke(cx: &mut TestAppContext) {
    let tree = fuzz_tree("fuzz-two-windows", 40);
    let options = FuzzOptions::new(40, EdgeTree::default(), false);
    for seed in [1, 2] {
        if let Err(violation) = fuzz_run_two_windows(seed, 30, &tree, &options, cx) {
            panic!("two windows, seed {seed}: {} — {}", violation.check, violation.detail);
        }
    }
}

/// The second-window shakeout: `CROW_FUZZ_MINUTES=2 CROW_FUZZ_SHRINK_SECS=0 cargo test -p crow-app
/// fuzz_two_windows_long -- --ignored --nocapture`. Seeds count up from `CROW_FUZZ_SEED` (default 1).
#[gpui::test]
#[ignore]
fn fuzz_two_windows_long(cx: &mut TestAppContext) {
    let tree = fuzz_tree("fuzz-two-windows-long", 200);
    let options = FuzzOptions::new(200, EdgeTree::small(), false);
    let minutes = std::env::var("CROW_FUZZ_MINUTES").ok().and_then(|value| value.parse::<f64>().ok()).unwrap_or(2.0);
    let first = std::env::var("CROW_FUZZ_SEED").ok().and_then(|value| value.parse::<u64>().ok()).unwrap_or(1);
    let deadline = Instant::now() + Duration::from_secs_f64(minutes * 60.);
    let mut seed = first;
    while Instant::now() < deadline {
        println!("two windows, seed {seed}");
        if let Err(violation) = fuzz_run_two_windows(seed, 300, &tree, &options, cx) {
            panic!("two windows, seed {seed}: {} — {}", violation.check, violation.detail);
        }
        seed += 1;
    }
    println!("two windows: seeds {first}..{seed} clean in {minutes} minutes");
}

#[gpui::test]
fn fuzz_smoke(cx: &mut TestAppContext) {
    let tree = fuzz_tree("fuzz-smoke", 40);
    let options = FuzzOptions::new(40, EdgeTree::default(), false);
    // 30 steps per seed on a 40-file tree keeps the normal suite near the 10 s
    // budget; the long run uses 200 files and 3000 steps.
    for seed in [1, 2, 3] {
        if let Err(failure) = fuzz_run(seed, 30, &tree, &options, cx) {
            panic!("{}\n{}", failure.print(), failure.finding_row());
        }
    }
}

/// I2b: the Settings window as a second surface, driven by its own keymap and
/// control selectors. Two seeds keep the normal suite's time budget.
#[gpui::test]
fn fuzz_settings_smoke(cx: &mut TestAppContext) {
    for seed in [1, 2] {
        if let Err(failure) = settings_run(seed, 30, cx) {
            panic!("{}\n{}", failure.print(), failure.finding_row());
        }
    }
}

/// Q1: every small edge kind, including unreadable children and symlink loops;
/// `Wide` and `HugeFile` stay in `fuzz_long`.
#[gpui::test]
fn fuzz_smoke_edge_trees(cx: &mut TestAppContext) {
    let edge_tree = fuzz_tree("fuzz-smoke-edge", 40);
    let options = FuzzOptions::new(40, EdgeTree::small(), false);
    if let Err(failure) = fuzz_run(4, 30, &edge_tree, &options, cx) {
        panic!("{}\n{}", failure.print(), failure.finding_row());
    }
    let _ = crow_fs::testing::remove_tree(&edge_tree);
}

/// B7 #33: every M9 surface exposes selectors that are laid out, and a sheet's
/// fields count as text fields so `Step::Type` reaches them.
#[gpui::test]
fn fuzz_selectors_reach_the_m9_surfaces(cx: &mut TestAppContext) {
    let tree = fuzz_tree("fuzz-m9-selectors", 10);
    let (view, mut cx) = open(cx, &tree);
    fuzz_seed_m9(&view, &tree, &mut cx);
    let reached = |view: &Entity<CrowWindow>, cx: &mut VisualTestContext, wanted: &[&str]| {
        let listed = view.read_with(cx, |w, cx| w.debug_selectors(cx));
        for name in wanted {
            assert!(listed.iter().any(|id| id == name), "{name} is listed: {listed:?}");
            assert!(selector_bounds(view, name, cx).is_some(), "{name} is laid out");
        }
    };
    // Activity.
    cx.simulate_keystrokes("alt-cmd-l");
    settle(&view, &mut cx);
    reached(&view, &mut cx, &["activity"]);
    cx.simulate_keystrokes("escape");
    // Batch Rename: the Find field has focus, so the fuzzer types.
    cx.simulate_keystrokes("cmd-a f2");
    settle(&view, &mut cx);
    reached(&view, &mut cx, &["batch-rule-add", "batch-cancel", "batch-rename-submit"]);
    assert!(cx.update(|window, cx| view.read(cx).text_focused(window, cx)), "the sheet field is a text field");
    cx.simulate_keystrokes("escape");
    // Saved Search form.
    let id = crow_core::SavedQueryId::new("fuzz-notes").unwrap();
    view.update_in(&mut cx, |w, window, cx| w.edit_saved_search_by_id(id, window, cx));
    settle(&view, &mut cx);
    reached(&view, &mut cx, &["saved-query-form", "saved-match-all", "saved-save"]);
    assert!(cx.update(|window, cx| view.read(cx).text_focused(window, cx)), "the form's name field is focused");
    cx.simulate_keystrokes("escape");
    // Tag picker, with a pinned tag to list.
    cx.update(|_, cx| cx.global_mut::<Ui>().tags.set_pinned(vec!["Red".into()]));
    view.update_in(&mut cx, |w, window, cx| w.open_tag_picker(window, cx));
    settle(&view, &mut cx);
    reached(&view, &mut cx, &["tag-toggle-0", "tags-done"]);
    cx.simulate_keystrokes("escape");
    // Column picker, from the List header's context menu.
    let at = cx.debug_bounds("table-header").expect("List header").center();
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
    cx.simulate_mouse_up(at, gpui::MouseButton::Right, gpui::Modifiers::default());
    reached(&view, &mut cx, &["column-toggle-0", "columns-done"]);
    cx.simulate_keystrokes("escape");
    // The local icon pack and the Explorer path field are in force.
    let (pack, path_bar) =
        cx.read(|cx| (cx.global::<Ui>().settings.icon_pack.clone(), cx.global::<Ui>().settings.path_bar));
    assert_eq!(pack, "fuzz");
    assert_eq!(path_bar, crow_core::PathBarMode::Explorer);
}

/// Replay options for a headless seed. The seed and tree build the same disk,
/// and the step cap is the one the reported seed ran with.
fn fuzz_replay(seed: u64, edge: &EdgeTree, churn: bool, steps: usize) -> crate::fuzz_events::Replay {
    let mut env = BTreeMap::new();
    env.insert("CROW_FUZZ_SEED".to_owned(), seed.to_string());
    env.insert("CROW_FUZZ_TREE".to_owned(), edge.spec());
    env.insert("CROW_FUZZ_CHURN".to_owned(), if churn { "1" } else { "0" }.to_owned());
    env.insert("CROW_FUZZ_STEPS".to_owned(), steps.to_string());
    crate::fuzz_events::Replay {
        command: ["cargo", "test", "-p", "crow-app", "fuzz_long", "--", "--ignored", "--nocapture"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        env,
        script: None,
        script_format: crate::fuzz_events::HEADLESS_FORMAT,
    }
}

#[gpui::test]
#[ignore]
fn fuzz_long(cx: &mut TestAppContext) {
    let tree = fuzz_tree("fuzz-long", 200);
    let minutes = std::env::var("CROW_FUZZ_MINUTES").ok().and_then(|value| value.parse::<u64>().ok()).unwrap_or(1);
    let steps = std::env::var("CROW_FUZZ_STEPS").ok().and_then(|value| value.parse::<usize>().ok()).unwrap_or(3000);
    let edge = std::env::var("CROW_FUZZ_TREE")
        .ok()
        .map(|spec| EdgeTree::parse(&spec).unwrap_or_else(|error| panic!("CROW_FUZZ_TREE: {error}")))
        .unwrap_or_default();
    let churn_env = std::env::var("CROW_FUZZ_CHURN").ok().map(|value| value != "0");
    let explicit = std::env::var("CROW_FUZZ_SEED").ok().and_then(|value| value.parse::<u64>().ok());
    let run = |seed: u64, churn: bool, cx: &mut TestAppContext| {
        println!("CROW_FUZZ_SEED={seed} CROW_FUZZ_TREE={} CROW_FUZZ_CHURN={}", edge.spec(), if churn { 1 } else { 0 });
        crate::fuzz_events::seed_start("fuzz", seed, &edge.spec(), churn, Some(steps));
        let started = Instant::now();
        let options = FuzzOptions::new(200, edge.clone(), churn);
        let mut replay = fuzz_replay(seed, &edge, churn, steps);
        match fuzz_run(seed, steps, &tree, &options, cx) {
            Ok(_) => crate::fuzz_events::seed_end("fuzz", seed, steps, started.elapsed(), "passed"),
            Err(failure) => {
                replay.script = Some(failure.script.print());
                crate::fuzz_events::seed_failure(
                    "fuzz",
                    seed,
                    failure.step,
                    failure.step,
                    failure.violation.check,
                    &failure.violation.detail,
                    started.elapsed(),
                    &replay,
                );
                println!("{}", failure.print());
                println!("{}", failure.finding_row());
                panic!("fuzz seed {seed} failed: {}", failure.violation.check);
            }
        }
    };
    if let Some(seed) = explicit {
        run(seed, churn_env.unwrap_or(false), cx);
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(minutes * 60);
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |elapsed| elapsed.as_nanos() as u64);
    let mut index = 0;
    while Instant::now() < deadline {
        let churn = churn_env.unwrap_or(index % 2 == 1);
        run(seed, churn, cx);
        index += 1;
        seed = seed.wrapping_add(1);
    }
}

#[gpui::test]
fn filter_enter_acts_on_the_highlighted_row(cx: &mut TestAppContext) {
    let root = fixture("filter-enter-cursor");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("/");
    cx.simulate_input("a");
    settle(&view, &mut cx);

    // Down in the field enters the matches on the current row, so Return has a target.
    cx.simulate_keystrokes("down");
    settle(&view, &mut cx);
    let list_focus = pane(&view, &cx).read_with(&cx, |p, _| p.focus_handle().clone());
    assert!(cx.update(|window, _| list_focus.is_focused(window)), "↓ moves focus into the matches");
    let cursor = pane(&view, &cx).read_with(&cx, |p, cx| p.cursor_entry(cx).map(|entry| entry.name.clone()));
    assert_eq!(cursor.as_deref(), Some("alpha"), "the cursor follows the highlight");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"));

    cx.simulate_keystrokes("down");
    let cursor = pane(&view, &cx).read_with(&cx, |p, cx| p.cursor_entry(cx).map(|entry| entry.name.clone()));
    assert_eq!(cursor.as_deref(), Some("beta"), "the cursor follows the highlight");
    assert_eq!(selected(&view, &cx).as_deref(), Some("beta"));

    // Return in the list renames the cursor row (the default; cmd-down opens, and `enter` can switch it).
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    let renaming = pane(&view, &cx).read_with(&cx, |p, _| p.renaming_path());
    assert_eq!(renaming, Some(root.join("beta")), "Return acts on the cursor row");
}

/// H4 #12: a watcher batch used to prune the selection by hashing every row
/// (100k on the 100k fixture), so each batch took ~180 ms on the main thread.
/// Only the paths the batch removed can leave the selection now.
#[gpui::test]
fn a_watcher_batch_prunes_only_the_paths_it_removed(cx: &mut TestAppContext) {
    let root = fixture("fuzz-apply-batch");
    let folder = cx.update(|cx| {
        cx.new(|cx| crate::folder::Folder::new(root.to_path_buf(), false, crow_fs::Sort::default(), false, cx))
    });
    let entries = |skip: Option<usize>| -> Vec<crow_fs::Entry> {
        (0..100_000)
            .filter(|i| Some(*i) != skip)
            .map(|i| crow_fs::Entry {
                name: format!("file-{i:06}.txt"),
                path: root.join(format!("file-{i:06}.txt")),
                is_dir: false,
                is_symlink: false,
                icon_kind: crow_fs::IconKind::default(),
                hidden: false,
                dataless: false,
                size: 0,
                modified: None,
                created: None,
                added: None,
            })
            .collect()
    };
    let removed = root.join("file-000000.txt");
    let stats = vec![(removed.clone(), None)];
    // Apply the listing without row 0 to a fully selected 100k listing, as a
    // watcher batch or as a full reload, and time only the apply: building the
    // entries and dropping the old listing stay outside the stopwatch. CI runs a
    // debug build on a shared runner, so the batch is compared with the full
    // prune on the same machine rather than with a fixed budget (the bench owns that).
    let apply = |stats: Option<&[(std::path::PathBuf, Option<crow_fs::Entry>)]>| {
        cx.update(|cx| folder.update(cx, |folder, cx| folder.replace_entries_for_test(entries(None), Some(&[]), cx)));
        cx.update(|cx| folder.update(cx, |folder, cx| folder.select_all(cx)));
        let old = cx.update(|cx| folder.read(cx).entries().clone());
        let next = entries(Some(0));
        let started = std::time::Instant::now();
        cx.update(|cx| folder.update(cx, |folder, cx| folder.replace_entries_for_test(next, stats, cx)));
        let elapsed = started.elapsed();
        drop(old);
        elapsed
    };
    let full = (0..3).map(|_| apply(None)).min().unwrap();
    let batch = (0..3).map(|_| apply(Some(&stats))).min().unwrap();
    let selection = cx.update(|cx| folder.read(cx).selection_paths());
    assert_eq!(selection.len(), 99_999, "only the removed path left the selection");
    assert!(!selection.contains(&removed));
    assert!(batch * 10 < full, "the batch apply took {batch:?}, a full prune {full:?}");
}

/// H4 batch 6: the bottom bar asks for the selection's bytes every frame, so the
/// totals are kept current by each selection change instead of rescanning a 100k
/// listing whenever the selection generation bumps.
#[gpui::test]
fn selection_totals_follow_every_selection_change(cx: &mut TestAppContext) {
    let root = fixture("selection-totals");
    cx.update(crate::ui::init_for_tests);
    let folder = cx.update(|cx| {
        cx.new(|cx| crate::folder::Folder::new(root.to_path_buf(), false, crow_fs::Sort::default(), false, cx))
    });
    let entry = |name: &str, size: u64, is_dir: bool| crow_fs::Entry {
        name: name.to_owned(),
        path: root.join(name),
        is_dir,
        is_symlink: false,
        icon_kind: crow_fs::IconKind::default(),
        hidden: false,
        dataless: false,
        size,
        modified: None,
        created: None,
        added: None,
    };
    let entries =
        vec![entry("a.txt", 10, false), entry("b.txt", 20, false), entry("dir", 0, true), entry("c.txt", 30, false)];
    let totals = |cx: &mut TestAppContext| cx.update(|cx| folder.read(cx).selected_bytes());
    let apply = |cx: &mut TestAppContext,
                 entries: Vec<crow_fs::Entry>,
                 stats: Option<&[(std::path::PathBuf, Option<crow_fs::Entry>)]>| {
        cx.update(|cx| folder.update(cx, |folder, cx| folder.replace_entries_for_test(entries, stats, cx)));
    };
    apply(cx, entries.clone(), None);

    cx.update(|cx| folder.update(cx, |folder, cx| folder.select_only(0, cx)));
    assert_eq!(totals(cx), (10, 0), "a plain click selects one file");
    cx.update(|cx| folder.update(cx, |folder, cx| folder.toggle(1, cx)));
    assert_eq!(totals(cx), (30, 0), "cmd-click adds a file");
    cx.update(|cx| folder.update(cx, |folder, cx| folder.toggle(2, cx)));
    assert_eq!(totals(cx), (30, 1), "cmd-click adds a folder, which adds no bytes");
    cx.update(|cx| folder.update(cx, |folder, cx| folder.toggle(1, cx)));
    assert_eq!(totals(cx), (10, 1), "cmd-click removes a file");
    cx.update(|cx| folder.update(cx, |folder, cx| folder.clear_selection(cx)));
    cx.update(|cx| folder.update(cx, |folder, cx| folder.select_only(0, cx)));
    cx.update(|cx| folder.update(cx, |folder, cx| folder.extend_to(3, cx)));
    assert_eq!(totals(cx), (60, 1), "shift-click sums the range it selects");
    cx.update(|cx| folder.update(cx, |folder, cx| folder.select_all(cx)));
    assert_eq!(totals(cx), (60, 1), "select-all sums every row once");
    cx.update(|cx| folder.update(cx, |folder, cx| folder.clear_selection(cx)));
    assert_eq!(totals(cx), (0, 0), "clearing drops the totals");

    // A watcher batch that removes a selected file subtracts it.
    cx.update(|cx| folder.update(cx, |folder, cx| folder.select_all(cx)));
    let removed = vec![(root.join("a.txt"), None)];
    apply(cx, entries[1..].to_vec(), Some(&removed));
    assert_eq!(totals(cx), (50, 1), "a removed file leaves the totals");

    // A full apply that drops a selected row prunes and sums in one pass.
    cx.update(|cx| folder.update(cx, |folder, cx| folder.select_all(cx)));
    apply(cx, entries[1..3].to_vec(), None);
    assert_eq!(totals(cx), (20, 1), "a full apply sums what the selection kept");

    // A watcher batch that changes a selected file's size updates the totals.
    apply(cx, entries.clone(), None);
    cx.update(|cx| folder.update(cx, |folder, cx| folder.select_only(0, cx)));
    let mut bigger = entries.clone();
    bigger[0].size = 99;
    let changed = vec![(root.join("a.txt"), Some(bigger[0].clone()))];
    apply(cx, bigger, Some(&changed));
    assert_eq!(totals(cx), (99, 0), "a changed file size updates the totals");
    // Deselecting the changed file must subtract its new size once, not the old one.
    cx.update(|cx| folder.update(cx, |folder, cx| folder.toggle(1, cx)));
    assert_eq!(totals(cx), (119, 0), "cmd-click adds a file after the change");
    cx.update(|cx| folder.update(cx, |folder, cx| folder.toggle(0, cx)));
    assert_eq!(totals(cx), (20, 0), "deselecting the changed file leaves the rest");
}

/// H4 batch 6: a watcher batch that removes the selected row drops it from the
/// selection before the new rows are built; the cursor must not keep naming it
/// (the fuzzer's cursor check: the cursor row must be selected).
#[gpui::test]
fn a_removed_selected_row_does_not_keep_the_cursor(cx: &mut TestAppContext) {
    let root = fixture("removed-cursor");
    cx.update(crate::ui::init_for_tests);
    let folder = cx.update(|cx| {
        cx.new(|cx| crate::folder::Folder::new(root.to_path_buf(), false, crow_fs::Sort::default(), false, cx))
    });
    let entry = |name: &str| crow_fs::Entry {
        name: name.to_owned(),
        path: root.join(name),
        is_dir: false,
        is_symlink: false,
        icon_kind: crow_fs::IconKind::default(),
        hidden: false,
        dataless: false,
        size: 1,
        modified: None,
        created: None,
        added: None,
    };
    let entries = vec![entry("a.txt"), entry("b.txt")];
    cx.update(|cx| folder.update(cx, |folder, cx| folder.replace_entries_for_test(entries.clone(), None, cx)));
    cx.update(|cx| folder.update(cx, |folder, cx| folder.select_only(0, cx)));
    // a.txt leaves, as a rename's watcher batch reports it.
    let removed = vec![(root.join("a.txt"), None)];
    cx.update(|cx| {
        folder.update(cx, |folder, cx| folder.replace_entries_for_test(entries[1..].to_vec(), Some(&removed), cx))
    });
    let (cursor, selected) = cx.update(|cx| {
        let folder = folder.read(cx);
        (folder.cursor_entry().map(|entry| entry.path.clone()), folder.selection_paths())
    });
    assert_ne!(cursor, Some(root.join("a.txt")), "the cursor left the removed row");
    assert!(cursor.as_ref().is_none_or(|path| selected.contains(path)), "the cursor row is selected");
    assert_eq!(cursor, Some(root.join("b.txt")), "the row now at the removed row's index is selected");
    assert_eq!(selected, vec![root.join("b.txt")], "the next row is the whole selection");
}

/// Build a folder over synthetic entries, without touching the disk (the watcher
/// still watches `root`; the tests apply their own listings).
fn synthetic_folder(
    cx: &mut TestAppContext,
    root: &std::path::Path,
    names: &[&str],
) -> (Entity<crate::folder::Folder>, Vec<crow_fs::Entry>) {
    cx.update(crate::ui::init_for_tests);
    let folder = cx.update(|cx| {
        cx.new(|cx| crate::folder::Folder::new(root.to_path_buf(), false, crow_fs::Sort::default(), false, cx))
    });
    let entries: Vec<crow_fs::Entry> = names
        .iter()
        .map(|name| crow_fs::Entry {
            name: (*name).to_owned(),
            path: root.join(name),
            is_dir: false,
            is_symlink: false,
            icon_kind: crow_fs::IconKind::default(),
            hidden: false,
            dataless: false,
            size: 1,
            modified: None,
            created: None,
            added: None,
        })
        .collect();
    cx.update(|cx| folder.update(cx, |folder, cx| folder.replace_entries_for_test(entries.clone(), None, cx)));
    (folder, entries)
}

fn cursor_and_selection(
    cx: &mut TestAppContext,
    folder: &Entity<crate::folder::Folder>,
) -> (Option<PathBuf>, Vec<PathBuf>) {
    cx.update(|cx| {
        let folder = folder.read(cx);
        (folder.cursor_entry().map(|entry| entry.path.clone()), folder.selection_paths())
    })
}

#[gpui::test]
fn a_watcher_removal_of_the_last_row_selects_the_previous_row(cx: &mut TestAppContext) {
    let root = fixture("removed-last-cursor");
    let (folder, entries) = synthetic_folder(cx, &root, &["a.txt", "b.txt", "c.txt"]);
    cx.update(|cx| folder.update(cx, |folder, cx| folder.select_only(2, cx)));
    let removed = vec![(root.join("c.txt"), None)];
    cx.update(|cx| {
        folder.update(cx, |folder, cx| folder.replace_entries_for_test(entries[..2].to_vec(), Some(&removed), cx))
    });
    let (cursor, selected) = cursor_and_selection(cx, &folder);
    assert_eq!(cursor, Some(root.join("b.txt")), "the new last row is selected");
    assert_eq!(selected, vec![root.join("b.txt")]);
}

#[gpui::test]
fn a_watcher_removal_of_another_row_does_not_move_the_cursor(cx: &mut TestAppContext) {
    let root = fixture("removed-other-cursor");
    let (folder, entries) = synthetic_folder(cx, &root, &["a.txt", "b.txt", "c.txt"]);
    cx.update(|cx| folder.update(cx, |folder, cx| folder.select_only(0, cx)));
    let removed = vec![(root.join("b.txt"), None)];
    cx.update(|cx| {
        folder.update(cx, |folder, cx| {
            folder.replace_entries_for_test(vec![entries[0].clone(), entries[2].clone()], Some(&removed), cx)
        })
    });
    let (cursor, selected) = cursor_and_selection(cx, &folder);
    assert_eq!(cursor, Some(root.join("a.txt")), "a file vanishing elsewhere leaves the cursor");
    assert_eq!(selected, vec![root.join("a.txt")]);
}

#[gpui::test]
fn an_empty_folder_after_a_removal_has_no_selection(cx: &mut TestAppContext) {
    let root = fixture("removed-empty-cursor");
    let (folder, _entries) = synthetic_folder(cx, &root, &["a.txt"]);
    cx.update(|cx| folder.update(cx, |folder, cx| folder.select_only(0, cx)));
    let removed = vec![(root.join("a.txt"), None)];
    cx.update(|cx| folder.update(cx, |folder, cx| folder.replace_entries_for_test(Vec::new(), Some(&removed), cx)));
    let (cursor, selected) = cursor_and_selection(cx, &folder);
    assert_eq!(cursor, None, "nothing is left to select");
    assert!(selected.is_empty());
}

#[gpui::test]
fn a_watcher_removal_in_a_filtered_listing_selects_the_next_visible_row(cx: &mut TestAppContext) {
    let root = fixture("removed-filtered-cursor");
    let (folder, entries) = synthetic_folder(cx, &root, &["apple.txt", "banana.txt", "cherry.txt", "date.txt"]);
    cx.update(|cx| folder.update(cx, |folder, cx| folder.set_filter(Some("e".into()), cx)));
    // Filtered rows: apple.txt, cherry.txt, date.txt (banana.txt has no e). Select cherry.txt.
    let shown: Vec<String> = cx.update(|cx| {
        let folder = folder.read(cx);
        (0..folder.row_count()).map(|ix| folder.row(ix).expect("row").0.name.clone()).collect()
    });
    assert_eq!(shown, ["apple.txt", "cherry.txt", "date.txt"], "the filter shows three rows");
    cx.update(|cx| folder.update(cx, |folder, cx| folder.select_only(1, cx)));
    let removed = vec![(root.join("cherry.txt"), None)];
    cx.update(|cx| {
        folder.update(cx, |folder, cx| {
            folder.replace_entries_for_test(
                vec![entries[0].clone(), entries[1].clone(), entries[3].clone()],
                Some(&removed),
                cx,
            )
        })
    });
    let (cursor, selected) = cursor_and_selection(cx, &folder);
    assert_eq!(cursor, Some(root.join("date.txt")), "the next row the filter shows");
    assert_eq!(selected, vec![root.join("date.txt")]);
}

/// A watcher removal with no operation effect starts a leaving effect, and the
/// rows below close the gap in Full motion.
#[gpui::test]
fn a_watcher_removal_starts_a_leaving_effect_that_closes_the_gap(cx: &mut TestAppContext) {
    use crow_core::motion::{Effective, Fx};
    let root = fixture("watcher-removal-effect");
    let (folder, entries) = synthetic_folder(cx, &root, &["a.txt", "b.txt", "c.txt"]);
    cx.update(|cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = Effective::Full);
    let removed = vec![(root.join("b.txt"), None)];
    cx.update(|cx| {
        folder.update(cx, |folder, cx| {
            folder.replace_entries_for_test(vec![entries[0].clone(), entries[2].clone()], Some(&removed), cx)
        })
    });
    let (fx, removed_flag, started, row_index) = cx.update(|cx| {
        let effects = folder.read(cx).effects();
        assert_eq!(effects.len(), 1, "one effect for the removed row");
        let effect = &effects[0];
        (effect.fx, effect.removed, effect.started, effect.row_index)
    });
    assert_eq!(fx, Fx::Trash, "the removal uses the trash look");
    assert!(removed_flag, "the effect knows the listing dropped the row");
    assert_eq!(row_index, 1, "the effect keeps the row's old index");
    let phases = crow_core::motion::phases(Effective::Full, Fx::Trash);
    let mid = started + phases[0] + Duration::from_millis(1);
    let shift = cx.update(|cx| folder.read(cx).row_shift(1, Effective::Full, mid, crate::pane::ROW_HEIGHT));
    assert!(shift > 0.0, "the row below closes the gap");
    let end = started + phases[0] + phases[1] + Duration::from_millis(1);
    let shift = cx.update(|cx| folder.read(cx).row_shift(1, Effective::Full, end, crate::pane::ROW_HEIGHT));
    assert_eq!(shift, 0.0, "the shift reaches zero");
}

/// A sort or a reload with the same entries is a reorder, not a removal.
#[gpui::test]
fn a_reorder_starts_no_leaving_effect(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    let root = fixture("watcher-reorder-effect");
    let (folder, entries) = synthetic_folder(cx, &root, &["a.txt", "b.txt", "c.txt"]);
    cx.update(|cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = Effective::Full);
    // A watcher batch with no removals (a sort's apply).
    cx.update(|cx| folder.update(cx, |folder, cx| folder.replace_entries_for_test(entries.clone(), Some(&[]), cx)));
    assert!(folder.read_with(cx, |folder, _| folder.effects().is_empty()), "no effect for a reorder");
    let shift = folder
        .read_with(cx, |folder, _| folder.row_shift(1, Effective::Full, crate::clock::now(), crate::pane::ROW_HEIGHT));
    assert_eq!(shift, 0.0, "no gap to close");
    // A full reload with the same entries.
    cx.update(|cx| folder.update(cx, |folder, cx| folder.replace_entries_for_test(entries.clone(), None, cx)));
    assert!(folder.read_with(cx, |folder, _| folder.effects().is_empty()), "no effect for a reload");
}

/// A rename is a removal plus an addition in one batch, not a removal to animate.
#[gpui::test]
fn a_rename_batch_starts_no_leaving_effect(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    let root = fixture("watcher-rename-effect");
    let (folder, entries) = synthetic_folder(cx, &root, &["a.txt", "b.txt"]);
    cx.update(|cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = Effective::Full);
    let mut renamed = entries[1].clone();
    renamed.name = "c.txt".into();
    renamed.path = root.join("c.txt");
    let stats = vec![(root.join("b.txt"), None), (root.join("c.txt"), Some(renamed.clone()))];
    cx.update(|cx| {
        folder.update(cx, |folder, cx| {
            folder.replace_entries_for_test(vec![entries[0].clone(), renamed], Some(&stats), cx)
        })
    });
    assert!(folder.read_with(cx, |folder, _| folder.effects().is_empty()), "a rename is not a removal");
}

/// A trash operation already started the effect; the watcher batch must not add
/// a second one, and the existing effect must close the gap.
#[gpui::test]
fn a_watcher_removal_keeps_the_operation_effect(cx: &mut TestAppContext) {
    use crow_core::motion::{Effective, Fx};
    let root = fixture("watcher-existing-effect");
    let (folder, entries) = synthetic_folder(cx, &root, &["a.txt", "b.txt", "c.txt"]);
    cx.update(|cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = Effective::Full);
    cx.update(|cx| {
        folder.update(cx, |folder, cx| folder.start_effect(&[root.join("b.txt")], Fx::Trash, Effective::Full, cx))
    });
    let removed = vec![(root.join("b.txt"), None)];
    cx.update(|cx| {
        folder.update(cx, |folder, cx| {
            folder.replace_entries_for_test(vec![entries[0].clone(), entries[2].clone()], Some(&removed), cx)
        })
    });
    let (count, fx, removed_flag) = cx.update(|cx| {
        let effects = folder.read(cx).effects();
        (effects.len(), effects[0].fx, effects[0].removed)
    });
    assert_eq!(count, 1, "the watcher batch did not add a second effect");
    assert_eq!(fx, Fx::Trash, "the operation's effect is kept");
    assert!(removed_flag, "it now closes the gap");
}

/// Off changes state in one frame: no effect and no ghost.
#[gpui::test]
fn a_watcher_removal_in_off_motion_starts_no_effect(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    let root = fixture("watcher-removal-off");
    let (folder, entries) = synthetic_folder(cx, &root, &["a.txt", "b.txt", "c.txt"]);
    cx.update(|cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = Effective::Off);
    let removed = vec![(root.join("b.txt"), None)];
    cx.update(|cx| {
        folder.update(cx, |folder, cx| {
            folder.replace_entries_for_test(vec![entries[0].clone(), entries[2].clone()], Some(&removed), cx)
        })
    });
    assert!(folder.read_with(cx, |folder, _| folder.effects().is_empty()), "Off starts no effect");
}

/// Low fades the removed row without moving the rows below.
#[gpui::test]
fn a_watcher_removal_in_low_motion_fades_without_moving(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    let root = fixture("watcher-removal-low");
    let (folder, entries) = synthetic_folder(cx, &root, &["a.txt", "b.txt", "c.txt"]);
    cx.update(|cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = Effective::Low);
    let removed = vec![(root.join("b.txt"), None)];
    cx.update(|cx| {
        folder.update(cx, |folder, cx| {
            folder.replace_entries_for_test(vec![entries[0].clone(), entries[2].clone()], Some(&removed), cx)
        })
    });
    let (started, opacity) = cx.update(|cx| {
        let folder = folder.read(cx);
        let effect = &folder.effects()[0];
        let look = effect.look(Effective::Low, effect.started + Duration::from_millis(70));
        (effect.started, look.opacity)
    });
    assert!(opacity < 1.0 && opacity > 0.0, "the row fades, got {opacity}");
    let shift = cx.update(|cx| {
        folder.read(cx).row_shift(1, Effective::Low, started + Duration::from_millis(70), crate::pane::ROW_HEIGHT)
    });
    assert_eq!(shift, 0.0, "Low never moves the rows");
}

/// A child row vanishing from an inline folder leaves the parent row's cursor alone.
#[gpui::test]
fn a_child_removal_keeps_the_parent_cursor(cx: &mut TestAppContext) {
    let root = fixture("child-removal-parent");
    let (view, mut cx) = open(cx, &root);
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "alpha is the cursor");
    cx.simulate_keystrokes("right");
    settle(&view, &mut cx);
    assert!(names(&view, &cx).contains(&"inner".to_owned()), "alpha is open");
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.test_folder());
    let alpha = root.join("alpha");
    let child = folder.read_with(&cx, |folder, _| folder.child_for_test(&alpha)).expect("alpha is open");
    let child_entries = child.read_with(&cx, |folder, _| folder.entries().as_ref().clone());
    let removed = vec![(alpha.join("inner"), None)];
    let kept: Vec<Entry> = child_entries.iter().filter(|entry| entry.name != "inner").cloned().collect();
    child.update(&mut cx, |folder, cx| folder.replace_entries_for_test(kept, Some(&removed), cx));
    settle(&view, &mut cx);
    assert!(!names(&view, &cx).contains(&"inner".to_owned()), "the child row left");
    assert_eq!(selected(&view, &cx).as_deref(), Some("alpha"), "the parent row stays the cursor");
}

/// H4 #22: a staged load shows the rows it has read so far. A partial must not
/// prune the selection or close an inline folder for a row it has not reached;
/// the full listing settles both when it lands.
#[gpui::test]
fn a_partial_listing_keeps_the_selection_and_open_folders(cx: &mut TestAppContext) {
    let root = fixture("partial-apply");
    let (view, mut cx) = open(cx, &root);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.test_folder());
    let alpha = root.join("alpha");
    let notes = root.join("notes.txt");

    folder.update(&mut cx, |folder, cx| {
        let ix = folder.entries().iter().position(|entry| entry.path == notes).expect("notes.txt");
        folder.select_only(ix, cx);
    });
    folder.update(&mut cx, |folder, cx| folder.expand(alpha.clone(), cx));
    settle(&view, &mut cx);
    let all = folder.read_with(&cx, |folder, _| folder.entries().as_ref().clone());
    let partial: Vec<Entry> =
        all.iter().filter(|entry| entry.name != "alpha" && entry.name != "notes.txt").cloned().collect();
    folder.update(&mut cx, |folder, cx| folder.apply_partial_for_test(partial, cx));

    let (selection, expanded) =
        folder.read_with(&cx, |folder, cx| (folder.selection_paths(), folder.is_expanded(&alpha, cx)));
    assert!(selection.contains(&notes), "a partial keeps the selection: {selection:?}");
    assert!(expanded, "a partial keeps an inline folder open");

    // The full listing restores the rows, the cursor and alpha's child rows.
    folder.update(&mut cx, |folder, cx| folder.replace_entries_for_test(all, None, cx));
    let rows = rows(&view, &cx);
    assert!(rows.iter().any(|(name, _)| name == "notes.txt"), "{rows:?}");
    assert!(rows.iter().any(|(name, _)| name == "inner"), "alpha's child rows return: {rows:?}");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"), "the cursor follows the selection");
}

/// H4 #22: collapsing an inline folder frees its listing before the child
/// entity drops. A 100k listing dropped on the main thread is a visible hitch.
#[gpui::test]
fn collapsing_an_inline_folder_releases_its_listing(cx: &mut TestAppContext) {
    let root = fixture("collapse-release");
    let (view, mut cx) = open(cx, &root);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.test_folder());
    let alpha = root.join("alpha");
    folder.update(&mut cx, |folder, cx| folder.expand(alpha.clone(), cx));
    settle(&view, &mut cx);
    let child = folder.read_with(&cx, |folder, _| folder.child_for_test(&alpha)).expect("alpha is open");
    assert!(!child.read_with(&cx, |folder, _| folder.entries().is_empty()), "the child listed its folder");

    folder.update(&mut cx, |folder, cx| folder.collapse(&alpha, cx));
    assert!(
        child.read_with(&cx, |folder, _| folder.entries().is_empty()),
        "collapse releases the child's listing before the entity drops"
    );
}

/// H4 #22/#26: a 100k duplicate or paste sets `select_when_present` to 100k
/// paths. The per-path scan of the listing was O(n²) and held the main thread
/// for 30 s on one apply (the seed-505 live run's HANG at step 9112).
#[gpui::test]
fn a_large_select_when_present_avoids_quadratic_apply(cx: &mut TestAppContext) {
    let root = fixture("select-when-present");
    let apply = |count| {
        let folder = cx.update(|cx| {
            cx.new(|cx| crate::folder::Folder::new(root.to_path_buf(), false, crow_fs::Sort::default(), false, cx))
        });
        let entries: Vec<Entry> = (0..count)
            .map(|i| {
                let name = format!("file-{i:06}.txt");
                Entry {
                    path: root.join(&name),
                    name,
                    is_dir: false,
                    is_symlink: false,
                    icon_kind: crow_fs::IconKind::default(),
                    hidden: false,
                    dataless: false,
                    size: 0,
                    modified: None,
                    created: None,
                    added: None,
                }
            })
            .collect();
        let paths = entries.iter().map(|entry| entry.path.clone()).collect();
        let previous = cx.update(|cx| {
            folder.update(cx, |folder, cx| {
                folder.replace_entries_for_test(entries.clone(), Some(&[]), cx);
                folder.select_when_present_for_test(paths, crow_core::motion::Effective::Off);
                folder.entries().clone()
            })
        });
        let started = Instant::now();
        cx.update(|cx| folder.update(cx, |folder, cx| folder.replace_entries_for_test(entries, Some(&[]), cx)));
        let elapsed = started.elapsed();
        drop(previous);
        assert_eq!(cx.update(|cx| folder.read(cx).selected_count()), count, "every result is selected");
        elapsed
    };

    // Use the fastest of three samples on the shared debug runner. An eightfold
    // increase in paths would take about 64 times as long with a quadratic scan.
    let small = (0..3).map(|_| apply(12_500)).min().unwrap();
    let large = (0..3).map(|_| apply(100_000)).min().unwrap();
    assert!(large < small * 32, "12,500 paths took {small:?}, 100,000 took {large:?}");
}

/// H4 #20: the 100 ms watcher poll used to spawn a second batch while the first
/// was still stat'ing, and both applies could land in one frame (a 152 ms step
/// on the 100k fixture). A batch now waits for the one in flight.
#[gpui::test]
fn watcher_batches_apply_one_at_a_time(cx: &mut TestAppContext) {
    let root = fixture("fuzz-apply-coalesce");
    std::fs::write(root.join("a.txt"), "a").expect("write a");
    std::fs::write(root.join("b.txt"), "b").expect("write b");
    let folder = cx.update(|cx| {
        cx.new(|cx| crate::folder::Folder::new(root.to_path_buf(), false, crow_fs::Sort::default(), false, cx))
    });
    cx.update(|cx| folder.update(cx, |folder, _| folder.set_apply_delay(Duration::from_millis(300))));
    cx.update(|cx| folder.update(cx, |folder, _| folder.queue_changes(vec![root.join("a.txt")])));
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();
    assert_eq!(cx.update(|cx| folder.read(cx).apply_batches()), 1, "the first batch is in flight");
    cx.update(|cx| folder.update(cx, |folder, _| folder.queue_changes(vec![root.join("b.txt")])));
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();
    assert_eq!(cx.update(|cx| folder.read(cx).apply_batches()), 1, "a second batch waits for the first");
    // The stat and merge run on the background executor; give them real time too.
    let mut batches = 0;
    for _ in 0..100 {
        cx.executor().advance_clock(Duration::from_millis(400));
        cx.run_until_parked();
        batches = cx.update(|cx| folder.read(cx).apply_batches());
        if batches == 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(batches, 2, "the queued paths run as the next batch");
    // The rows are flattened on the background executor; wait for them to land.
    let mut names = Vec::new();
    for _ in 0..100 {
        cx.run_until_parked();
        names = cx.update(|cx| folder.read(cx).names());
        if names.contains(&"a.txt".to_owned()) && names.contains(&"b.txt".to_owned()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(names.contains(&"a.txt".to_owned()) && names.contains(&"b.txt".to_owned()), "{names:?}");
}

/// H4 #15: FSEvents can coalesce away the delete that follows a rename, leaving
/// a row the disk no longer has. The quiet reconcile re-stats the paths the
/// batch added; a delete inside that window drops the phantom.
#[gpui::test]
fn a_delete_lost_after_a_rename_is_reconciled(cx: &mut TestAppContext) {
    let root = fixture("fuzz-reconcile");
    let (view, mut cx) = open(cx, &root);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.test_folder());
    let renamed = root.join("churn-renamed-000525");
    std::fs::write(&renamed, "x").expect("write the rename target");
    folder.update(&mut cx, |folder, _| folder.queue_changes(vec![renamed.clone()]));
    // Let the 100 ms poll apply the batch, but not the 300 ms reconcile.
    cx.executor().advance_clock(Duration::from_millis(150));
    cx.run_until_parked();
    assert!(rows(&view, &cx).iter().any(|(name, _)| name == "churn-renamed-000525"), "the rename row was added");
    // The delete's watcher event is lost; only the reconcile can see it.
    std::fs::remove_file(&renamed).expect("remove the rename target");
    cx.executor().advance_clock(Duration::from_millis(350));
    cx.run_until_parked();
    assert!(
        !rows(&view, &cx).iter().any(|(name, _)| name == "churn-renamed-000525"),
        "the quiet reconcile dropped the phantom row"
    );
}

#[gpui::test]
fn interactive_elements_have_roles_and_labels(cx: &mut TestAppContext) {
    let root = fixture("a11y-interactive");
    let (_view, mut cx) = open(cx, &root);
    let elements = cx.update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec());
    let missing: Vec<_> = elements
        .iter()
        .filter(|element| element.role.is_none() || element.label.as_ref().is_none_or(|label| label.trim().is_empty()))
        .map(|element| format!("{:?} role={:?} label={:?}", element.selector, element.role, element.label))
        .collect();
    assert!(missing.is_empty(), "{missing:#?}");
    let back = elements.iter().find(|element| element.selector.as_deref() == Some("back")).expect("back button");
    assert_eq!(back.role, Some(Role::Button));
    assert_eq!(back.label.as_deref(), Some("Back"));
    assert_eq!(back.disabled, Some(true), "a fresh window has nowhere to go back to");
}

#[gpui::test]
fn path_edit_keeps_the_focus_invariant(cx: &mut TestAppContext) {
    let root = fixture("path-edit-invariant");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-l");
    settle(&view, &mut cx);
    assert!(violations(&view, &mut cx).is_empty(), "the path field is a focus surface");
    assert!(crate::fuzz::state(&view, &mut cx).text_focused, "the fuzzer types into the path field");

    // Search can stay open behind the field; the bar's field still owns focus.
    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-l");
    settle(&view, &mut cx);
    assert!(violations(&view, &mut cx).is_empty(), "the path field is a focus surface over search");
    assert!(crate::fuzz::state(&view, &mut cx).text_focused, "…and the fuzzer still types into it");
}

#[gpui::test]
fn column_view_announces_columns_once(cx: &mut TestAppContext) {
    let root = fixture("a11y-columns");
    let (view, mut cx) = open(cx, &root);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Columns, cx));
    settle(&view, &mut cx);
    let elements = cx.update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec());
    let wrapper = elements.iter().find(|element| element.selector.as_deref() == Some("file-list")).expect("file list");
    assert_eq!(wrapper.role, Some(Role::Group), "the focusable wrapper is not a list");
    assert_eq!(wrapper.label.as_deref(), Some("Columns"), "it does not repeat the active column's label");
}

// ----- first launch -----

fn onboarding_path(cx: &VisualTestContext) -> PathBuf {
    cx.read(|cx| cx.global::<Ui>().state_dir.join(crow_core::ONBOARDING_FILE))
}

/// A window whose state dir has no answer yet, as on a real first launch.
fn open_first_launch(cx: &mut TestAppContext, dir: &Path) -> (Entity<CrowWindow>, VisualTestContext) {
    open_with_before(cx, dir, Default::default(), |cx| {
        let state = cx.global::<Ui>().state_dir.clone();
        std::fs::remove_file(state.join(crow_core::ONBOARDING_FILE)).ok();
        crate::onboarding::init(cx);
    })
}

fn onboarding_sheet_open(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> bool {
    view.read_with(cx, |w, _| matches!(w.sheet, Some(Sheet::Onboarding { .. })))
}

fn onboarding_focuses(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> (FocusHandle, FocusHandle) {
    view.read_with(cx, |w, _| match &w.sheet {
        Some(Sheet::Onboarding { show, no, .. }) => (show.clone(), no.clone()),
        _ => panic!("the onboarding sheet is open"),
    })
}

fn wait_for_file(cx: &mut VisualTestContext, path: &Path, needle: &str) {
    for _ in 0..100 {
        cx.run_until_parked();
        if std::fs::read_to_string(path).is_ok_and(|text| text.contains(needle)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("{path:?} never contained {needle:?}: {:?}", std::fs::read_to_string(path));
}

#[gpui::test]
fn tests_start_past_the_first_launch_sheet(cx: &mut TestAppContext) {
    let root = fixture("onboarding-default");
    let (view, cx) = open(cx, &root);
    assert!(!onboarding_sheet_open(&view, &cx), "a test window does not owe the sheet");
}

#[gpui::test]
fn first_launch_asks_once_and_show_tips_writes_auto(cx: &mut TestAppContext) {
    let root = fixture("onboarding-show");
    let (view, mut cx) = open_first_launch(cx, &root);
    assert!(onboarding_sheet_open(&view, &cx), "a fresh state dir asks");

    let elements = cx.update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec());
    let panel =
        elements.iter().find(|element| element.selector.as_deref() == Some("sheet-panel")).expect("sheet panel");
    assert_eq!(panel.role, Some(Role::Dialog));
    assert_eq!(panel.label.as_deref(), Some("Show tips as you go?"));
    let show =
        elements.iter().find(|element| element.selector.as_deref() == Some("onboarding-show")).expect("Show tips");
    assert_eq!(show.role, Some(Role::Button));
    assert_eq!(show.label.as_deref(), Some("Show tips"));
    let no = elements.iter().find(|element| element.selector.as_deref() == Some("onboarding-no")).expect("No tips");
    assert_eq!(no.role, Some(Role::Button));
    assert_eq!(no.label.as_deref(), Some("No tips"));

    // Return is "Show tips", the default.
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(!onboarding_sheet_open(&view, &cx), "the choice closes the sheet");
    assert_eq!(cx.read_global::<Ui, _>(|ui, _| ui.settings.tips), TipsMode::Auto);
    let settings_file = config_dir(&cx).join("settings.toml");
    wait_for_file(&mut cx, &settings_file, "tips = \"auto\"");
    let onboarding = onboarding_path(&cx);
    wait_for_file(&mut cx, &onboarding, "\"tips_choice\": true");
    assert_eq!(cx.update(|_, cx| crate::onboarding::answered(cx)), Some(true));

    // A relaunch reads the answer and does not ask again.
    cx.update(|_, cx| crate::onboarding::init(cx));
    let window: WindowHandle<CrowWindow> = cx
        .update(|_, cx| {
            cx.open_window(Default::default(), |window, cx| {
                cx.new(|cx| CrowWindow::new(root.to_path_buf(), false, None, window, cx))
            })
        })
        .expect("second window");
    let second = window.root(&mut cx).expect("second root");
    assert!(!onboarding_sheet_open(&second, &cx), "the answer survives the relaunch");
}

#[gpui::test]
fn first_launch_tab_reaches_no_tips(cx: &mut TestAppContext) {
    let root = fixture("onboarding-tab");
    let (view, mut cx) = open_first_launch(cx, &root);
    let (show, no) = onboarding_focuses(&view, &cx);

    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    assert!(cx.update(|window, _| show.is_focused(window)), "Tab reaches Show tips");
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    assert!(cx.update(|window, _| no.is_focused(window)), "Tab reaches No tips");
    cx.simulate_keystrokes("shift-tab");
    settle(&view, &mut cx);
    assert!(cx.update(|window, _| show.is_focused(window)), "Shift-Tab goes back");
    cx.simulate_keystrokes("shift-tab");
    settle(&view, &mut cx);
    assert!(cx.update(|window, _| no.is_focused(window)), "Shift-Tab wraps to No tips");

    // Return activates the focused choice, not always the default.
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(!onboarding_sheet_open(&view, &cx), "the choice closes the sheet");
    assert_eq!(cx.read_global::<Ui, _>(|ui, _| ui.settings.tips), TipsMode::Off);
    let settings_file = config_dir(&cx).join("settings.toml");
    wait_for_file(&mut cx, &settings_file, "tips = \"off\"");
    let onboarding = onboarding_path(&cx);
    wait_for_file(&mut cx, &onboarding, "\"tips_choice\": false");
}

#[gpui::test]
fn first_launch_no_tips_writes_off(cx: &mut TestAppContext) {
    let root = fixture("onboarding-no");
    let (view, mut cx) = open_first_launch(cx, &root);
    let button = cx.debug_bounds("onboarding-no").expect("No tips is laid out");
    cx.simulate_click(button.center(), Default::default());
    settle(&view, &mut cx);
    assert!(!onboarding_sheet_open(&view, &cx), "the choice closes the sheet");
    assert_eq!(cx.read_global::<Ui, _>(|ui, _| ui.settings.tips), TipsMode::Off);
    let settings_file = config_dir(&cx).join("settings.toml");
    wait_for_file(&mut cx, &settings_file, "tips = \"off\"");
    let onboarding = onboarding_path(&cx);
    wait_for_file(&mut cx, &onboarding, "\"tips_choice\": false");
    assert_eq!(cx.update(|_, cx| crate::onboarding::answered(cx)), Some(false));
}

#[gpui::test]
fn first_launch_broken_state_asks_again_without_a_status_error(cx: &mut TestAppContext) {
    let root = fixture("onboarding-broken");
    let (view, cx) = open_with_before(cx, &root, Default::default(), |cx| {
        let state = cx.global::<Ui>().state_dir.clone();
        std::fs::write(state.join(crow_core::ONBOARDING_FILE), "{ not json").expect("break state");
        crate::onboarding::init(cx);
    });
    assert!(onboarding_sheet_open(&view, &cx), "a broken state file asks again");
    assert!(cx.read_global::<Ui, _>(|ui, _| ui.settings_error().is_none()), "state, not config: no status-line error");
}

#[gpui::test]
fn first_launch_escape_keeps_the_default(cx: &mut TestAppContext) {
    let root = fixture("onboarding-escape");
    let (view, mut cx) = open_first_launch(cx, &root);
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(!onboarding_sheet_open(&view, &cx), "Escape closes it");
    assert_eq!(cx.read_global::<Ui, _>(|ui, _| ui.settings.tips), TipsMode::Auto, "the default stays");
    let onboarding = onboarding_path(&cx);
    wait_for_file(&mut cx, &onboarding, "\"tips_choice\": true");
    let settings = std::fs::read_to_string(config_dir(&cx).join("settings.toml")).expect("settings");
    assert!(!settings.contains("tips = \"off\""), "Escape writes no setting: {settings}");
}

// ----- saved searches -----

fn saved_queries_toml(records: &[(&str, &str, &str, Option<&str>)]) -> String {
    let mut text = String::from("# test saved queries\n");
    for (id, name, root, kind) in records {
        text.push_str(&format!(
            "[[query]]\nid = \"{id}\"\nname = \"{name}\"\nscope = \"folder\"\nroot = \"{root}\"\ntext = \"\"\nmatch = \"names\"\ninclude_hidden = true\nenter_hidden_folders = false\nexclusions = \"configured\"\n"
        ));
        if let Some(kind) = kind {
            text.push_str(&format!("kind = \"{kind}\"\n"));
        }
        text.push('\n');
    }
    text
}

fn saved_sidebar_toml(root: &Path) -> String {
    format!(
        "[[group]]\nname = \"Favorites\"\nitems = [{{ path = \"{}\" }}]\n[recent]\nshow = false\n[sections]\norder = [\"saved-queries\"]\n",
        root.display()
    )
}

fn wait_for_pane_search(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) {
    for _ in 0..400 {
        cx.run_until_parked();
        let busy = pane(view, cx)
            .read_with(cx, |pane, cx| pane.saved_session().is_some_and(|search| search.read(cx).is_searching()));
        if !busy {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("saved-query search never finished");
}

#[gpui::test]
fn saved_query_is_a_destination_with_history_and_results(cx: &mut TestAppContext) {
    let root = fixture("saved-query-destination");
    std::fs::write(root.join("doc.pdf"), b"x").expect("write pdf");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &saved_sidebar_toml(&root));
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        &saved_queries_toml(&[("pdfs", "PDFs", &root.display().to_string(), Some("pdf"))]),
    );

    // Down onto the saved row only moves the sidebar cursor; it does not start a
    // result session while passing over the virtual destination.
    cx.simulate_keystrokes("tab down down");
    settle(&view, &mut cx);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::Folder(root.to_path_buf()),
        "an arrow over a saved row does not navigate"
    );
    assert!(pane(&view, &cx).read_with(&cx, |pane, _| pane.saved_session().is_none()));

    cx.simulate_keystrokes("enter");
    wait_for_pane_search(&view, &mut cx);
    let id = crow_core::SavedQueryId::new("pdfs").unwrap();
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::SavedQuery(id.clone())
    );
    let paths =
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.saved_session().expect("a session").read(cx).result_paths());
    assert_eq!(paths, [root.join("doc.pdf")], "only the PDF passes the predicate");
    let state = bar_state(&view, &mut cx);
    assert_eq!(state.path.parts.last().map(|(name, _)| name.as_str()), Some("doc.pdf"));
    let title = pane(&view, &cx)
        .read_with(&cx, |pane, _| pane.saved_session())
        .expect("session")
        .read_with(&cx, |search, _| search.title().to_owned());
    assert_eq!(title, "PDFs", "the destination title names the session");

    cx.simulate_keystrokes("cmd-1 cmd-2 cmd-3 cmd-4");
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::SavedQuery(id.clone()),
        "view shortcuts leave the saved destination intact"
    );

    // Back returns to the folder; Forward restores the same saved destination and
    // its retained result session.
    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::Folder(root.to_path_buf())
    );
    cx.simulate_keystrokes("cmd-]");
    // A watcher notification reruns the visible destination and keeps its path.
    pane(&view, &cx)
        .read_with(&cx, |pane, _| pane.saved_session())
        .expect("session")
        .update(&mut cx, |search, cx| search.mark_dirty(cx));
    wait_for_pane_search(&view, &mut cx);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::SavedQuery(id)
    );

    // Cmd-F refocuses the destination's own field instead of opening the overlay.
    cx.simulate_keystrokes("cmd-f");
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "no transient overlay over a destination");
    cx.simulate_keystrokes("escape");
    assert!(
        matches!(
            pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
            crow_core::Location::SavedQuery(_)
        ),
        "Escape leaves Q as the tab's location"
    );
}

#[gpui::test]
fn tag_destination_searches_spotlight_and_survives_history(cx: &mut TestAppContext) {
    let root = fixture("tag-destination");
    let (view, mut cx) = open(cx, &root);
    write_config(
        &view,
        &mut cx,
        "sidebar.toml",
        &format!(
            "pinned_tags = [\"Work\"]\n[[group]]\nname = \"Favorites\"\nitems = [{{ path = \"{}\" }}]\n[recent]\nshow = false\n[sections]\norder = [\"tags\"]\n",
            root.display()
        ),
    );
    assert_eq!(view.read_with(&cx, |_, cx| cx.global::<Ui>().tags.all()), ["Work"]);
    let hit = crow_macos::SpotlightHit { path: root.join("notes.txt"), is_dir: false, modified: None, size: 0 };
    cx.update(|_, cx| {
        crate::effects::recording(cx).expect("recording effects").set_spotlight_hits(vec![vec![hit.clone()]])
    });

    let row = cx.debug_bounds("sidebar-3").expect("the pinned tag row");
    cx.simulate_click(row.center(), gpui::Modifiers::default());
    wait_for_pane_search(&view, &mut cx);
    let tag = crow_core::TagId::new("Work");
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::Tag(tag.clone())
    );
    cx.simulate_keystrokes("cmd-1 cmd-2 cmd-3 cmd-4");
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::Tag(tag.clone()),
        "view shortcuts leave the tag destination intact"
    );
    let session = pane(&view, &cx).read_with(&cx, |pane, _| pane.saved_session()).expect("tag session");
    assert_eq!(session.read_with(&cx, |search, _| search.result_paths()), [root.join("notes.txt")]);
    assert_eq!(session.read_with(&cx, |search, _| search.title().to_owned()), "Work");
    assert!(
        effect_calls(&mut cx).iter().any(|call| matches!(call, crate::effects::Call::SpotlightExpression(expression) if expression == "kMDItemUserTags == \"Work\"")),
        "the tag destination asks Spotlight for the exact tag"
    );

    // A batch from an older folder/title or spec cannot change this snapshot.
    let stale = crow_macos::SpotlightHit { path: root.join("alpha"), is_dir: true, modified: None, size: 0 };
    session.update(&mut cx, |search, cx| search.inject_stale_spotlight_for_test(vec![stale], cx));
    assert_eq!(session.read_with(&cx, |search, _| search.result_paths()), [root.join("notes.txt")]);

    // Saving from the tag destination prefills the tag predicate and writes it.
    let window = cx.update(|_, cx| cx.windows()[0]);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |this, cx| this.save_search(&SaveSearch, window, cx));
    })
    .expect("open the save form");
    assert!(view.read_with(&cx, |w, _| matches!(w.sheet, Some(Sheet::SavedQuery(_)))));
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |this, cx| this.confirm_saved_query_form(window, cx));
    })
    .expect("save the form");
    for _ in 0..200 {
        cx.run_until_parked();
        let path = config_dir(&cx).join("saved-queries.toml");
        if std::fs::read_to_string(&path).is_ok_and(|text| text.contains("[[query]]")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let text = std::fs::read_to_string(config_dir(&cx).join("saved-queries.toml")).unwrap();
    assert!(text.contains("tags = [\"Work\"]"), "{text}");

    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::Folder(root.to_path_buf())
    );
    cx.simulate_keystrokes("cmd-]");
    wait_for_pane_search(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()), crow_core::Location::Tag(tag));
}

/// Finder's on-disk tag attribute for `["Work"]`, as a binary plist.
const WORK_TAG_PLIST: &str =
    "62706c6973743030a10154576f726b080a000000000000010100000000000000020000000000000000000000000000000f";

fn set_work_tag(path: &Path) {
    let status = std::process::Command::new("xattr")
        .args(["-wx", "com.apple.metadata:_kMDItemUserTags", WORK_TAG_PLIST])
        .arg(path)
        .status()
        .expect("run xattr");
    assert!(status.success(), "set the Finder tag on {}", path.display());
}

fn clear_work_tag(path: &Path) {
    let _ = std::process::Command::new("xattr").args(["-d", "com.apple.metadata:_kMDItemUserTags"]).arg(path).status();
}

#[gpui::test]
fn saved_query_tags_and_text_use_one_spotlight_expression(cx: &mut TestAppContext) {
    let root = fixture("saved-query-this-mac-tags");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &saved_sidebar_toml(&root));
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        "[[query]]\nid = \"work-notes\"\nname = \"Work notes\"\nscope = \"this-mac\"\ntext = \"note\"\nmatch = \"names\"\ntags = [\"Work\"]\n",
    );
    let hit = crow_macos::SpotlightHit { path: root.join("notes.txt"), is_dir: false, modified: None, size: 0 };
    cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").set_spotlight_hits(vec![vec![hit]]));
    cx.simulate_keystrokes("tab down down enter");
    wait_for_pane_search(&view, &mut cx);
    let session = pane(&view, &cx).read_with(&cx, |pane, _| pane.saved_session()).expect("saved session");
    assert_eq!(session.read_with(&cx, |search, _| search.result_paths()), [root.join("notes.txt")]);
    assert!(
        effect_calls(&mut cx).iter().any(|call| matches!(call, crate::effects::Call::SpotlightExpression(expression)
            if expression == "kMDItemFSName == \"*note*\"cd && kMDItemUserTags == \"Work\"")),
        "the text and tag predicate become one metadata expression"
    );
}

#[gpui::test]
fn saved_query_tag_predicate_follows_a_tag_change(cx: &mut TestAppContext) {
    let root = fixture("saved-query-tags");
    let notes = root.join("notes.txt");
    set_work_tag(&notes);
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &saved_sidebar_toml(&root));
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        &format!(
            "[[query]]\nid = \"work\"\nname = \"Work\"\nscope = \"folder\"\nroot = \"{}\"\ntext = \"\"\nmatch = \"names\"\ntags = [\"Work\"]\n",
            root.display()
        ),
    );
    cx.simulate_keystrokes("tab down down enter");
    wait_for_pane_search(&view, &mut cx);
    let session = pane(&view, &cx).read_with(&cx, |pane, _| pane.saved_session()).expect("saved tag session");
    let results = session.read_with(&cx, |search, _| search.result_paths());
    assert_eq!(results.len(), 1);
    assert_eq!(results[0], notes);

    clear_work_tag(&notes);
    session.update(&mut cx, |search, cx| search.refresh_now(cx));
    wait_for_pane_search(&view, &mut cx);
    assert_eq!(
        session.read_with(&cx, |search, _| search.result_paths()),
        Vec::<PathBuf>::new(),
        "removing the Finder tag removes the saved-query result"
    );
}

#[gpui::test]
fn saved_query_updates_externally_and_removal_shows_unavailable(cx: &mut TestAppContext) {
    let root = fixture("saved-query-update");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &saved_sidebar_toml(&root));
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        &saved_queries_toml(&[("docs", "Documents", &root.display().to_string(), Some("text"))]),
    );
    cx.simulate_keystrokes("tab down down enter");
    wait_for_pane_search(&view, &mut cx);
    let paths = pane(&view, &cx)
        .read_with(&cx, |pane, _| pane.saved_session())
        .expect("session")
        .read_with(&cx, |search, _| search.result_paths());
    assert!(paths.iter().any(|path| path.ends_with("notes.txt")), "{paths:?}");

    // An external title edit replaces the stored spec and refreshes the tab title.
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        &saved_queries_toml(&[("docs", "Renamed", &root.display().to_string(), Some("text"))]),
    );
    wait_for_pane_search(&view, &mut cx);
    let title = pane(&view, &cx)
        .read_with(&cx, |pane, _| pane.saved_session())
        .expect("session")
        .read_with(&cx, |search, _| search.title().to_owned());
    assert_eq!(title, "Renamed");

    // Back to the folder, remove the record, then visit the id from Forward: the
    // destination stays an unavailable saved-query location, never a fake path.
    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    write_config(&view, &mut cx, "saved-queries.toml", "# none\n");
    cx.simulate_keystrokes("cmd-]");
    settle(&view, &mut cx);
    assert!(matches!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::SavedQuery(_)
    ));
    assert!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.saved_unavailable(cx)).is_some(),
        "a removed id shows an unavailable destination"
    );
}

#[gpui::test]
fn save_search_writes_the_record_and_keeps_the_live_search(cx: &mut TestAppContext) {
    let root = fixture("save-search");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let window = cx.update(|_, cx| cx.windows()[0]);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |this, cx| this.save_search(&SaveSearch, window, cx));
    })
    .expect("open the save form");
    assert!(view.read_with(&cx, |w, _| matches!(w.sheet, Some(Sheet::SavedQuery(_)))));

    cx.update_window(window, |_, window, cx| {
        view.update(cx, |this, cx| this.confirm_saved_query_form(window, cx));
    })
    .expect("save the form");
    for _ in 0..200 {
        cx.run_until_parked();
        let path = config_dir(&cx).join("saved-queries.toml");
        if std::fs::read_to_string(&path).is_ok_and(|text| text.contains("[[query]]")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let text = std::fs::read_to_string(config_dir(&cx).join("saved-queries.toml")).unwrap();
    assert!(text.contains("name = \"notes\""), "{text}");
    assert!(text.contains("kind = \"") || text.contains("modified_within_days"), "{text}");
    assert!(view.read_with(&cx, |w, _| w.search.is_some()), "saving from Cmd-F leaves the live search open");
    assert!(!view.read_with(&cx, |w, _| w.sheet.is_some()), "the form closes after a successful save");
}

#[gpui::test]
fn two_tabs_keep_their_own_saved_destination_sessions(cx: &mut TestAppContext) {
    let root = fixture("saved-query-two-tabs");
    std::fs::write(root.join("doc.pdf"), b"x").expect("write pdf");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &saved_sidebar_toml(&root));
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        &saved_queries_toml(&[("pdfs", "PDFs", &root.display().to_string(), Some("pdf"))]),
    );
    cx.simulate_keystrokes("tab down down enter");
    wait_for_pane_search(&view, &mut cx);
    let id = crow_core::SavedQueryId::new("pdfs").unwrap();
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::SavedQuery(id.clone())
    );

    // A second tab starts at the folder and gets its own session for the same id.
    cx.simulate_keystrokes("cmd-t");
    settle(&view, &mut cx);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::Folder(root.to_path_buf())
    );
    cx.simulate_keystrokes("tab down down enter");
    wait_for_pane_search(&view, &mut cx);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::SavedQuery(id.clone())
    );

    // Switching tabs leaves each tab's destination and result session intact.
    cx.simulate_keystrokes("cmd-shift-[");
    settle(&view, &mut cx);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::SavedQuery(id.clone())
    );
    cx.simulate_keystrokes("cmd-shift-]");
    wait_for_pane_search(&view, &mut cx);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, _| pane.location().to_owned()),
        crow_core::Location::SavedQuery(id)
    );
}

#[gpui::test]
fn saved_sidebar_rows_open_independently_by_mouse_and_keyboard(cx: &mut TestAppContext) {
    let root = fixture("saved-query-sidebar-activation");
    std::fs::write(root.join("doc.pdf"), b"x").expect("write pdf");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &saved_sidebar_toml(&root));
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        &saved_queries_toml(&[
            ("pdfs", "PDFs", &root.display().to_string(), Some("pdf")),
            ("text", "Text", &root.display().to_string(), Some("text")),
        ]),
    );
    wait_for_selector(&view, &mut cx, "sidebar-4");
    click_selector(&mut cx, "sidebar-3");
    wait_for_pane_search(&view, &mut cx);
    let active_id =
        |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |pane, _| pane.location().saved_query_id().cloned());
    assert_eq!(active_id(&cx).unwrap().as_str(), "pdfs");
    click_selector(&mut cx, "sidebar-4");
    wait_for_pane_search(&view, &mut cx);
    assert_eq!(active_id(&cx).unwrap().as_str(), "text");

    cx.simulate_keystrokes("cmd-f tab tab up");
    assert_eq!(active_id(&cx).unwrap().as_str(), "text", "an arrow alone never opens a query");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    wait_for_pane_search(&view, &mut cx);
    assert_eq!(active_id(&cx).unwrap().as_str(), "pdfs");
}

#[gpui::test]
fn clearing_search_clears_the_result_selection(cx: &mut TestAppContext) {
    let root = fixture("search-clear-selection");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search");
    assert!(!search.read_with(&cx, |search, _| search.result_paths()).is_empty());
    cx.simulate_keystrokes("cmd-f cmd-backspace");
    assert!(search.read_with(&cx, |search, _| search.result_paths()).is_empty());
    assert!(search.read_with(&cx, |search, _| search.selected_entry()).is_none());
}

/// Let the sheet's off-main validation finish; it is not part of the operation queue.
fn pump_batch(cx: &mut VisualTestContext) {
    for _ in 0..40 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
}

#[gpui::test]
fn batch_rename_preview_names_align_with_the_heading(cx: &mut TestAppContext) {
    let root = fixture("batch-preview-columns");
    std::fs::write(root.join("notes with a substantially longer name.txt"), "").unwrap();
    for width in [640., 1080.] {
        let (view, mut cx) = open_sized(cx, &root, width, 600.);
        cx.simulate_keystrokes("cmd-a f2");
        settle(&view, &mut cx);

        for filled in [false, true] {
            if filled {
                cx.simulate_input("notes");
                cx.simulate_keystrokes("tab");
                cx.simulate_input("revised");
                pump_batch(&mut cx);
            }
            let heading = cx.debug_bounds("batch-preview-new-name-heading").expect("New name heading");
            for selector in [
                "batch-preview-new-name-0",
                "batch-preview-new-name-1",
                "batch-preview-new-name-2",
                "batch-preview-new-name-3",
            ] {
                let name = cx.debug_bounds(selector).expect("preview name");
                assert_eq!(name.left(), heading.left(), "width {width}, filled {filled}, {selector}");
                assert!(name.right() <= heading.right());
            }
        }
    }
}

/// The rule bar wraps instead of overflowing: at the narrowest window every
/// control of each mode sits inside the sheet and none overlaps another.
#[gpui::test]
fn batch_rename_rule_bar_fits_the_sheet_in_every_mode(cx: &mut TestAppContext) {
    let root = fixture("batch-rule-bar");
    for width in [640., 1080.] {
        let (view, mut cx) = open_sized(cx, &root, width, 600.);
        cx.simulate_keystrokes("cmd-a f2");
        settle(&view, &mut cx);
        let modes: [(&str, &[&str]); 3] = [
            ("batch-rule-replace", &["batch-field-find", "batch-field-replace"]),
            ("batch-rule-add", &["batch-field-add", "batch-add-after", "batch-add-before"]),
            ("batch-rule-number", &["batch-field-base", "batch-field-start", "batch-field-padding"]),
        ];
        for (rule, controls) in modes {
            let rule_center = cx.debug_bounds(rule).expect("rule control").center();
            cx.simulate_click(rule_center, Default::default());
            pump_batch(&mut cx);
            let panel = cx.debug_bounds("sheet-panel").expect("sheet panel");
            let mut selectors =
                vec!["batch-rule-replace", "batch-rule-add", "batch-rule-number", "batch-keep-extension"];
            selectors.extend(controls);
            let bounds: Vec<_> = selectors
                .iter()
                .map(|selector| {
                    (*selector, cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} at {width}")))
                })
                .collect();
            for (selector, bound) in &bounds {
                assert!(
                    bound.left() >= panel.left() && bound.right() <= panel.right(),
                    "{selector} stays inside the sheet at {width}: {bound:?} in {panel:?}"
                );
            }
            for (index, (first, a)) in bounds.iter().enumerate() {
                for (second, b) in &bounds[index + 1..] {
                    assert!(!a.intersects(b), "{first} and {second} overlap at {width} in {rule}");
                }
            }
        }
    }
}

/// A form error is shown once, above the table, and marks its own field.
#[gpui::test]
fn batch_rename_form_error_marks_the_field_and_clears(cx: &mut TestAppContext) {
    let root = fixture("batch-form-error");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-a f2");
    settle(&view, &mut cx);
    let error_field = |view: &Entity<CrowWindow>, cx: &VisualTestContext| {
        view.read_with(cx, |w, _| match &w.sheet {
            Some(Sheet::BatchRename(sheet)) => sheet.preview.error_field,
            _ => panic!("batch sheet"),
        })
    };
    assert_eq!(error_field(&view, &cx), Some(crow_core::batch_rename::FormField::Find), "blank Find is the error");
    assert!(cx.debug_bounds("batch-error").is_some(), "the message strip is up");

    let number = cx.debug_bounds("batch-rule-number").expect("Numbering rule").center();
    cx.simulate_click(number, Default::default());
    cx.simulate_input("Trip");
    cx.simulate_keystrokes("tab");
    cx.simulate_input("one");
    pump_batch(&mut cx);
    assert_eq!(error_field(&view, &cx), Some(crow_core::batch_rename::FormField::Start));
    assert!(cx.debug_bounds("batch-error").is_some());
    cx.simulate_keystrokes("enter");
    pump_batch(&mut cx);
    assert!(sheet_open(&view, &cx), "Enter on a form error refuses (the bad field shakes) and keeps the sheet");

    cx.simulate_keystrokes("cmd-a");
    cx.simulate_input("1");
    pump_batch(&mut cx);
    assert_eq!(error_field(&view, &cx), None, "a readable start clears the error");
    assert!(cx.debug_bounds("batch-error").is_none(), "the strip is gone with the error");
}

/// A clash tints its row but never changes its height: the list is uniform.
#[gpui::test]
fn batch_rename_conflict_rows_keep_the_row_height(cx: &mut TestAppContext) {
    let root = TestRoot::new("crow-app-batch-conflict-");
    for name in ["a1.txt", "a2.txt", "b1.txt"] {
        std::fs::write(root.join(name), "x").expect("create fixture");
    }
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-a f2");
    settle(&view, &mut cx);
    cx.simulate_input("a");
    cx.simulate_keystrokes("tab");
    cx.simulate_input("b");
    pump_batch(&mut cx);
    let (blocked, can_submit) = view.read_with(&cx, |w, _| match &w.sheet {
        Some(Sheet::BatchRename(sheet)) => (sheet.row_state(0).cloned(), sheet.can_submit()),
        _ => panic!("batch sheet"),
    });
    assert!(
        matches!(blocked, Some(crow_fs::ops::BatchRowState::Invalid(_))),
        "a1.txt would take the existing b1.txt: {blocked:?}"
    );
    assert!(!can_submit, "Rename stays off while a row is invalid");
    let heights: Vec<_> = ["batch-preview-0", "batch-preview-1", "batch-preview-2"]
        .into_iter()
        .map(|selector| cx.debug_bounds(selector).expect("preview row").size.height)
        .collect();
    assert!(heights.iter().all(|height| *height == heights[0]), "rows share one height: {heights:?}");
}

#[gpui::test]
fn batch_rename_sheet_previews_applies_one_activity_and_undo_selects(cx: &mut TestAppContext) {
    let root = fixture("batch-sheet-apply");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-a f2");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| matches!(w.sheet, Some(Sheet::BatchRename(_)))));
    assert!(
        !view.read_with(&cx, |w, _| match &w.sheet {
            Some(Sheet::BatchRename(sheet)) => sheet.can_submit(),
            _ => true,
        }),
        "an empty find field cannot submit"
    );

    let (find, replace) = view.read_with(&cx, |w, cx| match &w.sheet {
        Some(Sheet::BatchRename(sheet)) => {
            (sheet.find.read(cx).focus_handle(cx), sheet.replace.read(cx).focus_handle(cx))
        }
        _ => panic!("batch sheet"),
    });
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(find), "typing starts in Find");
    cx.simulate_keystrokes("tab");
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(replace), "Tab reaches Replace");

    let add = cx.debug_bounds("batch-rule-add").expect("Add Text rule").center();
    cx.simulate_click(add, Default::default());
    cx.simulate_input(" x");
    pump_batch(&mut cx);
    assert!(
        view.read_with(&cx, |w, _| match &w.sheet {
            Some(Sheet::BatchRename(sheet)) =>
                sheet.can_submit() && sheet.preview.rows.iter().any(|row| row.destination_name == "alpha x"),
            _ => false,
        }),
        "the preview shows the applied rule and enables Rename"
    );
    assert!(root.join("alpha").exists(), "preview changes no disk state");

    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(!sheet_open(&view, &cx), "Enter submits and closes the sheet");
    assert!(root.join("alpha x").is_dir(), "the displayed mapping was applied");
    assert!(root.join("beta x").is_dir());
    assert!(root.join("notes x.txt").is_file());

    let (entries, steps, label) = view.read_with(&cx, |_, cx| {
        let ops = cx.global::<Operations>();
        let entry = ops.log.last().expect("activity entry");
        (ops.log.len(), entry.record.steps.len(), entry.record.label.clone())
    });
    assert_eq!(entries, 1, "one Activity record for the batch");
    assert_eq!(steps, 1, "one grouped undo step");
    assert_eq!(label, "Rename 3 items");
    pump_batch(&mut cx);

    let paths = pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_paths(cx));
    assert_eq!(
        paths,
        vec![root.join("alpha x"), root.join("beta x"), root.join("notes x.txt")],
        "the selection follows the final names"
    );
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.selection_cursor(cx)),
        Some(root.join("alpha x")),
        "the cursor follows its item to the final name"
    );
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_bytes(cx)),
        (6, 2),
        "the selected total follows the same items, not the old bytes twice or not at all"
    );

    cx.simulate_keystrokes("cmd-z");
    settle(&view, &mut cx);
    pump_batch(&mut cx);
    assert!(root.join("alpha").is_dir() && root.join("notes.txt").is_file(), "undo restores the batch");
    let paths = pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_paths(cx));
    assert_eq!(paths, vec![root.join("alpha"), root.join("beta"), root.join("notes.txt")]);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_bytes(cx)),
        (6, 2),
        "undo maps the selected total back without double counting"
    );

    cx.simulate_keystrokes("cmd-shift-z");
    settle(&view, &mut cx);
    pump_batch(&mut cx);
    assert!(root.join("alpha x").is_dir() && root.join("notes x.txt").is_file(), "redo repeats the batch");
    let paths = pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_paths(cx));
    assert_eq!(paths, vec![root.join("alpha x"), root.join("beta x"), root.join("notes x.txt")]);
    assert_eq!(
        pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_bytes(cx)),
        (6, 2),
        "redo maps the selected total forward without double counting"
    );
}

#[gpui::test]
fn a_large_batch_rename_builds_its_preview_off_the_main_thread(cx: &mut TestAppContext) {
    let root = TestRoot::new("crow-app-batch-large-");
    for index in 0..600 {
        std::fs::write(root.join(format!("file-{index:03}.txt")), "x").expect("create fixture");
    }
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-a f2");
    settle(&view, &mut cx);
    assert!(sheet_open(&view, &cx));
    let preview_names = |view: &Entity<CrowWindow>, cx: &VisualTestContext| {
        view.read_with(cx, |w, _| match &w.sheet {
            Some(Sheet::BatchRename(sheet)) => {
                (sheet.preview.rows.len(), sheet.preview.rows[0].destination_name.clone())
            }
            _ => panic!("batch sheet"),
        })
    };
    assert_eq!(preview_names(&view, &cx), (600, "file-000.txt".to_owned()));

    // Typing does not rebuild 600 rows on the main thread: the rows on screen stay
    // and the sheet is busy until the debounced background preview lands.
    cx.simulate_input("file");
    assert_eq!(preview_names(&view, &cx).1, "file-000.txt");
    assert!(view.read_with(&cx, |w, _| match &w.sheet {
        Some(Sheet::BatchRename(sheet)) => sheet.validating && !sheet.can_submit(),
        _ => false,
    }));
    cx.simulate_keystrokes("tab");
    cx.simulate_input("doc");
    pump_batch(&mut cx);
    assert_eq!(preview_names(&view, &cx), (600, "doc-000.txt".to_owned()), "the latest form wins");
    assert!(view.read_with(&cx, |w, _| match &w.sheet {
        Some(Sheet::BatchRename(sheet)) => sheet.can_submit(),
        _ => false,
    }));
}

#[gpui::test]
fn batch_rename_escape_changes_nothing_and_keeps_the_selection(cx: &mut TestAppContext) {
    let root = fixture("batch-sheet-escape");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-a f2");
    settle(&view, &mut cx);
    let add = cx.debug_bounds("batch-rule-add").expect("Add Text rule").center();
    cx.simulate_click(add, Default::default());
    cx.simulate_input(" x");
    pump_batch(&mut cx);
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(!sheet_open(&view, &cx), "Escape closes the sheet");
    assert!(root.join("alpha").exists() && root.join("notes.txt").exists(), "no disk change on Escape");
    assert!(cx.update(|_, cx| cx.global::<Operations>().is_idle()), "nothing was queued");
    let paths = pane(&view, &cx).read_with(&cx, |pane, cx| pane.selected_paths(cx));
    assert_eq!(paths, vec![root.join("alpha"), root.join("beta"), root.join("notes.txt")]);
}

#[gpui::test]
fn batch_rename_controls_activate_from_the_keyboard(cx: &mut TestAppContext) {
    let root = fixture("batch-sheet-keys");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-a f2");
    settle(&view, &mut cx);

    // Find is focused. Shift-Tab walks back through the rule radios.
    cx.simulate_keystrokes("shift-tab");
    cx.simulate_keystrokes("space");
    assert!(
        view.read_with(&cx, |w, _| matches!(
            &w.sheet,
            Some(Sheet::BatchRename(sheet)) if sheet.kind == crow_core::batch_rename::RenameKind::Number
        )),
        "Space activates the focused Numbering radio"
    );
    let base_focus = view.read_with(&cx, |w, cx| match &w.sheet {
        Some(Sheet::BatchRename(sheet)) => sheet.base.read(cx).focus_handle(cx),
        _ => panic!("batch sheet"),
    });
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(base_focus),
        "switching rules focuses the rule's first field"
    );

    // Numbering focuses Base. Shift-Tab back to Numbering, then Add Text.
    cx.simulate_keystrokes("shift-tab shift-tab space");
    assert!(
        view.read_with(&cx, |w, _| matches!(
            &w.sheet,
            Some(Sheet::BatchRename(sheet)) if sheet.kind == crow_core::batch_rename::RenameKind::AddText
        )),
        "Space activates the focused Add Text radio"
    );
    let add_focus = view.read_with(&cx, |w, cx| match &w.sheet {
        Some(Sheet::BatchRename(sheet)) => sheet.add.read(cx).focus_handle(cx),
        _ => panic!("batch sheet"),
    });
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(add_focus.clone()));

    cx.simulate_input(" x");
    pump_batch(&mut cx);
    assert!(view.read_with(&cx, |w, _| match &w.sheet {
        Some(Sheet::BatchRename(sheet)) => sheet.can_submit(),
        _ => false,
    }));

    // Enter on a focused rule changes the rule; it does not submit the batch.
    cx.simulate_keystrokes("shift-tab shift-tab enter");
    assert!(sheet_open(&view, &cx), "the sheet stays open");
    assert!(root.join("alpha").is_dir() && !root.join("alpha x").exists(), "Enter on a rule does not rename");
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(add_focus),
        "Enter activated Add Text and moved to its field"
    );

    // Add -> After -> Before -> Keep extension. Space toggles it; Enter on
    // Cancel closes without submitting the valid preview.
    cx.simulate_keystrokes("tab tab tab space");
    assert!(
        view.read_with(&cx, |w, _| matches!(
            &w.sheet,
            Some(Sheet::BatchRename(sheet)) if !sheet.preserve_extension
        )),
        "Space toggles Keep extension"
    );
    cx.simulate_keystrokes("tab enter");
    settle(&view, &mut cx);
    assert!(!sheet_open(&view, &cx), "Enter on Cancel closes the sheet");
    assert!(root.join("alpha").is_dir(), "Cancel does not rename");
    assert!(!root.join("alpha x").exists());
}

#[gpui::test]
fn batch_rename_validation_shows_blocked_targets_in_the_sheet(cx: &mut TestAppContext) {
    let root = fixture("batch-sheet-blocked");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-a f2");
    settle(&view, &mut cx);
    // Find "a" and replace it with "e": beta -> bete (free), alpha -> elph e?? no;
    // use Find "beta" Replace "notes.txt" so beta collides with the unselected row.
    cx.simulate_input("beta");
    cx.simulate_keystrokes("tab");
    cx.simulate_input("notes.txt");
    pump_batch(&mut cx);
    let (blocked, can_submit) = view.read_with(&cx, |w, _| match &w.sheet {
        Some(Sheet::BatchRename(sheet)) => {
            (sheet.preview.rows.iter().any(|row| row.destination_name == "notes.txt"), sheet.can_submit())
        }
        _ => (false, true),
    });
    assert!(blocked, "the rule targets the occupied name");
    assert!(!can_submit, "an occupied target keeps Rename disabled");
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(root.join("beta").exists() && root.join("notes.txt").exists());
}

#[gpui::test]
fn batch_rename_from_search_results_accepts_multiple_parents(cx: &mut TestAppContext) {
    let root = fixture("batch-search");
    std::fs::write(root.join("alpha/one-match.txt"), "one").expect("write");
    std::fs::write(root.join("beta/two-match.txt"), "two").expect("write");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("match");
    wait_for_search(&view, &mut cx);
    let count = view.read_with(&cx, |w, cx| w.search.as_ref().map_or(0, |search| search.read(cx).result_count()));
    assert_eq!(count, 2, "two results from different folders");
    cx.simulate_keystrokes("down cmd-a f2");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| matches!(w.sheet, Some(Sheet::BatchRename(_)))));

    let add = cx.debug_bounds("batch-rule-add").expect("Add Text rule").center();
    cx.simulate_click(add, Default::default());
    cx.simulate_input(" x");
    pump_batch(&mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    pump_batch(&mut cx);
    assert!(root.join("alpha/one-match x.txt").is_file(), "renamed in its own parent");
    assert!(root.join("beta/two-match x.txt").is_file(), "a distinct parent is accepted");
    assert!(!root.join("alpha/one-match.txt").exists());
}

#[gpui::test]
fn batch_rename_rejects_a_changed_source_after_the_preview(cx: &mut TestAppContext) {
    let root = fixture("batch-late-change");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-a f2");
    settle(&view, &mut cx);
    let add = cx.debug_bounds("batch-rule-add").expect("Add Text rule").center();
    cx.simulate_click(add, Default::default());
    cx.simulate_input(" x");
    pump_batch(&mut cx);
    assert!(view.read_with(&cx, |w, _| match &w.sheet {
        Some(Sheet::BatchRename(sheet)) => sheet.can_submit(),
        _ => false,
    }));

    std::fs::write(root.join("notes.txt"), "changed after the preview").expect("change source");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    pump_batch(&mut cx);
    assert!(root.join("alpha").exists() && root.join("beta").exists() && root.join("notes.txt").exists());
    assert!(!root.join("alpha x").exists(), "nothing was staged for the stale batch");
    let (error, steps) = view.read_with(&cx, |_, cx| {
        let entry = cx.global::<Operations>().log.last().expect("activity entry");
        (entry.error.clone(), entry.record.steps.len())
    });
    assert_eq!(steps, 0, "a stale preview has no undoable batch");
    assert!(error.as_ref().is_some_and(|error| error.contains("changed since the preview")), "{error:?}");
}

fn navigate_to(view: &Entity<CrowWindow>, cx: &mut VisualTestContext, dir: PathBuf) {
    let pane = pane(view, cx);
    pane.update(cx, |pane, cx| pane.navigate(dir, cx));
    settle(view, cx);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

#[gpui::test]
fn holding_over_back_undoes_springs_then_walks_history(cx: &mut TestAppContext) {
    let root = fixture("drop-spring-back");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    navigate_to(&view, &mut cx, root.join("alpha"));
    let pane = pane(&view, &cx);
    let dir = |cx: &VisualTestContext| pane.read_with(cx, |pane, cx| pane.current_dir(cx));
    let inner = cx.debug_bounds("row-inner").expect("inner row").center();
    let back = cx.debug_bounds("back").expect("Back button").center();

    cx.simulate_event(external_entered(inner, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(inner, Default::default()));
    spring_delay(&mut cx, 601);
    assert_eq!(dir(&cx), root.join("alpha/inner"), "the folder sprang open");

    cx.simulate_event(external_pending(back, Default::default()));
    spring_delay(&mut cx, 599);
    assert_eq!(dir(&cx), root.join("alpha/inner"), "Back waits the same delay");
    spring_delay(&mut cx, 2);
    assert_eq!(dir(&cx), root.join("alpha"), "Back first undoes the spring");

    spring_delay(&mut cx, 601);
    assert_eq!(dir(&cx), root.to_path_buf(), "holding still steps back through real history");

    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let beta = cx.debug_bounds("row-beta").expect("beta row in the history step").center();
    cx.simulate_event(external_pending(beta, Default::default()));
    cx.simulate_event(external_submit(beta, Default::default()));
    settle(&view, &mut cx);
    assert!(root.join("beta/notes.txt").exists(), "the drop landed where Back led");
    assert_eq!(dir(&cx), root.to_path_buf(), "the history step stays shown");
    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(dir(&cx), root.join("alpha"), "one Back step returns to the drag's origin");
}

#[gpui::test]
fn releasing_over_back_cancels_and_restores_the_origin(cx: &mut TestAppContext) {
    let root = fixture("drop-spring-back-release");
    std::fs::remove_dir_all(root.join("alpha/inner")).expect("empty alpha");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let pane = pane(&view, &cx);
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    let back = cx.debug_bounds("back").expect("Back button").center();
    cx.simulate_event(external_entered(alpha, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(alpha, Default::default()));
    spring_delay(&mut cx, 601);
    assert_eq!(pane.read_with(&cx, |pane, cx| pane.current_dir(cx)), root.join("alpha"));

    cx.simulate_event(external_pending(back, Default::default()));
    cx.simulate_event(external_submit(back, Default::default()));
    settle(&view, &mut cx);
    assert_eq!(pane.read_with(&cx, |pane, cx| pane.current_dir(cx)), root.to_path_buf(), "origin restored");
    assert!(root.join("notes.txt").exists(), "Back never takes a drop");
    assert!(!pane.read_with(&cx, |pane, _| pane.can_go_back()), "no Back step");
}

#[gpui::test]
fn an_armed_folder_blinks_twice_before_it_springs(cx: &mut TestAppContext) {
    let root = fixture("drop-spring-cue");
    std::fs::remove_dir_all(root.join("alpha/inner")).expect("empty alpha");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let pane = pane(&view, &cx);
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    let cue = |cx: &mut VisualTestContext| cx.update(|_, cx| cx.try_global::<crate::drag_drop::SpringCue>().cloned());
    let armed = Some(crate::drag_drop::DropLocation::Folder(root.join("alpha")));

    cx.simulate_event(external_entered(alpha, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(alpha, Default::default()));
    spring_delay(&mut cx, 319);
    assert!(cue(&mut cx).is_none_or(|cue| cue.target.is_none()), "steady until the last moment");
    assert!(cx.debug_bounds("drop-outline").is_some(), "the hover outline is up");
    spring_delay(&mut cx, 2);
    assert_eq!(cue(&mut cx).map(|cue| (cue.target, cue.opacity)), Some((armed.clone(), 0.0)), "first blink off");
    spring_delay(&mut cx, 70);
    assert_eq!(cue(&mut cx).map(|cue| cue.opacity), Some(1.0), "back on");
    spring_delay(&mut cx, 70);
    assert_eq!(cue(&mut cx).map(|cue| cue.opacity), Some(0.0), "second blink off");
    spring_delay(&mut cx, 70);
    assert_eq!(cue(&mut cx).map(|cue| cue.opacity), Some(1.0), "visible when it opens");
    spring_delay(&mut cx, 70);
    assert_eq!(pane.read_with(&cx, |pane, cx| pane.current_dir(cx)), root.join("alpha"), "then it springs");
    assert!(cue(&mut cx).is_none_or(|cue| cue.target.is_none()), "the cue ends with the spring");
}

#[gpui::test]
fn moving_off_an_armed_folder_stops_its_blink(cx: &mut TestAppContext) {
    let root = fixture("drop-spring-cue-move");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "full");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let pane = pane(&view, &cx);
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    let beta = cx.debug_bounds("row-beta").expect("beta row").center();
    let cue = |cx: &mut VisualTestContext| cx.update(|_, cx| cx.try_global::<crate::drag_drop::SpringCue>().cloned());
    cx.simulate_event(external_entered(alpha, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(alpha, Default::default()));
    spring_delay(&mut cx, 330);
    assert_eq!(cue(&mut cx).map(|cue| cue.opacity), Some(0.0), "mid-blink");
    cx.simulate_event(external_pending(beta, Default::default()));
    cx.run_until_parked();
    assert!(cue(&mut cx).is_none_or(|cue| cue.target.is_none()), "a new target never inherits a dimmed outline");
    spring_delay(&mut cx, 300);
    assert_eq!(pane.read_with(&cx, |pane, cx| pane.current_dir(cx)), root.to_path_buf(), "alpha's timer is stale");
    cx.simulate_event(gpui::FileDropEvent::Exited);
    cx.run_until_parked();
}

#[gpui::test]
fn a_path_segment_is_outlined_under_a_drag(cx: &mut TestAppContext) {
    let root = fixture("drop-hover-outline");
    let outside = fixture("drop-hover-outline-source");
    let (view, mut cx) = open(cx, &root.join("alpha"));
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let target = root.canonicalize().expect("real root");
    let hit = view
        .read_with(&cx, |window, _| window.path_hits.borrow().clone())
        .into_iter()
        .find(|hit| hit.path.canonicalize().ok().as_deref() == Some(target.as_path()))
        .expect("root path segment");
    cx.simulate_event(external_entered(hit.bounds.center(), outside.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(hit.bounds.center(), Default::default()));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let outline = cx.debug_bounds("drop-outline").expect("the segment is outlined");
    assert!(outline.contains(&hit.bounds.center()), "around the segment under the pointer");
    cx.simulate_event(gpui::FileDropEvent::Exited);
    cx.run_until_parked();
}

#[gpui::test]
fn a_folder_search_result_is_outlined_under_a_drag(cx: &mut TestAppContext) {
    let root = fixture("drop-hover-search-outline");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    cx.simulate_input("alpha");
    wait_for_search(&view, &mut cx);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let row = cx.debug_bounds("search-row-0").expect("alpha search row").center();
    cx.simulate_event(external_entered(row, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(row, Default::default()));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let outline = cx.debug_bounds("drop-outline").expect("the folder result is outlined");
    assert!(outline.contains(&row), "around the result under the pointer");
    cx.simulate_event(gpui::FileDropEvent::Exited);
    cx.run_until_parked();
}

#[gpui::test]
fn a_finder_drop_right_after_typing_still_lands(cx: &mut TestAppContext) {
    let root = fixture("drop-after-typing");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    // Type-to-select puts the window in keyboard modality; no plain mouse move
    // follows, as when the pointer was resting over Finder while typing.
    cx.simulate_keystrokes("b");
    cx.run_until_parked();
    cx.simulate_event(external_entered(alpha, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(alpha, Default::default()));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(cx.debug_bounds("drop-outline").is_some(), "the folder under the drag is outlined");
    cx.simulate_event(external_submit(alpha, Default::default()));
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "the drop landed");
    assert!(!root.join("notes.txt").exists(), "…as a move");
}

/// A long folder of subfolders, for drops into a scrolled listing.
fn folders_fixture(name: &str) -> TestRoot {
    let root = TestRoot::new(&format!("crow-app-{name}-"));
    for i in 0..200 {
        std::fs::create_dir_all(root.join(format!("d{i:03}"))).expect("create fixture");
    }
    root
}

/// Drop `source` at `at` as Finder would, and wait for the request to finish.
fn finder_drop(view: &Entity<CrowWindow>, cx: &mut VisualTestContext, at: gpui::Point<gpui::Pixels>, source: PathBuf) {
    cx.simulate_event(external_entered(at, source, Default::default()));
    cx.simulate_event(external_pending(at, Default::default()));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let outline = cx.debug_bounds("drop-outline").expect("the row under the pointer is outlined");
    assert!(outline.contains(&at), "the outline is drawn around the row under the pointer, got {outline:?} for {at:?}");
    cx.simulate_event(external_submit(at, Default::default()));
    settle(view, cx);
}

#[gpui::test]
fn a_drop_on_a_row_of_a_scrolled_list_lands_in_that_row(cx: &mut TestAppContext) {
    let root = folders_fixture("drop-scrolled-list");
    let outside = fixture("drop-scrolled-list-source");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    settle(&view, &mut cx);
    let folder = view.read_with(&cx, |w, cx| w.pane().read(cx).focused_folder_for_test());
    // GPUI's scroll offset is negative once scrolled down.
    folder.read_with(&cx, |f, _| f.scroll().0.borrow().base_handle.set_offset(point(px(0.), px(-24. * 50.))));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let at = cx.debug_bounds("row-d055").expect("d055 is on screen").center();
    finder_drop(&view, &mut cx, at, outside.join("notes.txt"));
    assert!(root.join("d055/notes.txt").exists(), "the file landed in the row under the pointer");
}

#[gpui::test]
fn a_drop_on_a_row_of_a_scrolled_column_lands_in_that_row(cx: &mut TestAppContext) {
    let root = folders_fixture("drop-scrolled-column");
    let outside = fixture("drop-scrolled-column-source");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Columns, cx));
    settle(&view, &mut cx);
    let folder = view.read_with(&cx, |w, cx| w.pane().read(cx).focused_folder_for_test());
    folder.read_with(&cx, |f, _| f.scroll().0.borrow().base_handle.set_offset(point(px(0.), px(-24. * 50.))));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let at = cx.debug_bounds("column-0-row-d055").expect("d055 is on screen").center();
    finder_drop(&view, &mut cx, at, outside.join("notes.txt"));
    assert!(root.join("d055/notes.txt").exists(), "the file landed in the column row under the pointer");
}

#[gpui::test]
fn a_drop_on_a_scrolled_folder_search_result_lands_in_that_result(cx: &mut TestAppContext) {
    let root = folders_fixture("drop-scrolled-search");
    let outside = fixture("drop-scrolled-search-source");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    cx.simulate_input("d");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |window, _| window.search.clone()).expect("search");
    assert!(search.read_with(&cx, |search, _| search.result_paths().len()) > 100, "a long result list");
    // Search rows are 40 px tall.
    search.read_with(&cx, |s, _| s.scroll_for_test().0.borrow().base_handle.set_offset(point(px(0.), px(-40. * 50.))));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let at = cx.debug_bounds("search-row-55").expect("result 55 is on screen").center();
    let expected = search.read_with(&cx, |search, _| search.result_paths()[55].clone());
    finder_drop(&view, &mut cx, at, outside.join("notes.txt"));
    assert!(expected.join("notes.txt").exists(), "the file landed in the result under the pointer");
}

/// Hover a native drag at `at` until the background volume reads have landed,
/// then report what the drag cursor shows.
fn drag_cursor_operation(
    cx: &mut VisualTestContext,
    at: gpui::Point<gpui::Pixels>,
    source: PathBuf,
    modifiers: gpui::Modifiers,
) -> Option<gpui::DragOperation> {
    cx.simulate_event(external_entered(at, source, modifiers));
    cx.run_until_parked();
    cx.simulate_event(external_pending(at, modifiers));
    cx.run_until_parked();
    let shown = cx.update(|window, _| window.file_drop_operation());
    cx.simulate_event(gpui::FileDropEvent::Exited);
    cx.run_until_parked();
    shown
}

#[gpui::test]
fn the_drag_cursor_shows_a_move_within_a_volume_and_a_copy_with_option(cx: &mut TestAppContext) {
    let root = fixture("drag-cursor-same-volume");
    let outside = fixture("drag-cursor-same-volume-source");
    let (_view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let alpha = cx.debug_bounds("row-alpha").expect("alpha row").center();
    let source = outside.join("notes.txt");
    assert_eq!(
        drag_cursor_operation(&mut cx, alpha, source.clone(), Default::default()),
        Some(gpui::DragOperation::Move)
    );
    let option = gpui::Modifiers { alt: true, ..Default::default() };
    assert_eq!(drag_cursor_operation(&mut cx, alpha, source, option), Some(gpui::DragOperation::Copy));
}

#[gpui::test]
fn the_drag_cursor_shows_a_copy_across_volumes(cx: &mut TestAppContext) {
    // `/dev` is its own device on macOS and holds a real folder, `fd`; nothing is dropped.
    let outside = fixture("drag-cursor-cross-volume-source");
    let (view, mut cx) = open(cx, &outside);
    set_motion(&mut cx, "off");
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.navigate(PathBuf::from("/dev"), cx));
    settle(&view, &mut cx);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let fd = cx.debug_bounds("row-fd").expect("the fd folder row").center();
    assert_eq!(
        drag_cursor_operation(&mut cx, fd, outside.join("notes.txt"), Default::default()),
        Some(gpui::DragOperation::Copy),
        "Finder shows a copy when the drop would copy"
    );
}

#[gpui::test]
fn audit_batch_one_palette_operates_on_transient_search_results(cx: &mut TestAppContext) {
    let root = fixture("audit-search-palette");
    std::fs::write(root.join("beta/search-result.txt"), "result").unwrap();
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("search-result");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("down cmd-k");
    cx.simulate_input(">copy path");
    cx.simulate_keystrokes("enter");
    let text = cx.read(|cx| crate::effects::recording(cx).and_then(|recorder| recorder.text()));
    assert_eq!(text, Some(root.join("beta/search-result.txt").display().to_string()));

    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">copy");
    cx.simulate_keystrokes("enter");
    assert_eq!(
        cx.read(|cx| cx.global::<Operations>().clipboard.as_ref().map(|clipboard| clipboard.paths.to_vec())),
        Some(vec![root.join("beta/search-result.txt")])
    );

    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">rename");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |pane, cx| pane.rename_text(cx)).as_deref(), Some("search-result.txt"));
    cx.simulate_keystrokes("cmd-a");
    cx.simulate_input("new-name.txt");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(root.join("beta/new-name.txt").is_file());
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("new-name");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("down cmd-k");
    cx.simulate_input(">move to trash");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(!root.join("beta/new-name.txt").exists());
    assert!(root.join("alpha").is_dir());
}

#[gpui::test]
fn audit_batch_one_gallery_routes_scrolled_rows_and_preview_background(cx: &mut TestAppContext) {
    let root = folders_fixture("audit-gallery-drop");
    let source = fixture("audit-gallery-source");
    let (view, mut cx) = open_sized(cx, &root, 1280., 520.);
    set_motion(&mut cx, "off");
    cx.simulate_keystrokes("cmd-4 end");
    settle(&view, &mut cx);
    let last_row = cx.debug_bounds("gallery-row-d199").expect("scrolled to the end").center();
    finder_drop(&view, &mut cx, last_row, source.join("notes.txt"));
    assert!(root.join("d199/notes.txt").exists());
    assert!(!root.join("d000/notes.txt").exists());

    let gallery = cx.debug_bounds("gallery").expect("Gallery").center();
    finder_drop(&view, &mut cx, gallery, source.join("alpha"));
    assert!(root.join("alpha/inner").is_dir(), "the preview dropped into the displayed folder");
}

#[gpui::test]
fn audit_batch_one_cancelled_spring_restores_transient_search(cx: &mut TestAppContext) {
    let root = fixture("audit-spring-search");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("alpha");
    wait_for_search(&view, &mut cx);
    let before = view.read_with(&cx, |w, _| w.search.clone()).expect("search session");
    let at = cx.debug_bounds("search-row-0").expect("alpha result").center();
    cx.simulate_event(external_entered(at, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(at, Default::default()));
    spring_delay(&mut cx, 601);
    assert!(view.read_with(&cx, |w, _| w.search.is_none()), "the sprung folder is visible");
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.current_dir(cx)), root.join("alpha"));
    cx.simulate_event(gpui::FileDropEvent::Exited);
    settle(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |w, _| w.search.clone()), Some(before));
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.current_dir(cx)), root.to_path_buf());
}

#[gpui::test]
fn audit_batch_one_recent_drop_resolves_past_section_headers(cx: &mut TestAppContext) {
    let root = fixture("audit-recent-drop");
    let source = fixture("audit-recent-source");
    let (view, mut cx) = open(cx, &root);
    write_config(
        &view,
        &mut cx,
        "sidebar.toml",
        &favorites_toml(&[&root.join("alpha")]).replace("show = false", "show = true"),
    );
    pane(&view, &cx).update(&mut cx, |p, cx| p.navigate(root.join("beta"), cx));
    settle(&view, &mut cx);
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let recent = sidebar.read_with(&cx, |sidebar, cx| sidebar.index_of_path(&root.join("beta"), cx)).expect("beta");
    let selector = format!("sidebar-{recent}");
    let at = cx.update(|window, _| window.debug_bounds(&selector)).expect("Recent row").center();
    cx.simulate_event(external_entered(at, root.join("beta"), Default::default()));
    cx.simulate_event(external_pending(at, Default::default()));
    cx.run_until_parked();
    assert_eq!(sidebar.read_with(&cx, |sidebar, _| sidebar.drop_target()), None);
    cx.simulate_event(gpui::FileDropEvent::Exited);
    finder_drop(&view, &mut cx, at, source.join("notes.txt"));
    assert!(root.join("beta/notes.txt").is_file());
    assert!(!root.join("alpha/notes.txt").exists());
}

#[gpui::test]
fn audit_batch_one_ancestor_path_segment_springs(cx: &mut TestAppContext) {
    let root = fixture("audit-ancestor-path");
    let source = fixture("audit-ancestor-source");
    let (view, mut cx) = open_sized(cx, &root.join("alpha"), 1280., 600.);
    set_motion(&mut cx, "off");
    let path = root.canonicalize().expect("real path");
    let hit = view.read_with(&cx, |w, _| {
        w.path_hits
            .borrow()
            .iter()
            .find(|hit| hit.path.canonicalize().ok().as_deref() == Some(path.as_path()))
            .cloned()
            .expect("ancestor segment")
    });
    let at = hit.bounds.center();
    cx.simulate_event(external_entered(at, source.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(at, Default::default()));
    spring_delay(&mut cx, 601);
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.current_dir(cx)), hit.path);
    cx.simulate_event(gpui::FileDropEvent::Exited);
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.current_dir(cx)), root.join("alpha"));
}

#[gpui::test]
fn audit_batch_one_virtual_tab_refuses_folder_commands(cx: &mut TestAppContext) {
    let root = fixture("audit-virtual-commands");
    let (view, mut cx) = open(cx, &root);
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        &saved_queries_toml(&[("notes", "Notes", &root.display().to_string(), None)])
            .replace("text = \"\"", "text = \"notes\""),
    );
    cx.simulate_keystrokes("cmd-t");
    view.update_in(&mut cx, |w, window, cx| {
        w.pane().update(cx, |p, cx| p.open_saved_query(crow_core::SavedQueryId::new("notes").unwrap(), window, cx));
    });
    wait_for_pane_search(&view, &mut cx);
    view.update_in(&mut cx, |w, window, cx| w.previous_tab(&PreviousTab, window, cx));
    view.update_in(&mut cx, |w, window, cx| w.next_tab(&NextTab, window, cx));
    settle(&view, &mut cx);

    for (command, expected) in [
        (palette::CommandId::Paste, "Open a folder to use this command"),
        (palette::CommandId::ReviewGitChanges, "Open a folder to review Git changes"),
    ] {
        view.update_in(&mut cx, |w, window, cx| w.run_command(command, window, cx));
        assert!(view.read_with(&cx, |w, _| w.git_review.is_none()));
        assert_eq!(
            cx.read(|cx| cx.global::<Operations>().message.as_ref().map(|(text, _)| text.to_string())).as_deref(),
            Some(expected)
        );
    }
}

#[gpui::test]
fn sidebar_projects_row_accepts_drops_and_opens_from_another_folder(cx: &mut TestAppContext) {
    let root = fixture("audit-projects-drop");
    let source = fixture("audit-projects-source");
    let repo = root.join("beta").canonicalize().unwrap();
    let output = std::process::Command::new("git").arg("-C").arg(&repo).args(["init", "-q"]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let alias = source.join("projects-alias");
    std::os::unix::fs::symlink(&root.path, &alias).unwrap();
    let (view, mut cx) = open(cx, &source);
    cx.update(|_, cx| crate::git::set_enabled_for_test(cx, true));
    let config = format!(
        "{}\n[projects]\nroot = \"{}\"\n",
        favorites_toml(&[&root.join("alpha")]).replace("show = false", "show = true"),
        alias.display()
    );
    write_config(&view, &mut cx, "sidebar.toml", &config);
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let mut project = None;
    for _ in 0..300 {
        cx.update(|_, cx| crate::git::poll(cx));
        settle(&view, &mut cx);
        project = sidebar.read_with(&cx, |sidebar, cx| sidebar.index_of_path(&repo, cx));
        if project.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let selector = format!("sidebar-{}", project.expect("Projects row"));
    let at = cx.update(|window, _| window.debug_bounds(&selector)).expect("Projects row bounds").center();
    finder_drop(&view, &mut cx, at, source.join("notes.txt"));
    assert!(repo.join("notes.txt").is_file());
    assert!(!root.join("alpha/notes.txt").exists());

    let at = cx.update(|window, _| window.debug_bounds(&selector)).expect("Projects row after drop").center();
    cx.simulate_click(at, Default::default());
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, cx| p.current_dir(cx)), repo);
}

#[gpui::test]
fn project_root_commands_are_reachable_from_menu_palette_and_project_rows(cx: &mut TestAppContext) {
    let root = fixture("project-commands");
    let repo = root.join("beta").canonicalize().unwrap();
    let output = std::process::Command::new("git").arg("-C").arg(&repo).args(["init", "-q"]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| crate::git::set_enabled_for_test(cx, true));

    // Menu bar and palette: all three are real commands with a File menu slot.
    for id in [CommandId::AddProjectRoot, CommandId::RemoveProjectRoot, CommandId::RefreshProjects] {
        let command = crate::context_menu::command(id);
        assert!(command.palette, "{id:?} is in the palette");
        let slot = command.menu.expect("in a menu");
        assert_eq!(slot.menu, crate::palette::MenuName::File, "{id:?} is in the File menu");
    }

    // Adding the current folder through the action makes a Projects root.
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">set current folder as projects root");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    let roots = cx.read(|cx| {
        let ui = cx.global::<Ui>();
        ui.sidebar.project_roots(&ui.home)
    });
    assert!(roots.contains(&root.path.canonicalize().unwrap()) || roots.contains(&root.path), "{roots:?}");

    // The row menu matches rows to roots by path, so spell the root the way the rows are.
    let config = format!(
        "{}\n[projects]\nroot = \"{}\"\n",
        favorites_toml(&[&root.join("alpha")]).replace("show = false", "show = true"),
        repo.parent().unwrap().display()
    );
    write_config(&view, &mut cx, "sidebar.toml", &config);
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    let mut project = None;
    for _ in 0..300 {
        cx.update(|_, cx| crate::git::poll(cx));
        settle(&view, &mut cx);
        project = sidebar.read_with(&cx, |sidebar, cx| sidebar.index_of_path(&repo, cx));
        if project.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let row = project.expect("Projects row");
    let at = cx.update(|window, _| window.debug_bounds(&format!("sidebar-{row}"))).expect("row").center();
    cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
    let (_, kind) = sidebar.read_with(&cx, |s, _| s.menu()).expect("a project row has a menu");
    assert_eq!(kind, crate::context_menu::SidebarMenuKind::Project);
    let slots: Vec<_> = crate::context_menu::sidebar_slots(kind).iter().flatten().map(|(id, _)| *id).collect();
    assert!(slots.contains(&CommandId::RefreshProjects) && slots.contains(&CommandId::RemoveProjectRoot));
    let ix = crate::context_menu::sidebar_slots(kind)
        .iter()
        .position(|slot| slot.is_some_and(|(id, _)| id == CommandId::RemoveProjectRoot))
        .unwrap();
    sidebar.update_in(&mut cx, |s, window, cx| s.choose_menu_item(Some(ix), window, cx));
    settle(&view, &mut cx);
    let roots = cx.read(|cx| {
        let ui = cx.global::<Ui>();
        ui.sidebar.project_roots(&ui.home)
    });
    assert!(roots.is_empty(), "Clear Projects Root on a project row clears the root: {roots:?}");
}

#[gpui::test]
fn audit_batch_one_stationary_drag_samples_do_not_invalidate_the_window(cx: &mut TestAppContext) {
    let root = fixture("audit-stationary-drag");
    let (view, mut cx) = open(cx, &root);
    set_motion(&mut cx, "off");
    let at = cx.debug_bounds("row-alpha").expect("alpha").center();
    cx.simulate_event(external_entered(at, root.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(at, Default::default()));
    cx.run_until_parked();

    // Once the volume lookup supplies the operation, the cursor is stable too.
    cx.simulate_event(external_pending(at, Default::default()));
    cx.run_until_parked();

    let invalidations = std::rc::Rc::new(std::cell::Cell::new(0));
    let _observation = cx.update(|_, cx| {
        let invalidations = invalidations.clone();
        cx.observe(&view, move |_, _| invalidations.set(invalidations.get() + 1))
    });
    for _ in 0..8 {
        cx.simulate_event(external_pending(at, Default::default()));
    }
    cx.run_until_parked();
    assert_eq!(invalidations.get(), 0, "stable pointer samples do not request another render");
    cx.simulate_event(gpui::FileDropEvent::Exited);
}

#[gpui::test]
fn audit_batch_one_saved_query_batch_rename_updates_a_hidden_gallery_listing(cx: &mut TestAppContext) {
    let root = fixture("audit-virtual-rename");
    std::fs::write(root.join("other-notes.txt"), "other").unwrap();
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-4 end");
    settle(&view, &mut cx);
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        &saved_queries_toml(&[("notes", "Notes", &root.display().to_string(), None)])
            .replace("text = \"\"", "text = \"notes\""),
    );
    view.update_in(&mut cx, |w, window, cx| {
        w.pane().update(cx, |p, cx| p.open_saved_query(crow_core::SavedQueryId::new("notes").unwrap(), window, cx));
    });
    wait_for_pane_search(&view, &mut cx);
    cx.simulate_keystrokes("down cmd-a cmd-k");
    cx.simulate_input(">rename");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| matches!(w.sheet, Some(Sheet::BatchRename(_)))));
    let add = cx.debug_bounds("batch-rule-add").expect("Add Text rule").center();
    cx.simulate_click(add, Default::default());
    cx.simulate_input(" renamed");
    pump_batch(&mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    pump_batch(&mut cx);
    assert!(root.join("notes renamed.txt").is_file());
    assert!(root.join("other-notes renamed.txt").is_file());
    assert!(pane(&view, &cx).read_with(&cx, |p, _| matches!(p.location(), crow_core::Location::SavedQuery(_))));
    // The session keeps its selection on the renamed paths.
    let session = pane(&view, &cx).read_with(&cx, |p, _| p.saved_session()).expect("the saved session");
    let selected = session.read_with(&cx, |s, _| s.selected_count());
    assert_eq!(selected, 2, "both renamed results stay selected");

    // A watcher batch on the hidden listing reaches the pane while its Gallery
    // is virtual; it must not reload a preview through the missing folder path.
    let hidden = pane(&view, &cx).read_with(&cx, |pane, _| pane.focused_folder_for_test());
    hidden.update(&mut cx, |folder, cx| {
        folder.set_cursor_ix_for_test(Some(0));
        cx.emit(crate::folder::FolderEvent::Changed);
    });
    settle(&view, &mut cx);
    assert!(pane(&view, &cx).read_with(&cx, |p, _| matches!(p.location(), crow_core::Location::SavedQuery(_))));
}

/// Spotlight answers nothing for a couple of seconds after a rename (measured
/// 2.4 s): the test script has no batch left, so every rerun reports zero hits.
fn spotlight_gap(cx: &mut VisualTestContext) {
    cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").set_spotlight_hits(vec![]));
}

fn spotlight_reports(cx: &mut VisualTestContext, paths: &[PathBuf]) {
    let hits = paths
        .iter()
        .map(|path| crow_macos::SpotlightHit { path: path.clone(), is_dir: false, modified: None, size: 0 })
        .collect();
    cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").set_spotlight_hits(vec![hits]));
}

fn sorted(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    paths
}

/// Rename the two selected results of the open destination to "<name> renamed".
fn rename_selected_results(view: &Entity<CrowWindow>, cx: &mut VisualTestContext) {
    cx.simulate_keystrokes("down cmd-a cmd-k");
    cx.simulate_input(">rename");
    cx.simulate_keystrokes("enter");
    settle(view, cx);
    assert!(view.read_with(cx, |w, _| matches!(w.sheet, Some(Sheet::BatchRename(_)))));
    let add = cx.debug_bounds("batch-rule-add").expect("Add Text rule").center();
    cx.simulate_click(add, Default::default());
    cx.simulate_input(" renamed");
    pump_batch(cx);
    cx.simulate_keystrokes("enter");
    settle(view, cx);
    pump_batch(cx);
}

#[gpui::test]
fn a_tag_destination_keeps_renamed_rows_while_spotlight_catches_up(cx: &mut TestAppContext) {
    let root = fixture("tag-rename-gap");
    std::fs::write(root.join("other-notes.txt"), "other").unwrap();
    let (view, mut cx) = open(cx, &root);
    let (notes, other) = (root.join("notes.txt"), root.join("other-notes.txt"));
    spotlight_reports(&mut cx, &[notes.clone(), other.clone()]);
    view.update_in(&mut cx, |w, window, cx| {
        w.pane().update(cx, |p, cx| p.open_tag(crow_core::TagId::new("Work"), window, cx));
    });
    wait_for_pane_search(&view, &mut cx);
    let session = pane(&view, &cx).read_with(&cx, |p, _| p.saved_session()).expect("tag session");
    assert_eq!(sorted(session.read_with(&cx, |s, _| s.result_paths())), sorted(vec![notes.clone(), other.clone()]));

    spotlight_gap(&mut cx);
    rename_selected_results(&view, &mut cx);
    let renamed = vec![root.join("notes renamed.txt"), root.join("other-notes renamed.txt")];
    assert!(renamed.iter().all(|path| path.is_file()));
    assert_eq!(
        sorted(session.read_with(&cx, |s, _| s.result_paths())),
        sorted(renamed.clone()),
        "the rerun that finds nothing keeps the renamed rows"
    );
    assert_eq!(session.read_with(&cx, |s, _| s.selected_count()), 2, "selection stays on the renamed rows");
    assert_eq!(session.read_with(&cx, |s, _| s.pinned_count_for_test()), 2);

    cx.simulate_keystrokes("cmd-z");
    settle(&view, &mut cx);
    pump_batch(&mut cx);
    assert!(notes.is_file() && other.is_file(), "undo restores the names");
    assert_eq!(
        sorted(session.read_with(&cx, |s, _| s.result_paths())),
        sorted(vec![notes.clone(), other.clone()]),
        "Undo keeps the rows under their restored names"
    );
    assert_eq!(session.read_with(&cx, |s, _| s.selected_count()), 2, "selection survives Undo");

    // Once Spotlight reports the names, the pin ends; later gaps prune normally.
    spotlight_reports(&mut cx, &[notes.clone(), other.clone()]);
    session.update(&mut cx, |s, cx| s.mark_dirty(cx));
    cx.run_until_parked();
    assert_eq!(session.read_with(&cx, |s, _| s.pinned_count_for_test()), 0, "reported rows are no longer pinned");
    assert_eq!(session.read_with(&cx, |s, _| s.result_paths().len()), 2);

    // A pin does not outlive its limit: a pinned row Spotlight never reports goes.
    cx.simulate_keystrokes("cmd-shift-z");
    settle(&view, &mut cx);
    pump_batch(&mut cx);
    assert_eq!(session.read_with(&cx, |s, _| s.pinned_count_for_test()), 2, "Redo pins the renamed rows");
    session.update(&mut cx, |s, _| s.expire_pins_for_test());
    spotlight_gap(&mut cx);
    session.update(&mut cx, |s, cx| s.mark_dirty(cx));
    cx.run_until_parked();
    assert!(session.read_with(&cx, |s, _| s.result_paths().is_empty()), "an expired pin lets the refresh prune");
}

#[gpui::test]
fn a_saved_spotlight_query_keeps_renamed_rows_after_rename_and_undo(cx: &mut TestAppContext) {
    let root = fixture("saved-rename-gap");
    std::fs::write(root.join("other-notes.txt"), "other").unwrap();
    let (view, mut cx) = open(cx, &root);
    let (notes, other) = (root.join("notes.txt"), root.join("other-notes.txt"));
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        "[[query]]\nid = \"notes\"\nname = \"Notes\"\nscope = \"this-mac\"\ntext = \"notes\"\nmatch = \"names\"\n",
    );
    spotlight_reports(&mut cx, &[notes.clone(), other.clone()]);
    view.update_in(&mut cx, |w, window, cx| {
        w.pane().update(cx, |p, cx| p.open_saved_query(crow_core::SavedQueryId::new("notes").unwrap(), window, cx));
    });
    wait_for_pane_search(&view, &mut cx);
    let session = pane(&view, &cx).read_with(&cx, |p, _| p.saved_session()).expect("saved session");
    assert_eq!(session.read_with(&cx, |s, _| s.result_paths().len()), 2);

    spotlight_gap(&mut cx);
    rename_selected_results(&view, &mut cx);
    assert_eq!(
        sorted(session.read_with(&cx, |s, _| s.result_paths())),
        sorted(vec![root.join("notes renamed.txt"), root.join("other-notes renamed.txt")])
    );
    assert_eq!(session.read_with(&cx, |s, _| s.selected_count()), 2);

    cx.simulate_keystrokes("cmd-z");
    settle(&view, &mut cx);
    pump_batch(&mut cx);
    assert_eq!(sorted(session.read_with(&cx, |s, _| s.result_paths())), sorted(vec![notes, other]));
    assert_eq!(session.read_with(&cx, |s, _| s.selected_count()), 2, "selection survives Undo");
}

#[gpui::test]
fn the_empty_state_names_the_tag_or_saved_query(cx: &mut TestAppContext) {
    let root = fixture("empty-state-names");
    let (view, mut cx) = open(cx, &root);
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        "[[query]]\nid = \"gone\"\nname = \"Gone\"\nscope = \"this-mac\"\ntext = \"nothing\"\nmatch = \"names\"\n",
    );
    spotlight_gap(&mut cx);
    view.update_in(&mut cx, |w, window, cx| {
        w.pane().update(cx, |p, cx| p.open_tag(crow_core::TagId::new("CrowFinish"), window, cx));
    });
    wait_for_pane_search(&view, &mut cx);
    let session = pane(&view, &cx).read_with(&cx, |p, _| p.saved_session()).expect("tag session");
    let message = session.read_with(&cx, |s, cx| s.empty_message_for_test(cx));
    assert_eq!(message, "No results for tag \"CrowFinish\" in This Mac");
    view.update_in(&mut cx, |w, window, cx| {
        w.pane().update(cx, |p, cx| p.open_saved_query(crow_core::SavedQueryId::new("gone").unwrap(), window, cx));
    });
    wait_for_pane_search(&view, &mut cx);
    let session = pane(&view, &cx).read_with(&cx, |p, _| p.saved_session()).expect("saved session");
    let message = session.read_with(&cx, |s, cx| s.empty_message_for_test(cx));
    assert_eq!(message, "No results for \"nothing\" in This Mac");
}

#[gpui::test]
fn audit_batch_one_saved_query_can_spring_to_the_previously_shown_folder(cx: &mut TestAppContext) {
    let root = fixture("audit-virtual-spring");
    let source = fixture("audit-virtual-spring-source");
    let (view, mut cx) = open(cx, &root.join("alpha"));
    set_motion(&mut cx, "off");
    write_config(
        &view,
        &mut cx,
        "saved-queries.toml",
        &saved_queries_toml(&[("folders", "Alpha", &root.display().to_string(), None)])
            .replace("text = \"\"", "text = \"alpha\""),
    );
    let id = crow_core::SavedQueryId::new("folders").unwrap();
    view.update_in(&mut cx, |w, window, cx| {
        w.pane().update(cx, |p, cx| p.open_saved_query(id.clone(), window, cx));
    });
    wait_for_pane_search(&view, &mut cx);
    let at = cx.debug_bounds("search-row-0").expect("alpha result").center();
    cx.simulate_event(external_entered(at, source.join("notes.txt"), Default::default()));
    cx.simulate_event(external_pending(at, Default::default()));
    spring_delay(&mut cx, 601);
    let active = pane(&view, &cx);
    assert_eq!(active.read_with(&cx, |p, _| p.location().clone()), crow_core::Location::Folder(root.join("alpha")));
    cx.simulate_event(gpui::FileDropEvent::Exited);
    settle(&view, &mut cx);
    assert_eq!(active.read_with(&cx, |p, _| p.location().clone()), crow_core::Location::SavedQuery(id));
}

#[gpui::test]
fn audit_batch_one_back_after_a_spring_selects_the_surviving_sources(cx: &mut TestAppContext) {
    let root = fixture("audit-spring-survivors");
    let (view, mut cx) = open(cx, &root);
    let pane = pane(&view, &cx);
    let target = root.join("alpha");
    let moved = root.join("notes.txt");
    let survivor = root.join("beta");
    pane.update(&mut cx, |p, cx| p.spring_enter(target.clone(), cx));
    settle(&view, &mut cx);
    std::fs::rename(&moved, target.join("notes.txt")).unwrap();
    pane.update(&mut cx, |p, cx| p.spring_commit(vec![moved.clone(), survivor.clone()], cx));
    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert_eq!(pane.read_with(&cx, |p, cx| p.selected_paths(cx)), [survivor]);

    pane.update(&mut cx, |p, cx| p.spring_enter(target, cx));
    settle(&view, &mut cx);
    pane.update(&mut cx, |p, cx| p.spring_commit(vec![moved.clone()], cx));
    cx.simulate_keystrokes("cmd-[");
    settle(&view, &mut cx);
    assert!(!pane.read_with(&cx, |p, cx| p.selected_paths(cx)).contains(&moved));
}

#[gpui::test]
fn audit_batch_one_palette_adds_the_search_result_folder_to_the_sidebar(cx: &mut TestAppContext) {
    let root = fixture("audit-search-favorite");
    let result = root.join("beta/search-folder");
    std::fs::create_dir(&result).unwrap();
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[]));
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("search-folder");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("down cmd-k");
    cx.simulate_input(">add to sidebar");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    let paths = sidebar_paths(&cx);
    assert!(paths.contains(&result), "the search result is a favorite");
    assert!(!paths.contains(&root.join("alpha")), "the hidden selection was left alone");
}

#[gpui::test]
fn an_unreadable_trash_is_not_called_empty_and_finder_empties_it(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let root = fixture("empty-trash-denied");
    let trash = root.join(".Trash");
    std::fs::create_dir_all(&trash).expect("create trash");
    std::fs::write(trash.join("secret.txt"), "a").expect("write trash");
    std::fs::set_permissions(&trash, std::fs::Permissions::from_mode(0o000)).expect("deny the trash");
    let home = root.to_path_buf();
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), |cx| {
        cx.global_mut::<Ui>().home = home;
    });
    effect_calls(&mut cx);
    cx.simulate_keystrokes("cmd-shift-backspace");
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(sheet_open(&view, &cx), "an unreadable Trash asks instead of claiming it is empty");
    assert!(cx.debug_bounds("sheet-full-disk-access").is_some(), "the sheet offers Full Disk Access");
    let message = cx.read(|cx| cx.global::<Operations>().message.clone());
    assert!(!message.is_some_and(|(text, _)| text.contains("already empty")), "never claims empty");

    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(!sheet_open(&view, &cx));
    assert!(
        effect_calls(&mut cx).iter().any(|call| matches!(call, crate::effects::Call::FinderEmptyTrash)),
        "Finder does the emptying"
    );
    let message = cx.read(|cx| cx.global::<Operations>().message.clone());
    assert!(
        message.as_ref().is_some_and(|(text, error)| !error && text == "Emptied the Trash with Finder."),
        "{message:?}"
    );
    let logged = cx.read(|cx| cx.global::<Operations>().log.last().map(|entry| entry.record.label.clone()));
    assert_eq!(logged.as_deref(), Some("Emptied the Trash with Finder."), "Activity keeps the outcome");

    // A refused Automation prompt is an error, not silence.
    cx.update(|_, cx| crate::effects::recording(cx).unwrap().set_finder_trash_error(Some("not allowed".into())));
    cx.simulate_keystrokes("cmd-shift-backspace");
    settle(&view, &mut cx);
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    cx.run_until_parked();
    let message = cx.read(|cx| cx.global::<Operations>().message.clone());
    assert!(
        message.as_ref().is_some_and(|(text, error)| *error && text.contains("Finder could not empty the Trash")),
        "{message:?}"
    );
    let _ = std::fs::set_permissions(&trash, std::fs::Permissions::from_mode(0o755));
}

#[gpui::test]
fn empty_trash_shows_in_activity_while_running_and_after(cx: &mut TestAppContext) {
    let root = fixture("empty-trash-activity");
    let trash = root.join("test-trash");
    std::fs::create_dir(&trash).unwrap();
    std::fs::write(trash.join("item"), "disposable fixture").unwrap();
    let (view, mut cx) = open(cx, &root);
    // The engine slot is claimed while Empty Trash runs; hold it to look.
    cx.update(|_, cx| cx.global_mut::<Operations>().maintenance = Some(crate::operations::Maintenance::EmptyTrash));
    view.update(&mut cx, |this, cx| {
        this.info.update(cx, |info, cx| {
            info.set_visible(true, cx);
            info.set_tab(crate::info_pane::InfoTab::Activity, cx);
        });
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("activity-empty-trash").is_some(), "the running Empty Trash has an Activity row");
    cx.update(|_, cx| cx.global_mut::<Operations>().maintenance = None);
    view.update_in(&mut cx, |this, window, cx| {
        this.sheet = Some(Sheet::ConfirmEmptyTrash {
            folders: vec![trash.clone()],
            finder: false,
            focus: cx.focus_handle(),
            buttons: vec![cx.focus_handle(), cx.focus_handle()],
        });
        this.confirm_sheet(window, cx);
    });
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(cx.debug_bounds("activity-empty-trash").is_none(), "the running row goes when it finishes");
    let logged = cx.read(|cx| cx.global::<Operations>().log.last().map(|entry| entry.record.label.clone()));
    assert_eq!(logged.as_deref(), Some("Emptied the Trash: 1 item."), "the outcome is in the history");
}

#[gpui::test]
fn an_unreadable_folder_shows_a_lock_state_in_every_view(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let root = fixture("unreadable-folder");
    let locked = root.join("locked");
    std::fs::create_dir(&locked).expect("create folder");
    std::fs::write(locked.join("inside.txt"), "x").expect("write file");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("deny the folder");
    let (view, mut cx) = open(cx, &root);
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.navigate(locked.clone(), cx));
    for mode in [ViewMode::List, ViewMode::Columns, ViewMode::Icons, ViewMode::Gallery] {
        pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(mode, cx));
        // The listing fails on a background thread; wait for the lock state, not a fixed time.
        for _ in 0..400 {
            cx.run_until_parked();
            if cx.debug_bounds("folder-unreadable").is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(cx.debug_bounds("folder-unreadable").is_some(), "{mode:?} shows the lock state");
        assert!(cx.debug_bounds("folder-retry").is_some(), "{mode:?} offers Retry");
        assert!(
            cx.debug_bounds("folder-full-disk-access").is_none(),
            "{mode:?}: plain EACCES is not a Full Disk Access problem"
        );
    }

    // Retry lists the folder once it is readable again.
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("allow the folder");
    pane(&view, &cx).update(&mut cx, |pane, cx| {
        let folder = pane.focused_folder_for_test();
        folder.update(cx, |folder, cx| folder.reload(cx));
    });
    settle(&view, &mut cx);
    cx.run_until_parked();
    assert!(cx.debug_bounds("folder-unreadable").is_none(), "a successful reload clears the state");
}

#[gpui::test]
fn an_eperm_folder_offers_full_disk_access(cx: &mut TestAppContext) {
    let root = fixture("unreadable-eperm");
    let (view, mut cx) = open(cx, &root);
    for mode in [ViewMode::List, ViewMode::Columns, ViewMode::Icons, ViewMode::Gallery] {
        pane(&view, &cx).update(&mut cx, |pane, cx| {
            pane.set_mode(mode, cx);
            let folder = pane.focused_folder_for_test();
            folder.update(cx, |folder, cx| {
                folder.set_error_for_test(crate::folder::FolderErrorKind::PermissionDenied { tcc_likely: true }, cx)
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("folder-full-disk-access").is_some(), "{mode:?} offers Full Disk Access on EPERM");
        assert!(cx.debug_bounds("folder-retry").is_some(), "{mode:?} offers Retry");
    }
}

#[gpui::test]
fn a_config_error_and_the_right_pane_fit_a_640_px_window(cx: &mut TestAppContext) {
    let root = fixture("narrow-error-and-tabs");
    let bounds = Bounds::new(point(px(0.), px(0.)), size(px(640.), px(500.)));
    let options = WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() };
    let (view, mut cx) = open_with_before(cx, &root, options, |cx| {
        crate::git::set_enabled_for_test(cx, true);
        let config = &cx.global::<Ui>().config_dir;
        std::fs::write(config.join("settings.toml"), "show_preview = true\n").expect("write settings");
        std::fs::write(
            config.join("views.toml"),
            "[defaults]\nsort = \"a-very-long-invalid-sort-name-that-fills-the-bar\"\n",
        )
        .expect("write a broken views.toml");
        ui::reload_config(cx);
    });
    pane(&view, &cx).update(&mut cx, |pane, cx| pane.set_mode(ViewMode::Gallery, cx));
    settle(&view, &mut cx);
    cx.run_until_parked();
    let window = cx.update(|window, _| window.bounds());
    for id in ["bar-error", "bar-error-open", "info-tab-preview", "info-tab-info", "info-tab-git-diff"] {
        let item = cx.debug_bounds(id).unwrap_or_else(|| panic!("{id} is on screen"));
        assert!(item.right() <= window.size.width + px(0.5), "{id} {item:?} stays inside the {window:?} window");
        assert!(item.left() >= px(0.), "{id} {item:?} starts inside the window");
    }
    // Open stays the pill's last item, still wide enough to click.
    let pill = cx.debug_bounds("bar-error").expect("pill");
    let open = cx.debug_bounds("bar-error-open").expect("Open");
    assert!(open.right() <= pill.right() + px(0.5) && open.size.width >= px(30.), "{open:?} inside {pill:?}");
}

#[gpui::test]
fn the_save_search_form_is_labelled_for_assistive_tech(cx: &mut TestAppContext) {
    let root = fixture("save-search-a11y");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    cx.simulate_input("notes");
    view.update_in(&mut cx, |w, window, cx| w.save_search(&SaveSearch, window, cx));
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| matches!(w.sheet, Some(Sheet::SavedQuery(_)))), "the form is open");
    let elements = cx.update(|window, _| window.debug_interactive_elements().expect("recorded").to_vec());
    let form = elements
        .iter()
        .find(|element| element.selector.as_deref() == Some("saved-query-form"))
        .expect("the form is an interactive element");
    assert_eq!(form.role, Some(Role::Dialog));
    assert_eq!(form.label.as_deref(), Some("Save Search"));
    for element in &elements {
        let selector = element.selector.as_deref().unwrap_or_default();
        if selector.starts_with("saved-") || selector.starts_with("sheet-") {
            assert!(element.role.is_some(), "{selector} has a role");
            assert!(element.label.as_deref().is_some_and(|label| !label.is_empty()), "{selector} has a label");
        }
    }
    assert!(elements.iter().any(|element| element.role == Some(Role::CheckBox)), "the form has check boxes");
}

#[gpui::test]
fn clicking_inside_a_selection_and_emptying_it_keep_the_cursor_model_in_step(cx: &mut TestAppContext) {
    let root = fixture("selection-cursor-sync");
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(root.join(name), name).unwrap();
    }
    let (view, mut cx) = open(cx, &root);
    settle(&view, &mut cx);
    let folder = pane(&view, &cx).read_with(&cx, |pane, _| pane.focused_folder_for_test());
    let index = |cx: &mut VisualTestContext, name: &str| {
        folder
            .read_with(cx, |folder, _| folder.entries().iter().position(|entry| entry.path == root.join(name)))
            .expect("row")
    };
    let (a, b, c) = (index(&mut cx, "a.txt"), index(&mut cx, "b.txt"), index(&mut cx, "c.txt"));

    // A plain click on a selected row moves the model's cursor with the row.
    cx.update(|_, cx| {
        folder.update(cx, |folder, cx| {
            folder.select_only(a, cx);
            folder.toggle(b, cx);
            folder.click(a, cx);
        })
    });
    assert_eq!(folder.read_with(&cx, |f, _| f.selection_cursor().map(Path::to_path_buf)), Some(root.join("a.txt")));
    assert_eq!(folder.read_with(&cx, |f, _| f.selected_paths().len()), 2, "the selection is kept for dragging");

    // A marquee that ends on nothing leaves no stale anchor for Shift-click.
    cx.update(|_, cx| {
        folder.update(cx, |folder, cx| folder.set_selection_paths(Vec::new(), None, (0, 0), cx));
    });
    assert_eq!(folder.read_with(&cx, |f, _| f.selection_cursor().map(Path::to_path_buf)), None);
    cx.update(|_, cx| folder.update(cx, |folder, cx| folder.extend_to(c, cx)));
    assert_eq!(
        folder.read_with(&cx, |f, _| f.selected_paths()),
        vec![root.join("c.txt")],
        "Shift-click after an emptied selection selects just that row"
    );
}

/// The sheet's button the keyboard has reached, by selector, among the ones named.
fn focused_sheet_button(
    view: &Entity<CrowWindow>,
    cx: &mut VisualTestContext,
    ids: &[&'static str],
) -> Option<&'static str> {
    let buttons = view.read_with(cx, |w, _| {
        w.sheet.as_ref().and_then(|sheet| sheet.buttons().map(<[gpui::FocusHandle]>::to_vec)).unwrap_or_default()
    });
    cx.update(|window, _| buttons.iter().position(|button| button.is_focused(window)).map(|index| ids[index]))
}

#[gpui::test]
fn confirmation_sheets_are_reachable_and_answered_from_the_keyboard(cx: &mut TestAppContext) {
    let root = fixture("sheet-keyboard");
    let (view, mut cx) = open(cx, &root);

    // Delete: Tab reaches Cancel, then Delete; Return answers the focused one.
    let doomed = root.join("notes.txt");
    view.update_in(&mut cx, |w, window, cx| {
        w.run_request(Request::DeletePermanently { paths: Arc::from([doomed.clone()]) }, window, cx)
    });
    settle(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    assert_eq!(focused_sheet_button(&view, &mut cx, &["sheet-cancel", "sheet-confirm"]), Some("sheet-cancel"));
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(!sheet_open(&view, &cx), "Return on Cancel cancels");
    assert!(doomed.exists(), "nothing was deleted");

    view.update_in(&mut cx, |w, window, cx| {
        w.run_request(Request::DeletePermanently { paths: Arc::from([doomed.clone()]) }, window, cx)
    });
    settle(&view, &mut cx);
    cx.simulate_keystrokes("tab tab");
    settle(&view, &mut cx);
    assert_eq!(focused_sheet_button(&view, &mut cx, &["sheet-cancel", "sheet-confirm"]), Some("sheet-confirm"));
    cx.simulate_keystrokes("shift-tab");
    settle(&view, &mut cx);
    assert_eq!(focused_sheet_button(&view, &mut cx, &["sheet-cancel", "sheet-confirm"]), Some("sheet-cancel"));
    cx.simulate_keystrokes("space");
    settle(&view, &mut cx);
    assert!(!sheet_open(&view, &cx), "Space presses the focused button");
    assert!(doomed.exists());

    // Empty Trash and Stop have the same two-stop ring.
    view.update_in(&mut cx, |w, window, cx| {
        let buttons = vec![cx.focus_handle(), cx.focus_handle()];
        w.sheet = Some(Sheet::ConfirmEmptyTrash {
            folders: vec![root.join("nowhere")],
            finder: false,
            focus: cx.focus_handle(),
            buttons,
        });
        window.focus(w.sheet.as_ref().unwrap().focus(), cx);
        cx.notify();
    });
    settle(&view, &mut cx);
    cx.simulate_keystrokes("tab tab");
    settle(&view, &mut cx);
    assert_eq!(focused_sheet_button(&view, &mut cx, &["sheet-cancel", "sheet-confirm"]), Some("sheet-confirm"));
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    assert_eq!(
        focused_sheet_button(&view, &mut cx, &["sheet-cancel", "sheet-confirm"]),
        Some("sheet-cancel"),
        "the ring wraps"
    );
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(!sheet_open(&view, &cx));

    view.update_in(&mut cx, |w, window, cx| w.ask_to_stop(crate::operations::StopIntent::Close, window, cx));
    settle(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    assert_eq!(focused_sheet_button(&view, &mut cx, &["sheet-cancel", "sheet-confirm"]), Some("sheet-cancel"));
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(!sheet_open(&view, &cx), "Keep Running closes the question");
}

#[gpui::test]
fn the_tag_picker_buttons_are_reachable_by_keyboard(cx: &mut TestAppContext) {
    let root = fixture("tag-picker-keyboard");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<Ui>().tags.set_pinned(vec!["Work".into()]));
    view.update_in(&mut cx, |w, window, cx| w.open_tag_picker(window, cx));
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("tags-clear").is_some(), "the picker is open");
    let buttons = view.read_with(&cx, |w, _| w.tag_picker.as_ref().map(|picker| picker.buttons.clone())).unwrap();
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    assert!(cx.update(|window, _| buttons[0].is_focused(window)), "Tab reaches Clear first");
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    assert!(cx.update(|window, _| buttons[1].is_focused(window)), "then Cancel");
    cx.simulate_keystrokes("shift-tab shift-tab");
    settle(&view, &mut cx);
    assert!(cx.update(|window, _| buttons[2].is_focused(window)), "Shift-Tab wraps to Done");
    cx.simulate_keystrokes("shift-tab");
    cx.simulate_keystrokes("shift-tab");
    settle(&view, &mut cx);
    assert!(cx.update(|window, _| buttons[0].is_focused(window)));
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |w, _| w.tag_picker.is_none()), "Return on Clear clears and closes");

    // A picker never opens over another sheet.
    view.update_in(&mut cx, |w, window, cx| {
        w.run_request(Request::DeletePermanently { paths: Arc::from([root.join("notes.txt")]) }, window, cx);
        w.open_tag_picker(window, cx);
    });
    assert!(view.read_with(&cx, |w, _| w.tag_picker.is_none()), "the open sheet keeps the keys");
    cx.simulate_keystrokes("escape");
}

#[gpui::test]
fn the_save_search_sheet_fits_a_640_by_500_window(cx: &mut TestAppContext) {
    let root = fixture("save-search-narrow");
    let (view, mut cx) = open_sized(cx, &root, 640., 500.);
    cx.simulate_keystrokes("cmd-f");
    settle(&view, &mut cx);
    cx.simulate_input("notes");
    view.update_in(&mut cx, |w, window, cx| w.save_search(&SaveSearch, window, cx));
    settle(&view, &mut cx);
    let window = cx.update(|window, _| window.bounds());
    let panel = cx.debug_bounds("sheet-panel").expect("the sheet");
    assert!(
        panel.left() >= px(0.) && panel.right() <= window.size.width && panel.bottom() <= window.size.height,
        "{panel:?} stays inside {window:?}"
    );
}

#[gpui::test]
fn search_results_keep_the_selection_cursor_and_shift_arrows_in_step(cx: &mut TestAppContext) {
    let root = fixture("search-selection-parity");
    for name in ["needle-a.txt", "needle-b.txt", "needle-c.txt"] {
        std::fs::write(root.join(name), "needle\n").unwrap();
    }
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("needle");
    wait_for_search(&view, &mut cx);
    let search = view.read_with(&cx, |w, _| w.search.clone()).expect("search");
    cx.simulate_keystrokes("tab down");
    assert_eq!(search.read_with(&cx, |s, _| s.selected_count()), 1);

    // Shift-Down and Shift-Up extend and shrink the range from the anchor (row 1).
    cx.simulate_keystrokes("shift-down");
    assert_eq!(search.read_with(&cx, |s, _| s.selected_count()), 2, "Shift-Down extends");
    cx.simulate_keystrokes("shift-up");
    assert_eq!(search.read_with(&cx, |s, _| s.selected_count()), 1, "Shift-Up takes one back");
    cx.simulate_keystrokes("shift-up");
    assert_eq!(search.read_with(&cx, |s, _| s.selected_count()), 2, "and extends upward past the anchor");

    // A plain press inside the selection keeps all of it for a drag, and the
    // cursor lands on the pressed row.
    let paths = search.read_with(&cx, |s, _| s.result_paths());
    let first = cx.debug_bounds("search-row-0").expect("row 0").center();
    cx.simulate_mouse_down(first, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.simulate_mouse_up(first, gpui::MouseButton::Left, gpui::Modifiers::default());
    assert_eq!(search.read_with(&cx, |s, _| s.selected_count()), 2, "the selection survives a press inside it");
    assert_eq!(search.read_with(&cx, |s, _| s.selected_entry().map(|(path, _)| path)), Some(paths[0].clone()));

    // Cmd-click adds a row; the active row is the one the model names.
    let third = cx.debug_bounds("search-row-2").expect("row 2").center();
    let cmd = gpui::Modifiers { platform: true, ..Default::default() };
    cx.simulate_mouse_down(third, gpui::MouseButton::Left, cmd);
    cx.simulate_mouse_up(third, gpui::MouseButton::Left, cmd);
    assert_eq!(search.read_with(&cx, |s, _| s.selected_count()), 3);
    assert_eq!(
        search.read_with(&cx, |s, _| s.selected_entry().map(|(path, _)| path)),
        Some(paths[2].clone()),
        "Return and Quick Look now act on the row just added"
    );
    // And removing a row moves the active row to the model's cursor, not a stale index.
    cx.simulate_mouse_down(third, gpui::MouseButton::Left, cmd);
    cx.simulate_mouse_up(third, gpui::MouseButton::Left, cmd);
    assert_eq!(search.read_with(&cx, |s, _| s.selected_count()), 2);
    let active = search.read_with(&cx, |s, _| s.selected_entry().map(|(path, _)| path)).expect("an active row");
    assert!(search.read_with(&cx, |s, _| s.result_paths()).contains(&active));
}

#[gpui::test]
fn a_closed_palette_fades_out_in_full_and_is_gone_at_once_in_off(cx: &mut TestAppContext) {
    for (mode, lingers) in [
        (crow_core::motion::Effective::Full, true),
        (crow_core::motion::Effective::Low, true),
        (crow_core::motion::Effective::Off, false),
    ] {
        let root = fixture("palette-exit");
        let (view, mut cx) = open(cx, &root);
        cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = mode);
        cx.simulate_keystrokes("cmd-k");
        settle(&view, &mut cx);
        assert!(cx.debug_bounds("sheet-panel").is_some(), "{mode:?}: open");
        cx.simulate_keystrokes("escape");
        // The state is closed at once, whatever is still drawn.
        assert!(view.read_with(&cx, |w, _| w.palette.is_none()), "{mode:?}: closed");
        assert_eq!(
            cx.debug_bounds("sheet-panel").is_some(),
            lingers,
            "{mode:?}: its last picture lingers only with motion"
        );
        // Esc again neither reopens nor double-closes.
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(&cx, |w, _| w.palette.is_none()), "{mode:?}: still closed");
        // After the fade the picture is dropped.
        step_motion(&view, &mut cx, crow_core::motion::ms::SHEET_OUT + 40);
        assert!(cx.debug_bounds("sheet-panel").is_none(), "{mode:?}: gone after the fade");
        assert!(view.read_with(&cx, |w, _| w.exits.palette.is_none()), "{mode:?}: the holder is dropped");
    }
}

#[gpui::test]
fn the_palette_highlight_glides_only_in_full(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    for (mode, glides) in [(Effective::Full, true), (Effective::Low, false), (Effective::Off, false)] {
        let root = fixture("palette-glide");
        let (view, mut cx) = open(cx, &root);
        cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = mode);
        cx.simulate_keystrokes("cmd-k");
        settle(&view, &mut cx);
        assert_eq!(cx.debug_bounds("palette-glide").is_some(), glides, "{mode:?}: a gliding fill");
        let first = cx.debug_bounds("palette-row-0").expect("the first row");
        if glides {
            let fill = cx.debug_bounds("palette-glide").unwrap();
            assert_eq!(fill.size.height, first.size.height, "{mode:?}: the fill is as tall as its row");
        }
        // Moving the cursor moves the logical cursor at once; the fill only follows.
        cx.simulate_keystrokes("down");
        assert_eq!(view.read_with(&cx, |w, _| w.palette.as_ref().map(|p| p.cursor)), Some(1), "{mode:?}");
    }
}

#[test]
fn the_right_column_slide_looks() {
    use crow_core::motion::Effective::{Full, Low};
    let at = |mode, opening, t| super::slide_look(mode, opening, t);
    let open_start = at(Full, true, 0.0);
    assert_eq!((open_start.width, open_start.opacity), (0.0, 0.0));
    let open_end = at(Full, true, 1.0);
    assert_eq!((open_end.width, open_end.opacity), (1.0, 1.0));
    assert_eq!(at(Full, true, 0.5).opacity, 0.0, "content fades in after half the slide");
    let closing = at(Full, false, 0.5);
    assert_eq!((closing.width, closing.opacity), (0.5, 0.0), "content is gone by the half way point");
    assert_eq!(at(Full, false, 1.0).width, 0.0);
    // Low never changes the width gradually.
    for t in [0.0, 0.3, 0.9] {
        assert_eq!(at(Low, true, t).width, 1.0, "opening: the list gives way at once");
        assert_eq!(at(Low, false, t).width, 0.0, "closing: the list takes the room at once");
        assert!(at(Low, false, t).overlay && !at(Low, true, t).overlay);
    }
    assert_eq!(at(Low, true, 0.25).opacity, 0.25);
}

#[gpui::test]
fn toggling_the_right_column_slides_in_full_and_is_instant_in_off(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    for (mode, slides) in [(Effective::Full, true), (Effective::Low, true), (Effective::Off, false)] {
        let root = fixture("column-slide");
        let (view, mut cx) = open(cx, &root);
        cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = mode);
        settle(&view, &mut cx);
        let was_visible = view.read_with(&cx, |w, cx| w.info.read(cx).visible());
        cx.simulate_keystrokes("cmd-shift-p");
        let now_visible = view.read_with(&cx, |w, cx| w.info.read(cx).visible());
        assert_ne!(was_visible, now_visible, "{mode:?}: the toggle takes effect at once");
        assert_eq!(
            view.read_with(&cx, |w, _| w.pane_slide.is_some()),
            slides,
            "{mode:?}: a slide starts only with motion"
        );
        if !now_visible && slides {
            assert!(cx.debug_bounds("preview").is_some(), "{mode:?}: the hiding column is still drawn");
        }
        finish_motion(&view, &mut cx);
        assert!(view.read_with(&cx, |w, _| w.pane_slide.is_none()), "{mode:?}: the slide ends");
        assert_eq!(cx.debug_bounds("preview").is_some(), now_visible, "{mode:?}: the end state");
    }
}

#[gpui::test]
fn a_favorites_group_collapses_by_click_and_by_key_and_remembers_it(cx: &mut TestAppContext) {
    let root = fixture("sidebar-group-collapse");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&root.join("alpha"), &root.join("beta")]));
    cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = crow_core::motion::Effective::Off);
    assert_eq!(sidebar_paths(&cx), [root.join("alpha"), root.join("beta")]);

    click_selector(&mut cx, "sidebar-header-favorites-group-0");
    settle(&view, &mut cx);
    assert!(sidebar_paths(&cx).is_empty(), "the group's favorites are hidden");
    assert!(
        sidebar_looks(&view, &mut cx).iter().any(|look| look.spoken == "Favorites section, collapsed"),
        "…and its title says so"
    );
    let saved =
        std::fs::read_to_string(cx.update(|_, cx| cx.global::<crate::ui::Ui>().config_dir.join("sidebar.toml")))
            .expect("sidebar.toml");
    assert!(saved.contains("collapsed = true"), "{saved}");

    // The title is a cursor stop: Return on it expands the group again.
    if !sidebar_focused(&view, &mut cx) {
        cx.simulate_keystrokes("tab");
    }
    let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
    sidebar.update(&mut cx, |sidebar, cx| sidebar.set_cursor_for_test(0, cx));
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [root.join("alpha"), root.join("beta")]);

    cx.simulate_keystrokes("left");
    settle(&view, &mut cx);
    assert!(sidebar_paths(&cx).is_empty(), "Left on the open title collapses it");
}

#[gpui::test]
fn a_collapsing_sidebar_section_leaves_fading_rows_only_in_full(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    for (mode, ghost) in [(Effective::Full, true), (Effective::Low, false), (Effective::Off, false)] {
        let root = fixture("sidebar-section-motion");
        let (view, mut cx) = open(cx, &root);
        write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[]).replace("show = false", "show = true"));
        cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = mode);
        cx.simulate_keystrokes("tab");
        let sidebar = view.read_with(&cx, |w, _| w.sidebar.clone());
        let recent = sidebar
            .read_with(&cx, |sidebar, cx| sidebar.index_of_section_for_test("recent", cx))
            .expect("Recent heading");
        sidebar.update(&mut cx, |sidebar, cx| sidebar.set_cursor_for_test(recent, cx));
        cx.simulate_keystrokes("left");
        assert_eq!(
            cx.debug_bounds("sidebar-section-ghost").is_some(),
            ghost,
            "{mode:?}: the collapsed rows' last picture"
        );
        assert!(
            sidebar_looks(&view, &mut cx).iter().any(|look| look.spoken.contains("Recent section, collapsed")),
            "{mode:?}: the logical state changes at once"
        );
        step_motion(&view, &mut cx, crow_core::motion::ms::SECTION + 40);
        assert!(cx.debug_bounds("sidebar-section-ghost").is_none(), "{mode:?}: gone after the motion");
    }
}

#[gpui::test]
fn window_tabs_grow_in_and_shrink_away_only_with_motion(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    for (mode, moves) in [(Effective::Full, true), (Effective::Low, false), (Effective::Off, false)] {
        let root = fixture("tab-motion");
        let (view, mut cx) = open(cx, &root);
        cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = mode);
        cx.simulate_keystrokes("cmd-t");
        let (first, second) = (cx.debug_bounds("tab-0").expect("tab 0"), cx.debug_bounds("tab-1").expect("tab 1"));
        if moves {
            assert!(second.size.width < first.size.width, "{mode:?}: the new tab starts narrow: {second:?} {first:?}");
        } else {
            assert_eq!(second.size.width, first.size.width, "{mode:?}: equal tabs at once");
        }
        finish_motion(&view, &mut cx);
        let (first, second) = (cx.debug_bounds("tab-0").expect("tab 0"), cx.debug_bounds("tab-1").expect("tab 1"));
        assert_eq!(second.size.width, first.size.width, "{mode:?}: equal tabs after the motion");
        // A third tab, then close the active one: a ghost keeps its place while it shrinks.
        cx.simulate_keystrokes("cmd-t");
        finish_motion(&view, &mut cx);
        cx.simulate_keystrokes("cmd-w");
        let ghosts = usize::from(cx.debug_bounds("tab-ghost").is_some());
        assert_eq!(ghosts, usize::from(moves), "{mode:?}: the closing tab's picture");
        assert_eq!(view.read_with(&cx, |w, _| w.tabs.len()), 2, "{mode:?}: closed at once");
        finish_motion(&view, &mut cx);
        assert!(cx.debug_bounds("tab-ghost").is_none(), "{mode:?}: ghost gone");
    }
}

#[gpui::test]
fn the_view_switcher_fill_glides_only_in_full(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    for (mode, glides) in [(Effective::Full, true), (Effective::Low, false), (Effective::Off, false)] {
        let root = fixture("view-glide");
        let (view, mut cx) = open(cx, &root);
        cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = mode);
        view.update(&mut cx, |_, cx| cx.notify());
        settle(&view, &mut cx);
        assert_eq!(cx.debug_bounds("view-glide").is_some(), glides, "{mode:?}");
        cx.simulate_keystrokes("cmd-1");
        settle(&view, &mut cx);
        let icons = cx.debug_bounds("view-icons").expect("icons button");
        if glides {
            let fill = cx.debug_bounds("view-glide").expect("fill");
            assert_eq!(fill.size, icons.size, "{mode:?}: the fill is a button's size");
        }
    }
}

#[gpui::test]
fn narrow_search_band_keeps_regex_and_match_controls_clear_of_save_and_done(cx: &mut TestAppContext) {
    let root = fixture("narrow-search-band");
    let (view, mut cx) = open_sized(cx, &root, 640., 540.);
    cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = crow_core::motion::Effective::Off);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("/notes/");
    settle(&view, &mut cx);

    let query = cx.debug_bounds("search-query").expect("editable query");
    assert!(query.size.width >= px(70.), "query has room to show text: {query:?}");

    let toolbar = cx.debug_bounds("toolbar").expect("toolbar");
    let field = cx.debug_bounds("search-field").expect("query field");
    let regex = cx.debug_bounds("search-regex").expect("regex badge");
    let contents = cx.debug_bounds("search-match-contents").expect("Contents control");
    let save = cx.debug_bounds("search-save").expect("Save control");
    let done = cx.debug_bounds("search-done").expect("Done control");

    assert!(field.right() <= save.left() && save.right() <= done.left());
    assert!(regex.right() <= field.right());
    assert!(
        contents.bottom() <= save.top() || contents.top() >= save.bottom() || contents.right() <= save.left(),
        "Contents {contents:?} overlaps Save {save:?}"
    );
    for bounds in [field, query, regex, contents, save, done] {
        assert!(bounds.left() >= toolbar.left() && bounds.right() <= toolbar.right());
        assert!(bounds.top() >= toolbar.top() && bounds.bottom() <= toolbar.bottom());
    }

    cx.simulate_click(contents.center(), gpui::Modifiers::none());
    cx.simulate_keystrokes("escape");
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |view, _| view.search.is_none()));
}

#[gpui::test]
fn the_search_band_widens_across_the_toolbar_in_full_only(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    let mut finals = Vec::new();
    for (mode, widens) in [(Effective::Full, true), (Effective::Low, false), (Effective::Off, false)] {
        let root = fixture("band-motion");
        let (view, mut cx) = open(cx, &root);
        cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = mode);
        cx.simulate_keystrokes("cmd-f");
        let started = cx.debug_bounds("search-field").expect("the field is there from the first frame").size.width;
        // Typing works at once, mid-motion.
        cx.simulate_input("ab");
        assert_eq!(
            view.read_with(&cx, |w, cx| w.search.as_ref().map(|s| s.read(cx).query_text(cx))),
            Some("ab".to_owned()),
            "{mode:?}: the first letters are not lost"
        );
        finish_motion(&view, &mut cx);
        let full = cx.debug_bounds("search-field").expect("the field").size.width;
        finals.push(full);
        assert_eq!(started < full, widens, "{mode:?}: widens while opening ({started:?} -> {full:?})");
        if widens {
            // It starts at the toolbar field's width and grows; it never begins wider or overshoots.
            assert!(started <= px(260.), "{mode:?}: starts near the toolbar field's 240 px ({started:?})");
        }
    }
    assert!(finals.windows(2).all(|w| w[0] == w[1]), "every mode ends on the same band: {finals:?}");
}

/// The band's last animated frame is the settled layout, so nothing jumps when the
/// motion ends (the field once stopped 20 px short and the buttons were 5 px off).
#[gpui::test]
fn the_search_band_ends_its_motion_without_a_jump(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    for width in [900., 1280.] {
        let root = fixture("band-jump");
        let (view, mut cx) = open_sized(cx, &root, width, 700.);
        cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = Effective::Full);
        cx.simulate_keystrokes("cmd-f");
        let ids = ["search-field", "search-save", "search-done", "search-match-all"];
        let sample = |cx: &mut VisualTestContext| -> Vec<(f32, f32)> {
            ids.iter()
                .map(|id| {
                    let b = cx.debug_bounds(id).unwrap_or_else(|| panic!("{id} at {width}"));
                    (f32::from(b.origin.x), f32::from(b.size.width))
                })
                .collect()
        };
        // Just inside the motion's last frame.
        step_motion(&view, &mut cx, crow_core::motion::ms::SEARCH_BAND - 4);
        let last = sample(&mut cx);
        step_motion(&view, &mut cx, 20);
        let settled = sample(&mut cx);
        for ((id, last), settled) in ids.iter().zip(&last).zip(&settled) {
            assert!(
                (last.0 - settled.0).abs() < 1.0 && (last.1 - settled.1).abs() < 1.0,
                "{id} at {width}: last frame {last:?} vs settled {settled:?}"
            );
        }
    }
}

#[gpui::test]
fn the_filter_row_opens_and_closes_its_height_in_full_only(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    for (mode, moves) in [(Effective::Full, true), (Effective::Low, false), (Effective::Off, false)] {
        let root = fixture("filter-motion");
        let (view, mut cx) = open(cx, &root);
        cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = mode);
        cx.simulate_keystrokes("/");
        let field = cx.debug_bounds("filter-field").expect("the field exists from the first frame");
        cx.simulate_input("al");
        assert_eq!(
            pane(&view, &cx).read_with(&cx, |pane, cx| pane.filter_query(cx)),
            Some("al".to_owned()),
            "{mode:?}: typed letters land during the motion"
        );
        finish_motion(&view, &mut cx);
        let settled = cx.debug_bounds("filter-field").expect("the field").size.height;
        assert_eq!(field.size.height, settled, "{mode:?}: the field itself keeps its size; the row's wrapper moves");
        cx.simulate_keystrokes("escape");
        assert_eq!(
            cx.debug_bounds("filter-ghost").is_some(),
            moves,
            "{mode:?}: the closing row's picture lingers only in Full"
        );
        assert!(pane(&view, &cx).read_with(&cx, |pane, _| !pane.is_filtering()), "{mode:?}: closed at once");
        finish_motion(&view, &mut cx);
        assert!(cx.debug_bounds("filter-ghost").is_none(), "{mode:?}: ghost gone");
    }
}

#[gpui::test]
fn a_sort_the_user_asks_for_glides_visible_rows_only_in_full(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    for (mode, captured) in [(Effective::Full, true), (Effective::Low, false), (Effective::Off, false)] {
        let root = fixture("sort-glide");
        std::fs::write(root.join("big.bin"), vec![0u8; 5000]).expect("create fixture");
        let (view, mut cx) = open(cx, &root);
        cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = mode);
        settle(&view, &mut cx);
        view.update(&mut cx, |_, cx| cx.notify());
        cx.run_until_parked();
        pane(&view, &cx)
            .update(&mut cx, |p, cx| p.set_sort(crow_fs::Sort::default().toggled(crow_fs::SortKey::Size), cx));
        let origin = pane(&view, &cx).read_with(&cx, |p, _| p.view_motion_origin(&root.join("notes.txt")));
        assert_eq!(origin.is_some(), captured, "{mode:?}: rows are captured from where they were");
        settle(&view, &mut cx);
        assert_eq!(names(&view, &cx), ["alpha", "beta", "big.bin", "notes.txt"], "{mode:?}: sorted at once");
    }
}

#[gpui::test]
fn showing_hidden_files_crossfades_the_list_unless_motion_is_off(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    for (mode, fades) in [(Effective::Full, true), (Effective::Low, true), (Effective::Off, false)] {
        let root = fixture("hidden-fade");
        std::fs::write(root.join(".secret"), "x").expect("create fixture");
        let (view, mut cx) = open(cx, &root);
        cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = mode);
        let shown_before = names(&view, &cx).contains(&".secret".to_owned());
        cx.simulate_keystrokes("cmd-shift-.");
        view.update(&mut cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(pane(&view, &cx).read_with(&cx, |p, _| p.list_fading()), fades, "{mode:?}");
        finish_motion(&view, &mut cx);
        settle(&view, &mut cx);
        assert!(pane(&view, &cx).read_with(&cx, |p, _| !p.list_fading()), "{mode:?}: the fade ends");
        assert_eq!(
            names(&view, &cx).contains(&".secret".to_owned()),
            !shown_before,
            "{mode:?}: the toggle took effect"
        );
    }
}

fn keys_toml(view: &Entity<CrowWindow>, cx: &mut VisualTestContext, body: &str) {
    write_config(view, cx, "keys.toml", body);
}

#[gpui::test]
fn keys_toml_moves_a_command_to_a_new_key_live(cx: &mut TestAppContext) {
    use crate::actions::ViewAsColumns;
    use crate::keys::{KeyScope, text};
    let root = fixture("keys-rebind");
    let (view, mut cx) = open(cx, &root);
    let mode = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.mode());
    keys_toml(&view, &mut cx, "[finder]\nview-as-columns = [\"shift-cmd-9\"]\n");
    cx.simulate_keystrokes("cmd-3");
    assert_ne!(mode(&cx), ViewMode::Columns, "the old key stopped working");
    cx.simulate_keystrokes("cmd-shift-9");
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::Columns, "the new key fires the command");
    let shown = cx.update(|_, cx| text(&ViewAsColumns, KeyScope::Window, cx).map(|s| s.to_string()));
    assert_eq!(shown.as_deref(), Some("⇧⌘9"), "hints follow the rebind");
    // Deleting the override restores the default.
    cx.simulate_keystrokes("cmd-2");
    keys_toml(&view, &mut cx, "");
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    assert_eq!(mode(&cx), ViewMode::Columns, "defaults are back");
}

#[gpui::test]
fn keys_toml_keeps_copy_in_list_and_search_results(cx: &mut TestAppContext) {
    let root = fixture("keys-copy-context");
    let (view, mut cx) = open(cx, &root);
    keys_toml(&view, &mut cx, "[finder]\ncopy = [\"cmd-shift-c\"]\n");
    let clipboard =
        |cx: &VisualTestContext| cx.read(|cx| cx.global::<Operations>().clipboard.as_ref().map(|c| c.paths.to_vec()));

    cx.simulate_keystrokes("cmd-c");
    assert_eq!(clipboard(&cx), None);
    cx.simulate_keystrokes("cmd-shift-c");
    assert_eq!(clipboard(&cx), Some(vec![root.join("alpha")]));

    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("notes");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("tab cmd-c");
    assert_eq!(clipboard(&cx), Some(vec![root.join("alpha")]));
    cx.simulate_keystrokes("cmd-shift-c");
    assert_eq!(clipboard(&cx), Some(vec![root.join("notes.txt")]));
}

#[gpui::test]
fn override_conflicts_include_the_search_results_context(cx: &mut TestAppContext) {
    let root = fixture("keys-search-conflict");
    let (view, mut cx) = open(cx, &root);
    keys_toml(&view, &mut cx, "[finder]\ncopy = [\"cmd-shift-c\"]\n");
    let conflicts =
        cx.read(|cx| crate::keymap::conflicts(crow_core::KeymapLayer::Finder, CommandId::Copy, "cmd-r", cx));
    assert!(conflicts.iter().any(|conflict| conflict.command == Some(CommandId::SearchReveal)), "{conflicts:?}");
}

#[gpui::test]
fn keys_toml_can_unbind_a_command(cx: &mut TestAppContext) {
    let root = fixture("keys-unbind");
    let (view, mut cx) = open(cx, &root);
    keys_toml(&view, &mut cx, "[finder]\nview-as-columns = []\n");
    cx.simulate_keystrokes("cmd-3");
    settle(&view, &mut cx);
    assert_ne!(pane(&view, &cx).read_with(&cx, |p, _| p.mode()), ViewMode::Columns);
}

#[gpui::test]
fn keys_toml_errors_reach_the_status_line_and_keep_the_last_good_keys(cx: &mut TestAppContext) {
    let root = fixture("keys-error");
    let (view, mut cx) = open(cx, &root);
    keys_toml(&view, &mut cx, "[finder]\nview-as-columns = [\"cmd-9\"]\n");
    keys_toml(&view, &mut cx, "[finder]\nview-as-columns = [\"cmd-banana\"]\n");
    let error = cx.read(|cx| cx.global::<Ui>().file_error("keys.toml").map(|e| e.to_string()));
    assert!(error.as_deref().is_some_and(|e| e.contains("unknown key")), "{error:?}");
    cx.simulate_keystrokes("cmd-9");
    settle(&view, &mut cx);
    assert_eq!(pane(&view, &cx).read_with(&cx, |p, _| p.mode()), ViewMode::Columns, "last good keys stay");
    keys_toml(&view, &mut cx, "[finder]\nnot-a-command = [\"cmd-8\"]\n");
    let error = cx.read(|cx| cx.global::<Ui>().file_error("keys.toml").map(|e| e.to_string()));
    assert!(error.as_deref().is_some_and(|e| e.contains("unknown command")), "{error:?}");
}

#[gpui::test]
fn keys_toml_first_launch_writes_the_documented_default(cx: &mut TestAppContext) {
    let root = fixture("keys-default");
    let (_view, cx) = open(cx, &root);
    let text = std::fs::read_to_string(config_dir(&cx).join("keys.toml")).expect("keys.toml exists");
    assert!(text.contains("# Crow keyboard shortcuts"));
}

#[gpui::test]
fn vim_sequences_can_be_rebound(cx: &mut TestAppContext) {
    let root = fixture("keys-vim");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "settings.toml", "keymap = \"vim\"\n");
    keys_toml(&view, &mut cx, "[vim]\nrename = [\"c r\"]\n");
    let renaming = |cx: &VisualTestContext| pane(&view, cx).read_with(cx, |p, _| p.is_renaming());
    cx.simulate_keystrokes("j");
    cx.simulate_keystrokes("c w");
    assert!(!renaming(&cx), "the old sequence is gone");
    cx.simulate_keystrokes("c r");
    assert!(renaming(&cx), "the new sequence renames");
}

#[gpui::test]
fn a_moved_window_key_is_still_nulled_in_a_sheet(cx: &mut TestAppContext) {
    cx.update(|cx| {
        crate::ui::init_for_tests(cx);
        let mut overrides = std::collections::BTreeMap::new();
        overrides.insert("empty-trash".to_owned(), vec!["cmd-shift-9".to_owned()]);
        let (bindings, problems) =
            crate::keymap::apply_layer(crate::actions::finder_keymap(), crow_core::KeymapLayer::Finder, &overrides, cx);
        assert!(problems.is_empty(), "{problems:?}");
        let sheet = [gpui::KeyContext::parse("Crow").unwrap(), gpui::KeyContext::parse("Sheet").unwrap()];
        let nulls_new_key = bindings.iter().any(|b| {
            b.action().partial_eq(&gpui::NoAction {})
                && b.predicate().is_some_and(|p| p.eval(&sheet))
                && b.keystrokes().iter().any(|k| k.key() == "9")
        });
        assert!(nulls_new_key, "the sheet swallows the new key");
    });
}

/// The cursor row's name in the focused folder.
fn cursor_name(view: &Entity<CrowWindow>, cx: &VisualTestContext) -> Option<String> {
    pane(view, cx).read_with(cx, |p, cx| p.cursor_name_in(0, cx))
}

/// Alpha, beta, f1..f6, notes.txt: nine rows with the cursor on alpha.
fn extend_fixture(name: &str) -> TestRoot {
    let root = fixture(name);
    for n in 1..=6 {
        std::fs::write(root.join(format!("f{n}")), "").expect("create fixture");
    }
    root
}

#[gpui::test]
fn shift_option_down_extends_from_the_cursor_through_the_last_row_in_every_view(cx: &mut TestAppContext) {
    for (mode, keys) in [
        (ViewMode::List, "cmd-2"),
        (ViewMode::Icons, "cmd-1"),
        (ViewMode::Gallery, "cmd-4"),
        (ViewMode::Columns, "cmd-3"),
    ] {
        let root = extend_fixture("extend-last");
        let (view, mut cx) = open(cx, &root);
        // Three selected: f1..f3, the anchor f1 and the cursor f3.
        cx.simulate_keystrokes("down down shift-down shift-down");
        assert_eq!(selected_names(&view, &cx), ["f1", "f2", "f3"], "{mode:?}");
        cx.simulate_keystrokes(keys);
        settle(&view, &mut cx);
        assert_eq!(selected_names(&view, &cx), ["f1", "f2", "f3"], "{mode:?}: the view keeps the selection");
        cx.simulate_keystrokes("alt-shift-down");
        assert_eq!(
            selected_names(&view, &cx),
            ["f1", "f2", "f3", "f4", "f5", "f6", "notes.txt"],
            "{mode:?}: through the last row, the three stay selected"
        );
        assert_eq!(cursor_name(&view, &cx).as_deref(), Some("notes.txt"), "{mode:?}");
        // The anchor stayed on f1: Shift-Up shrinks the range from the far end. (The icon
        // grid's Shift-Up moves a whole tile row instead.)
        if mode != ViewMode::Icons {
            cx.simulate_keystrokes("shift-up");
            assert_eq!(selected_names(&view, &cx), ["f1", "f2", "f3", "f4", "f5", "f6"], "{mode:?}");
        }
    }
}

#[gpui::test]
fn shift_option_up_extends_from_the_cursor_through_the_first_row_in_every_view(cx: &mut TestAppContext) {
    for (mode, keys) in [
        (ViewMode::List, "cmd-2"),
        (ViewMode::Icons, "cmd-1"),
        (ViewMode::Gallery, "cmd-4"),
        (ViewMode::Columns, "cmd-3"),
    ] {
        let root = extend_fixture("extend-first");
        let (view, mut cx) = open(cx, &root);
        cx.simulate_keystrokes("down down shift-down shift-down");
        assert_eq!(selected_names(&view, &cx), ["f1", "f2", "f3"], "{mode:?}");
        cx.simulate_keystrokes(keys);
        settle(&view, &mut cx);
        cx.simulate_keystrokes("alt-shift-up");
        assert_eq!(
            selected_names(&view, &cx),
            ["alpha", "beta", "f1", "f2", "f3"],
            "{mode:?}: from the first row through the cursor, the three stay selected"
        );
        assert_eq!(cursor_name(&view, &cx).as_deref(), Some("alpha"), "{mode:?}");
        if mode != ViewMode::Icons {
            // The anchor stayed on f1, so one Shift-Down from alpha pivots on it.
            cx.simulate_keystrokes("shift-down");
            assert_eq!(selected_names(&view, &cx), ["beta", "f1"], "{mode:?}");
        }
    }
}

#[gpui::test]
fn shift_option_arrows_with_the_cursor_in_the_middle_keep_everything_selected(cx: &mut TestAppContext) {
    let root = extend_fixture("extend-middle");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down down down cmd-a");
    assert_eq!(selected_names(&view, &cx).len(), 9);
    assert_eq!(cursor_name(&view, &cx).as_deref(), Some("f2"), "select-all keeps the cursor in the middle");
    cx.simulate_keystrokes("alt-shift-down");
    assert_eq!(selected_names(&view, &cx).len(), 9, "nothing is dropped");
    assert_eq!(cursor_name(&view, &cx).as_deref(), Some("notes.txt"));
    cx.simulate_keystrokes("up up up cmd-a alt-shift-up");
    assert_eq!(selected_names(&view, &cx).len(), 9);
    assert_eq!(cursor_name(&view, &cx).as_deref(), Some("alpha"));

    // A lone selection in the middle: the run from the cursor to the end.
    cx.simulate_keystrokes("down down down");
    assert_eq!(selected_names(&view, &cx), ["f2"]);
    cx.simulate_keystrokes("alt-shift-down");
    assert_eq!(selected_names(&view, &cx), ["f2", "f3", "f4", "f5", "f6", "notes.txt"]);
    cx.simulate_keystrokes("alt-shift-up");
    assert_eq!(selected_names(&view, &cx).len(), 9, "then the same from the new cursor row up");
}

#[gpui::test]
fn shift_option_arrows_work_with_the_vim_layer_on_and_are_menu_and_palette_commands(cx: &mut TestAppContext) {
    use crate::palette::{COMMANDS, CommandId};
    let root = extend_fixture("extend-vim");
    let (view, mut cx) = open(cx, &root);
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("j j");
    assert_eq!(cursor_name(&view, &cx).as_deref(), Some("f1"));
    cx.simulate_keystrokes("alt-shift-down");
    assert_eq!(selected_names(&view, &cx), ["f1", "f2", "f3", "f4", "f5", "f6", "notes.txt"]);
    cx.simulate_keystrokes("alt-shift-up");
    assert_eq!(selected_names(&view, &cx).len(), 9);
    for id in [CommandId::ExtendSelectionToStart, CommandId::ExtendSelectionToEnd] {
        let command = COMMANDS.iter().find(|command| command.id == id).expect("registered");
        assert!(command.palette && command.menu.is_some(), "{id:?} is in the palette and the Edit menu");
        assert_eq!(CommandId::from_key(id.key()), Some(id), "{id:?} is rebindable by its key");
    }
    assert!(action_available(&crate::actions::ExtendToLast, &mut cx), "list: the menu item is live");
    cx.simulate_keystrokes("tab");
    assert!(!action_available(&crate::actions::ExtendToLast, &mut cx), "sidebar: it is not");
}

#[gpui::test]
fn the_palette_runs_extend_selection_to_end(cx: &mut TestAppContext) {
    let root = extend_fixture("extend-palette");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("down down");
    cx.simulate_keystrokes("cmd-k");
    settle_palette(&view, &mut cx);
    cx.simulate_input(">extend selection to end");
    settle_palette(&view, &mut cx);
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert_eq!(selected_names(&view, &cx), ["f1", "f2", "f3", "f4", "f5", "f6", "notes.txt"]);
}

#[gpui::test]
fn shift_option_arrows_extend_search_results(cx: &mut TestAppContext) {
    let root = fixture("extend-results");
    for n in 1..=6 {
        std::fs::write(root.join(format!("xf{n}")), "").expect("create fixture");
    }
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-f");
    cx.simulate_input("xf");
    wait_for_search(&view, &mut cx);
    cx.simulate_keystrokes("tab");
    let selected = |view: &Entity<CrowWindow>, cx: &VisualTestContext| {
        view.read_with(cx, |w, cx| w.search.as_ref().map(|s| s.read(cx).selected_count()))
    };
    cx.simulate_keystrokes("down down");
    assert_eq!(selected(&view, &cx), Some(1));
    cx.simulate_keystrokes("alt-shift-down");
    assert_eq!(selected(&view, &cx), Some(4), "from the cursor (third of six) through the last");
    cx.simulate_keystrokes("alt-shift-up");
    assert_eq!(selected(&view, &cx), Some(6), "the four stay, and the first two join");
}

#[gpui::test]
fn a_sidebar_heading_slides_its_title_over_when_the_chevron_shows_on_hover(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    let root = fixture("heading-hover");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = Effective::Off);
    view.update(&mut cx, |_, cx| cx.notify());
    settle(&view, &mut cx);
    let header = cx.debug_bounds("sidebar-header-favorites-group-0").expect("heading");
    let rest = cx.debug_bounds("sidebar-heading-favorites-group-0").expect("title box");
    let (sidebar_row, row_height) = (cx.debug_bounds("sidebar-0"), header.size.height);
    cx.simulate_mouse_move(point(px(900.), px(400.)), None, gpui::Modifiers::none());
    settle(&view, &mut cx);
    assert_eq!(cx.debug_bounds("sidebar-heading-favorites-group-0"), Some(rest), "at rest the title is where it was");
    cx.simulate_mouse_move(header.center(), None, gpui::Modifiers::none());
    settle(&view, &mut cx);
    let hovered = cx.debug_bounds("sidebar-heading-favorites-group-0").expect("title box");
    assert_eq!(hovered.left(), rest.left(), "the box keeps its place; its content moves right");
    assert!(hovered.size.width > rest.size.width, "the room for the chevron opens inside it");
    assert_eq!(cx.debug_bounds("sidebar-header-favorites-group-0").unwrap().size.height, row_height, "no height jump");
    assert_eq!(cx.debug_bounds("sidebar-0"), sidebar_row, "the rows below do not move");
    assert!(cx.debug_bounds("sidebar-chevron-favorites-group-0").is_some());
    cx.simulate_mouse_move(point(px(900.), px(400.)), None, gpui::Modifiers::none());
    settle(&view, &mut cx);
    assert_eq!(cx.debug_bounds("sidebar-heading-favorites-group-0"), Some(rest), "leaving puts it back");
}

#[gpui::test]
fn a_long_sidebar_heading_stays_inside_its_header_in_every_style(cx: &mut TestAppContext) {
    let root = fixture("long-sidebar-heading");
    let (view, mut cx) = open_sized(cx, &root, 640., 540.);
    write_config(
        &view,
        &mut cx,
        "sidebar.toml",
        "[[group]]\nname = \"A long group title with the same length as a deep Projects root\"\nitems = [{ path = \"/tmp\" }]\n",
    );
    for style in ["ledger", "cards", "accordion", "floating-panel", "pills"] {
        write_config(&view, &mut cx, "settings.toml", &format!("sidebar_style = \"{style}\"\nmotion = \"off\"\n"));
        settle(&view, &mut cx);
        let header = cx.debug_bounds("sidebar-header-favorites-group-0").expect("heading row");
        let lead = cx.debug_bounds("sidebar-heading-favorites-group-0").expect("heading content");
        assert!(lead.right() <= header.right() - px(8.), "{style}: {lead:?} exceeds {header:?}");
        cx.simulate_mouse_move(header.center(), None, gpui::Modifiers::none());
        settle(&view, &mut cx);
        let hovered = cx.debug_bounds("sidebar-heading-favorites-group-0").expect("hovered heading content");
        assert!(hovered.right() <= header.right() - px(8.), "{style} on hover: {hovered:?} exceeds {header:?}");
        assert_eq!(cx.debug_bounds("sidebar-header-favorites-group-0"), Some(header));
    }
}

#[gpui::test]
fn the_title_reveals_a_draggable_folder_icon_on_hover(cx: &mut TestAppContext) {
    use crow_core::motion::Effective;
    let root = fixture("title-proxy");
    let (view, mut cx) = open(cx, &root);
    cx.update(|_, cx| cx.global_mut::<crate::ui::Ui>().feedback.mode = Effective::Off);
    view.update(&mut cx, |_, cx| cx.notify());
    settle(&view, &mut cx);
    let content = cx.debug_bounds("title-content").expect("title");
    assert!(cx.debug_bounds("title-proxy-icon").is_none(), "no icon until the pointer is on the name");
    cx.simulate_mouse_move(content.center(), None, gpui::Modifiers::none());
    settle(&view, &mut cx);
    let icon = cx.debug_bounds("title-proxy-icon").expect("the folder icon slides in");
    let content = cx.debug_bounds("title-content").expect("title");
    assert!(icon.left() >= content.left() - px(1.), "it sits at the name's left edge: {icon:?} {content:?}");
    cx.simulate_mouse_move(point(px(900.), px(500.)), None, gpui::Modifiers::none());
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("title-proxy-icon").is_none(), "gone again when the pointer leaves");
}

#[gpui::test]
fn group_cards_are_one_of_the_sidebar_styles_and_draw_a_body_per_expanded_group(cx: &mut TestAppContext) {
    let root = fixture("group-cards");
    let (view, mut cx) = open(cx, &root);
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("sidebar-card-0").is_none(), "the default style, Ledger, has no cards");
    write_config(&view, &mut cx, "sidebar.toml", "[[group]]\nname = \"One\"\nitems = [{ path = \"/tmp\" }]\n");
    write_config(&view, &mut cx, "settings.toml", "sidebar_style = \"cards\"\n");
    view.update(&mut cx, |_, cx| cx.notify());
    settle(&view, &mut cx);
    view.update(&mut cx, |_, cx| cx.notify());
    settle(&view, &mut cx);
    let card = cx.debug_bounds("sidebar-card-0").expect("the group's body is drawn");
    let header = cx.debug_bounds("sidebar-header-favorites-group-0").expect("heading");
    assert!(card.top() >= header.bottom() - px(1.), "the body starts under the heading strip: {card:?} {header:?}");
    let row = cx.debug_bounds("sidebar-1").expect("first row");
    assert!(card.contains(&row.center()), "the rows sit inside the card");
}

#[gpui::test]
fn the_shelf_is_opt_in_and_shows_only_with_files_or_a_drag(cx: &mut TestAppContext) {
    let root = fixture("shelf-visible");
    let (view, mut cx) = open(cx, &root);
    settle(&view, &mut cx);
    cx.update(|_, cx| {
        crate::ui::edit_shelf(cx, |shelf| {
            shelf.add([(root.join("notes.txt"), false)]);
        })
    });
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("shelf").is_none(), "off by default, even holding files");
    write_config(&view, &mut cx, "sidebar.toml", "[shelf]\nshow = true\n");
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("shelf").is_some(), "on and holding a file");
    assert!(cx.debug_bounds("shelf-item-0").is_some());
    cx.update(|_, cx| crate::ui::edit_shelf(cx, |shelf| shelf.clear()));
    settle(&view, &mut cx);
    assert!(cx.debug_bounds("shelf").is_none(), "empty and nothing being dragged");
}

#[gpui::test]
fn add_to_shelf_takes_the_selection_and_the_shelf_is_saved_in_the_state_folder(cx: &mut TestAppContext) {
    let root = fixture("shelf-add");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", "[shelf]\nshow = true\n");
    cx.simulate_keystrokes("down down down");
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">add to shelf");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    cx.run_until_parked();
    let (items, file) = cx.read(|cx| {
        let ui = cx.global::<Ui>();
        (ui.shelf.paths(), ui.state_dir.join("shelf.json"))
    });
    assert_eq!(items, vec![root.join("notes.txt")], "the selected file is on the shelf");
    assert_eq!(crow_core::Shelf::load(&file).paths(), items, "and saved, so it survives a restart");
}

#[gpui::test]
fn moving_the_shelf_here_moves_files_off_it_and_copying_keeps_them(cx: &mut TestAppContext) {
    let root = fixture("shelf-move");
    std::fs::write(root.join("beta/b.txt"), "b").expect("fixture");
    std::fs::write(root.join("beta/c.txt"), "c").expect("fixture");
    let (view, mut cx) = open(cx, &root);
    settle(&view, &mut cx);
    cx.update(|_, cx| {
        crate::ui::edit_shelf(cx, |shelf| {
            shelf.add([(root.join("beta/b.txt"), false), (root.join("beta/c.txt"), false)]);
        })
    });
    view.update(&mut cx, |view, cx| {
        let pane = view.pane().clone();
        pane.update(cx, |pane, cx| pane.navigate(root.join("alpha"), cx));
    });
    settle(&view, &mut cx);
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">copy shelf here");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(root.join("alpha/b.txt").exists() && root.join("beta/b.txt").exists(), "copied: both places have it");
    assert_eq!(cx.read(|cx| cx.global::<Ui>().shelf.len()), 2, "copied files stay on the shelf");
    std::fs::remove_file(root.join("alpha/b.txt")).expect("reset");
    std::fs::remove_file(root.join("alpha/c.txt")).expect("reset");
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">move shelf here");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(root.join("alpha/b.txt").exists() && !root.join("beta/b.txt").exists(), "moved");
    assert!(cx.read(|cx| cx.global::<Ui>().shelf.is_empty()), "moved files leave the shelf");
}

#[gpui::test]
fn dropping_files_on_the_shelf_adds_them_and_clear_shelf_empties_it(cx: &mut TestAppContext) {
    let root = fixture("shelf-drop");
    let (view, mut cx) = open(cx, &root);
    settle(&view, &mut cx);
    let paths = vec![root.join("notes.txt"), root.join("alpha")];
    view.update_in(&mut cx, |view, window, cx| view.drop_onto_shelf(paths, window, cx));
    settle(&view, &mut cx);
    cx.run_until_parked();
    let items = cx.read(|cx| cx.global::<Ui>().shelf.items().to_vec());
    assert_eq!(items.len(), 2);
    assert!(!items[0].is_dir && items[1].is_dir, "folders are remembered as folders");
    cx.simulate_keystrokes("cmd-k");
    cx.simulate_input(">clear shelf");
    cx.simulate_keystrokes("enter");
    settle(&view, &mut cx);
    assert!(cx.read(|cx| cx.global::<Ui>().shelf.is_empty()));
}

#[gpui::test]
fn layered_icon_packs_try_each_pack_in_order_and_fall_back_to_native(cx: &mut TestAppContext) {
    const GLYPH: &str =
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M4 4h16v16H4z"/></svg>"#;
    let root = fixture("icon-packs-layered");
    std::fs::create_dir(root.join("src")).expect("fixture");
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"x\"\n").expect("fixture");
    let (view, mut cx) = open_with_before(cx, &root, Default::default(), |cx| {
        let config = cx.global::<Ui>().config_dir.clone();
        let home = cx.global::<Ui>().home.clone();
        for (id, map) in [
            ("first", "[folder_name]\n\"src\" = { icon = \"g.svg\" }\n"),
            ("second", "[file_name]\n\"Cargo.toml\" = { icon = \"g.svg\" }\n"),
        ] {
            let pack = config.join(format!("icon-packs/{id}"));
            std::fs::create_dir_all(&pack).expect("pack dir");
            std::fs::write(pack.join("pack.toml"), format!("api = 1\nname = \"{id}\"\n{map}")).expect("pack");
            std::fs::write(pack.join("g.svg"), GLYPH).expect("glyph");
        }
        std::fs::write(config.join("settings.toml"), "icon_pack = [\"first\", \"second\"]\n").expect("settings");
        crate::ui::reload_config(cx);
        let snapshot = crate::icon_packs::load_catalog(&config, &home).expect("catalog");
        cx.global_mut::<crate::icon_packs::IconPacks>().install_for_tests(snapshot);
    });
    settle(&view, &mut cx);
    assert_eq!(cx.read(|cx| cx.global::<Ui>().settings.icon_pack.clone()), "first,second");
    let snapshot = cx.read(|cx| cx.global::<crate::icon_packs::IconPacks>().snapshot());
    let resolves = |source: &str, path: &Path, is_dir: bool| snapshot.resolve(source, path, is_dir, false).is_some();
    assert!(resolves("first,second", &root.join("src"), true), "src comes from the first pack");
    assert!(resolves("first,second", &root.join("Cargo.toml"), false), "Cargo.toml falls through to the second");
    assert!(!resolves("first", &root.join("Cargo.toml"), false), "the first pack alone has no icon for it");
    assert!(resolves("missing,second", &root.join("Cargo.toml"), false), "a pack that is not installed is skipped");
    assert!(!resolves("native,first", &root.join("src"), true), "native ends the list");
    let names = cx.read(|cx| cx.global::<crate::icon_packs::IconPacks>().display_name("first,second"));
    assert_eq!(names, "first + second");
}

#[gpui::test]
fn a_png_glyph_loads_as_a_full_color_image_and_a_bad_one_rejects_the_pack(cx: &mut TestAppContext) {
    let root = fixture("icon-pack-png");
    let (_view, cx) = open(cx, &root);
    let (config, home) = cx.read(|cx| (cx.global::<Ui>().config_dir.clone(), cx.global::<Ui>().home.clone()));
    let mut png = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
    png.extend_from_slice(&[0, 0, 0, 13]);
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&32u32.to_be_bytes());
    png.extend_from_slice(&32u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    let pack = config.join("icon-packs/pics");
    std::fs::create_dir_all(&pack).expect("pack dir");
    std::fs::write(pack.join("pack.toml"), "api = 1\nname = \"Pics\"\n[extension]\ntxt = { icon = \"a.png\" }\n")
        .expect("pack");
    std::fs::write(pack.join("a.png"), &png).expect("glyph");
    let snapshot = crate::icon_packs::load_catalog(&config, &home).expect("a PNG glyph is accepted");
    let icon = snapshot.resolve("pics", &root.join("notes.txt"), false, false).expect("txt resolves");
    assert!(icon.image.is_some(), "a PNG glyph is drawn as an image, not tinted");
    std::fs::write(pack.join("a.png"), "not a png").expect("glyph");
    let error = crate::icon_packs::load_catalog(&config, &home).err().expect("a fake PNG rejects the pack");
    assert!(error.to_string().contains("a.png"), "{error}");
}

#[gpui::test]
fn a_tag_destination_may_own_focus(cx: &mut TestAppContext) {
    // Found by `fuzz_smoke` once a key binding shifted its seeds: Tab into the sidebar, Option-Down to
    // the Tags group, Right opens the pinned tag, whose results own focus in the center.
    use crate::fuzz::Step;
    let tree = fuzz_tree("fuzz-tag-focus", 40);
    let found = replay(
        cx,
        &tree,
        40,
        crate::script![Step::Keys("tab".into()), Step::Keys("alt-down".into()), Step::Keys("right".into())],
    );
    assert!(found.is_empty(), "{found:?}");
}

#[gpui::test]
fn no_overlay_opens_over_another(cx: &mut TestAppContext) {
    let root = fixture("overlay-exclusion");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    settle(&view, &mut cx);
    view.update_in(&mut cx, |this, window, cx| {
        crate::git::set_enabled_for_test(cx, true);
        this.open_git_review(root.to_path_buf(), window, cx);
        assert!(this.overlay_open());
        // Each opener refuses while the review is up.
        this.edit_path(&crate::actions::EditPath, window, cx);
        assert!(this.path_edit.is_none(), "Edit Path stays closed behind the review");
        this.open_tag_picker(window, cx);
        assert!(this.tag_picker.is_none());
        this.choose_list_columns(&crate::actions::ChooseListColumns, window, cx);
        assert!(this.column_picker.is_none());
    });
    cx.simulate_keystrokes("escape");
    view.update_in(&mut cx, |this, window, cx| {
        assert!(!this.overlay_open());
        this.open_tag_picker(window, cx);
        assert!(this.tag_picker.is_some() && this.overlay_open());
        this.open_git_review(root.to_path_buf(), window, cx);
        assert!(this.git_review.is_none(), "a review does not open over the tag picker");
        this.edit_path(&crate::actions::EditPath, window, cx);
        assert!(this.path_edit.is_none(), "Edit Path stays closed behind the tag picker");
        this.open_picker(Vec::new(), window, cx);
        assert!(this.picker.is_none(), "a late theme list does not open over another overlay");
    });
}

#[gpui::test]
fn a_size_calculated_once_is_visible_to_every_view(cx: &mut TestAppContext) {
    // Gallery, Preview and Info read `visible_size`; with sizes Off it must still
    // answer for a folder View > Calculate Folder Sizes measured, and only for it.
    let root = fixture("manual-size-everywhere");
    let (_view, mut cx) = open(cx, &root);
    cx.update(|_, cx| crate::folder_sizes::init_for_tests(cx, std::sync::Arc::new(FixedSizer)));
    let (alpha, beta) = (root.join("alpha"), root.join("beta"));
    cx.update(|_, cx| {
        assert_eq!(cx.global::<crate::ui::Ui>().settings.folder_sizes, crow_core::FolderSizesMode::Off);
        assert!(crate::folder_sizes::visible_size(&alpha, cx).is_none());
        let service = cx.global::<crate::folder_sizes::SizeService>().0.clone();
        service.update(cx, |service, cx| {
            service.measure_once(std::slice::from_ref(&alpha), cx);
            service.measure_now(cx);
        });
        assert!(crate::folder_sizes::visible_size(&alpha, cx).is_some(), "the calculated folder shows its size");
        assert!(crate::folder_sizes::visible_size(&beta, cx).is_none(), "others stay unmeasured");
    });
}

#[gpui::test]
fn a_context_menu_that_cannot_open_leaves_no_menu_state(cx: &mut TestAppContext) {
    let root = fixture("menu-refused");
    let (view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "row-notes.txt");
    cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").refuse_context_menu(true));
    let at = row_center(&mut cx, "row-notes.txt");
    right_click(&mut cx, at);
    cx.run_until_parked();
    assert!(pane(&view, &cx).read_with(&cx, |pane, _| pane.context_menu().is_none()), "no menu is open");
    cx.update(|_, cx| crate::effects::recording(cx).expect("recording effects").refuse_context_menu(false));
}

#[gpui::test]
fn the_git_review_groups_its_scope_tabs(cx: &mut TestAppContext) {
    // The debug recorder lists only elements with handlers, so the tab list's role is
    // read from the source; this pins that the group exists around both tabs.
    let root = fixture("git-review-tablist");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    settle(&view, &mut cx);
    view.update_in(&mut cx, |this, window, cx| {
        crate::git::set_enabled_for_test(cx, true);
        this.open_git_review(root.to_path_buf(), window, cx);
    });
    settle(&view, &mut cx);
    let group = cx.debug_bounds("git-review-scopes").expect("the tab group is drawn");
    for tab in ["git-review-scope-0", "git-review-scope-1"] {
        let bounds = cx.debug_bounds(tab).expect("a scope tab");
        assert!(group.contains(&bounds.center()), "{tab} sits in the group");
    }
}

#[gpui::test]
fn turning_git_off_under_the_review_returns_focus_to_the_listing(cx: &mut TestAppContext) {
    let root = fixture("git-review-focus");
    let (view, mut cx) = open_sized(cx, &root, 1280., 800.);
    settle(&view, &mut cx);
    view.update_in(&mut cx, |this, window, cx| {
        crate::git::set_enabled_for_test(cx, true);
        this.open_git_review(root.to_path_buf(), window, cx);
    });
    settle(&view, &mut cx);
    cx.update(|_, cx| crate::git::set_enabled_for_test(cx, false));
    view.update_in(&mut cx, |_, _, cx| cx.notify());
    settle(&view, &mut cx);
    assert!(view.read_with(&cx, |this, _| this.git_review.is_none()), "the review closes");
    let pane_focus = pane(&view, &cx).read_with(&cx, |pane, _| pane.focus_handle().clone());
    assert!(cx.update(|window, cx| pane_focus.contains_focused(window, cx)), "focus is back on the listing");
}

// ----- keystroke tests for bindings that had none (audit TST-7) -----

#[gpui::test]
fn cmd_o_opens_the_selected_folder(cx: &mut TestAppContext) {
    let root = fixture("key-cmd-o");
    let (view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "row-alpha");
    cx.simulate_keystrokes("cmd-o");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
}

#[gpui::test]
fn cmd_alt_v_moves_the_copied_file_into_the_folder(cx: &mut TestAppContext) {
    let root = fixture("key-cmd-alt-v");
    let (view, mut cx) = open(cx, &root);
    click_selector(&mut cx, "row-notes.txt");
    cx.simulate_keystrokes("cmd-c");
    click_selector(&mut cx, "row-alpha");
    cx.simulate_keystrokes("cmd-o");
    settle(&view, &mut cx);
    assert_eq!(dir(&view, &cx), root.join("alpha"));
    cx.simulate_keystrokes("cmd-alt-v");
    settle(&view, &mut cx);
    assert!(root.join("alpha/notes.txt").exists(), "the file arrived");
    assert!(!root.join("notes.txt").exists(), "Paste Item and Move it moves rather than copies");
}

#[gpui::test]
fn ctrl_shift_tab_goes_to_the_previous_tab(cx: &mut TestAppContext) {
    let root = fixture("key-prev-tab");
    let (view, mut cx) = open(cx, &root);
    cx.simulate_keystrokes("cmd-t");
    settle(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |w, _| w.tabs.active_index()), 1);
    cx.simulate_keystrokes("ctrl-shift-tab");
    settle(&view, &mut cx);
    assert_eq!(view.read_with(&cx, |w, _| w.tabs.active_index()), 0);
}

#[gpui::test]
fn cmd_alt_up_moves_a_favorite_up(cx: &mut TestAppContext) {
    let root = fixture("key-favorite-up");
    let (view, mut cx) = open(cx, &root);
    let (alpha, beta) = (root.join("alpha"), root.join("beta"));
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[&alpha, &beta]));
    cx.simulate_keystrokes("tab down cmd-alt-up");
    settle(&view, &mut cx);
    assert_eq!(sidebar_paths(&cx), [beta, alpha], "Cmd-Option-Up moves the second favorite above the first");
}

#[gpui::test]
fn cmd_e_ejects_the_volume_under_the_sidebar_cursor(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("key-eject");
    let (view, mut cx) = open(cx, &root);
    write_config(&view, &mut cx, "sidebar.toml", &favorites_toml(&[]));
    cx.update(|_, cx| {
        cx.global_mut::<Ui>().volumes = vec![crow_macos::Volume {
            name: "Test HD".into(),
            path: root.to_path_buf(),
            total_bytes: 1_000_000,
            free_bytes: 500_000,
            ejectable: true,
            read_only: false,
        }];
        cx.refresh_windows();
    });
    cx.run_until_parked();
    effect_calls(&mut cx);
    cx.simulate_keystrokes("tab");
    settle(&view, &mut cx);
    // Walk the cursor down to the volume row.
    for _ in 0..12 {
        let looks = sidebar_looks(&view, &mut cx);
        if looks.iter().any(|look| look.ring && look.label == "Test HD") {
            break;
        }
        cx.simulate_keystrokes("down");
    }
    cx.simulate_keystrokes("cmd-e");
    settle(&view, &mut cx);
    let calls = effect_calls(&mut cx);
    assert!(calls.contains(&Call::Eject(root.to_path_buf())), "{calls:?}");
}

#[gpui::test]
fn vim_shift_j_and_shift_k_extend_the_selection(cx: &mut TestAppContext) {
    let root = fixture("key-vim-extend");
    let (view, mut cx) = open(cx, &root);
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("shift-j");
    assert_eq!(selected_names(&view, &cx), ["alpha", "beta"], "Shift-J grows the selection down");
    cx.simulate_keystrokes("shift-j");
    assert_eq!(selected_names(&view, &cx).len(), 3);
    cx.simulate_keystrokes("shift-k");
    assert_eq!(selected_names(&view, &cx).len(), 2, "Shift-K shrinks it back");
}

#[gpui::test]
fn vim_yy_dd_p_u_and_ctrl_r_copy_cut_paste_undo_and_redo(cx: &mut TestAppContext) {
    use crate::effects::Call;
    let root = fixture("key-vim-files");
    let (view, mut cx) = open(cx, &root);
    use_vim(&view, &mut cx);
    cx.simulate_keystrokes("shift-g");
    assert_eq!(selected(&view, &cx).as_deref(), Some("notes.txt"));
    effect_calls(&mut cx);
    cx.simulate_keystrokes("y y");
    let calls = effect_calls(&mut cx);
    assert!(calls.contains(&Call::WriteFileUrls(vec![root.join("notes.txt")])), "yy copies: {calls:?}");

    // p pastes beside the file: a copy appears; u takes it away; ctrl-r brings it back.
    cx.simulate_keystrokes("p");
    settle(&view, &mut cx);
    assert!(root.join("notes copy.txt").exists(), "p pastes the copy");
    cx.simulate_keystrokes("u");
    settle(&view, &mut cx);
    assert!(!root.join("notes copy.txt").exists(), "u undoes the paste");
    cx.simulate_keystrokes("ctrl-r");
    settle(&view, &mut cx);
    assert!(root.join("notes copy.txt").exists(), "ctrl-r redoes it");

    // dd marks the file to move; nothing is deleted.
    cx.simulate_keystrokes("g g");
    cx.simulate_keystrokes("d d");
    let (paths, cut) = cx.read(crate::operations::pasteboard_paths);
    assert!(cut, "dd cuts");
    assert_eq!(&*paths, [root.join("alpha")]);
    assert!(root.join("alpha").exists(), "dd deletes nothing");
}

#[gpui::test]
fn a_folder_opens_with_nothing_selected_and_views_keep_it_so(cx: &mut TestAppContext) {
    let root = fixture("view-switch-empty");
    let bounds = Bounds::new(point(px(0.), px(0.)), size(px(1100.), px(700.)));
    let options = WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() };
    let (view, mut cx) = open_untouched(cx, &root, options, |_| {});
    assert_eq!(selected(&view, &cx), None, "cleared");
    for keys in ["cmd-1", "cmd-3", "cmd-4", "cmd-2", "cmd-4", "cmd-1", "cmd-3", "cmd-2"] {
        cx.simulate_keystrokes(keys);
        settle(&view, &mut cx);
        assert_eq!(selected(&view, &cx), None, "after {keys}");
    }
}
