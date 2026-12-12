//! Tests for the operation engine. The safety rules from `ops.rs` are checked
//! directly, plus a randomized "do, undo, compare" property test.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::ops::*;

/// A request's paths are shared: a 100k selection hands them over as one refcount.
fn paths(paths: Vec<PathBuf>) -> Arc<[PathBuf]> {
    paths.into()
}

/// A Trash that is just a folder, so tests can see what was trashed.
struct FolderTrash(PathBuf);

impl Trash for FolderTrash {
    fn trash(&self, path: &Path) -> io::Result<PathBuf> {
        static N: AtomicU64 = AtomicU64::new(0);
        let name = path.file_name().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let dest = self.0.join(format!("{}-{}", N.fetch_add(1, Ordering::Relaxed), name.to_string_lossy()));
        std::fs::rename(path, &dest)?;
        Ok(dest)
    }
}

struct Fixture {
    root: PathBuf,
    trash: FolderTrash,
    _guard: crate::test_support::TempDir,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let guard = crate::test_support::TempDir::new(&format!("crow-ops-{name}-"));
        std::fs::create_dir_all(guard.join(".trash")).unwrap();
        let root = guard.to_path_buf();
        Self { trash: FolderTrash(root.join(".trash")), root, _guard: guard }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn file(&self, rel: &str, content: &str) -> PathBuf {
        self.file_bytes(rel, content.as_bytes())
    }

    fn file_bytes(&self, rel: &str, content: &[u8]) -> PathBuf {
        let p = self.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, content).unwrap();
        p
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let p = self.path(rel);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Everything under the root except the trash: relative path → file content (or "<dir>").
    fn snapshot(&self) -> BTreeMap<String, String> {
        fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
            for entry in std::fs::read_dir(dir).unwrap().filter_map(Result::ok) {
                let path = entry.path();
                let rel = path.strip_prefix(base).unwrap().to_string_lossy().into_owned();
                if rel == ".trash" {
                    continue;
                }
                if path.is_dir() {
                    out.insert(rel, "<dir>".into());
                    walk(base, &path, out);
                } else {
                    out.insert(rel, std::fs::read_to_string(&path).unwrap_or_else(|_| "<binary>".into()));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.root, &self.root, &mut out);
        out
    }

    fn run(&self, request: Request) -> Outcome {
        self.run_with(request, &HashMap::new())
    }

    fn run_with(&self, request: Request, resolutions: &HashMap<PathBuf, Resolution>) -> Outcome {
        let plan = plan(request).expect("plan");
        execute(&plan, resolutions, &self.trash, &AtomicBool::new(false), &mut |_| {})
    }
}

fn ok(outcome: &Outcome) {
    assert!(outcome.error.is_none(), "unexpected error: {:?}", outcome.error);
    assert!(!outcome.cancelled);
}

#[test]
fn names_follow_finder() {
    let f = Fixture::new("names");
    f.file("report.pdf", "");
    f.file("report 2.pdf", "");
    f.file(".zshrc", "");
    f.dir("Tool.app");
    f.dir("v1.2");
    assert_eq!(keep_both_name(&f.root, "report.pdf", false), f.path("report 3.pdf"));
    assert_eq!(copy_name(&f.root, "report.pdf", false), f.path("report copy.pdf"));
    assert_eq!(copy_name(&f.root, ".zshrc", false), f.path(".zshrc copy"), "a leading dot is not an extension");
    assert_eq!(copy_name(&f.root, "Tool.app", true), f.path("Tool copy.app"), "packages keep their extension");
    assert_eq!(copy_name(&f.root, "v1.2", true), f.path("v1.2 copy"), "folders keep their whole name");
    assert_eq!(untitled_folder(&f.root), f.path("untitled folder"));
    for bad in ["", "  ", "a/b", ".", ".."] {
        assert!(check_name(bad).is_err(), "{bad:?}");
    }
    assert!(check_name("ok: really.txt").is_ok());
}

#[test]
fn copy_keeps_contents_and_undo_trashes_the_copies() {
    let f = Fixture::new("copy");
    f.file("src/a.txt", "alpha");
    f.file("src/folder/deep/b.txt", "beta");
    let dest = f.dir("dest");
    let before = f.snapshot();

    let out =
        f.run(Request::Copy { paths: paths(vec![f.path("src/a.txt"), f.path("src/folder")]), into: dest.clone() });
    ok(&out);
    let after = f.snapshot();
    assert_eq!(after["dest/a.txt"], "alpha");
    assert_eq!(after["dest/folder/deep/b.txt"], "beta");
    assert_eq!(after["src/a.txt"], "alpha", "the source is untouched");
    assert_eq!(out.record.results(), vec![dest.join("a.txt"), dest.join("folder")]);

    let redo = undo(&out.record, &f.trash).expect("undo");
    assert_eq!(f.snapshot(), before);
    undo(&redo, &f.trash).expect("redo");
    assert_eq!(f.snapshot(), after);
}

/// Counts how many times the Trash interface is used.
struct CountingTrash {
    inner: FolderTrash,
    calls: AtomicU64,
}

impl Trash for CountingTrash {
    fn trash(&self, path: &Path) -> io::Result<PathBuf> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.inner.trash(path)
    }
}

#[test]
fn redoing_an_undone_trash_goes_through_the_trash_again() {
    let f = Fixture::new("redo-trash");
    f.file("t.txt", "keep");
    let before = f.snapshot();
    let trash = CountingTrash { inner: FolderTrash(f.root.join(".trash")), calls: AtomicU64::new(0) };
    let out = f.run(Request::Trash { paths: paths(vec![f.path("t.txt")]) });
    ok(&out);
    let restored = undo(&out.record, &trash).expect("undo");
    assert_eq!(f.snapshot(), before);
    assert_eq!(trash.calls.load(Ordering::Relaxed), 0, "putting back is not a trash call");
    let redone = undo(&restored, &trash).expect("redo");
    assert_eq!(trash.calls.load(Ordering::Relaxed), 1, "redo trashes through the Trash, not a raw rename");
    assert!(!f.path("t.txt").exists());
    assert!(matches!(redone.steps.as_slice(), [Step::Trashed { original, .. }] if *original == f.path("t.txt")));
    // And the redo is undoable again.
    undo(&redone, &trash).expect("undo the redo");
    assert_eq!(f.snapshot(), before);
}

#[test]
fn redoing_a_trash_works_when_its_old_trash_name_was_reused() {
    let f = Fixture::new("redo-trash-reused");
    f.file("t.txt", "mine");
    let out = f.run(Request::Trash { paths: paths(vec![f.path("t.txt")]) });
    ok(&out);
    let old_name = match out.record.steps.as_slice() {
        [Step::Trashed { trashed, .. }] => trashed.clone(),
        other => panic!("{other:?}"),
    };
    let restored = undo(&out.record, &f.trash).expect("undo");
    // A different item takes the vacated name inside the Trash.
    std::fs::write(&old_name, "someone else").unwrap();
    let redone = undo(&restored, &f.trash).expect("redo");
    assert!(!f.path("t.txt").exists());
    assert_eq!(std::fs::read_to_string(&old_name).unwrap(), "someone else", "the other item is untouched");
    match redone.steps.as_slice() {
        [Step::Trashed { trashed, .. }] => {
            assert_ne!(*trashed, old_name);
            assert_eq!(std::fs::read_to_string(trashed).unwrap(), "mine");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn outermost_drops_paths_inside_another_selected_folder_and_keeps_order() {
    let f = Fixture::new("outermost");
    f.file("a/x/1.txt", "1");
    f.file("b/x/1.txt", "1");
    f.file("c.txt", "c");
    let picked =
        vec![f.path("b/x"), f.path("a/x/1.txt"), f.path("a"), f.path("c.txt"), f.path("b/x/1.txt"), f.path("c.txt")];
    // `a` takes `a/x/1.txt`; `b/x` takes `b/x/1.txt`; the repeated `c.txt` counts once.
    assert_eq!(outermost(&picked), vec![f.path("b/x"), f.path("a"), f.path("c.txt")]);
    assert_eq!(outermost(&[]), Vec::<PathBuf>::new());
}

#[test]
fn outermost_keeps_same_names_under_different_parents_and_handles_the_root() {
    let f = Fixture::new("outermost-names");
    f.file("a/same/f.txt", "1");
    f.file("b/same/f.txt", "2");
    let picked = vec![f.path("a/same/f.txt"), f.path("b/same/f.txt"), f.path("a/same"), f.path("b")];
    assert_eq!(outermost(&picked), vec![f.path("a/same"), f.path("b")]);
    // "/" is an ancestor of everything (a real folder), so it stands alone.
    assert_eq!(outermost(&[PathBuf::from("/tmp"), PathBuf::from("/")]), vec![PathBuf::from("/")]);
}

#[test]
fn outermost_does_not_treat_a_symlink_as_holding_what_is_below_its_name() {
    let f = Fixture::new("outermost-symlink");
    f.file("real/inner.txt", "i");
    std::os::unix::fs::symlink(f.path("real"), f.path("link")).unwrap();
    // Trashing the link leaves `real` alone, so a path written through it stays.
    let picked = vec![f.path("link"), f.path("link/inner.txt")];
    assert_eq!(outermost(&picked), picked);
}

#[test]
fn trashing_a_folder_together_with_its_contents_trashes_it_once_and_undo_restores_the_tree() {
    let f = Fixture::new("trash-nested");
    f.file("tree/deep/b.txt", "b");
    f.file("tree/a.txt", "a");
    f.file("other.txt", "o");
    let before = f.snapshot();
    let request = Request::Trash { paths: paths(vec![f.path("tree"), f.path("tree/a.txt"), f.path("tree/deep")]) };
    assert_eq!(plan(request.clone()).unwrap().items.len(), 1, "one item is planned, the children ride along");
    let out = f.run(request);
    ok(&out);
    assert_eq!(f.snapshot().keys().cloned().collect::<Vec<_>>(), ["other.txt"]);
    undo(&out.record, &f.trash).unwrap();
    assert_eq!(f.snapshot(), before, "the whole tree is back");
}

#[test]
fn redoing_a_trash_of_files_and_folders_round_trips_every_time() {
    let f = Fixture::new("redo-trash-many");
    f.file("a.txt", "a");
    f.file("tree/deep/b.txt", "b");
    f.file("c.txt", "c");
    let before = f.snapshot();
    let out = f.run(Request::Trash { paths: paths(vec![f.path("a.txt"), f.path("tree"), f.path("c.txt")]) });
    ok(&out);
    let mut record = out.record;
    for round in 0..3 {
        let restored = undo(&record, &f.trash).unwrap_or_else(|e| panic!("round {round}: undo: {e}"));
        assert_eq!(f.snapshot(), before, "round {round}: everything is back");
        assert_eq!(restored.results().len(), 3, "round {round}: the restored items are selected");
        record = undo(&restored, &f.trash).unwrap_or_else(|e| panic!("round {round}: redo: {e}"));
        assert!(f.snapshot().is_empty(), "round {round}: all three are trashed again: {:?}", f.snapshot());
    }
}

#[test]
fn redoing_an_undone_replace_trashes_the_old_item_again_and_undoes() {
    let f = Fixture::new("redo-replace");
    f.file("new/a.txt", "new");
    f.file("dest/a.txt", "old");
    let target = f.path("dest/a.txt");
    let request = Request::Copy { paths: paths(vec![f.path("new/a.txt")]), into: f.path("dest") };
    let before = f.snapshot();
    let replace = f.run_with(request, &HashMap::from([(target.clone(), Resolution::Replace)]));
    ok(&replace);
    let after = f.snapshot();
    let restored = undo(&replace.record, &f.trash).expect("undo");
    assert_eq!(f.snapshot(), before);
    let redone = undo(&restored, &f.trash).expect("redo");
    assert_eq!(f.snapshot(), after, "the replacement is back and the old file is trashed");
    undo(&redone, &f.trash).expect("undo the redo");
    assert_eq!(f.snapshot(), before);
}

#[test]
fn redoing_a_trash_whose_item_is_gone_fails_and_changes_nothing() {
    let f = Fixture::new("redo-trash-gone");
    f.file("t.txt", "x");
    let out = f.run(Request::Trash { paths: paths(vec![f.path("t.txt")]) });
    ok(&out);
    let restored = undo(&out.record, &f.trash).expect("undo");
    std::fs::remove_file(f.path("t.txt")).unwrap();
    let result = undo(&restored, &f.trash);
    assert!(matches!(&result, Err(OpError::NotFound(path)) if *path == f.path("t.txt")), "{result:?}");
    assert_eq!(std::fs::read_dir(f.path(".trash")).unwrap().count(), 0, "nothing was trashed");
}

#[test]
fn copying_into_the_same_folder_duplicates() {
    let f = Fixture::new("copy-self");
    f.file("a.txt", "x");
    ok(&f.run(Request::Copy { paths: paths(vec![f.path("a.txt")]), into: f.root.clone() }));
    assert_eq!(f.snapshot()["a copy.txt"], "x");
}

#[test]
fn move_and_undo_and_moving_into_itself_is_refused() {
    let f = Fixture::new("move");
    f.file("a/inner.txt", "i");
    let dest = f.dir("b");
    let before = f.snapshot();
    let out = f.run(Request::Move { paths: paths(vec![f.path("a")]), into: dest.clone() });
    ok(&out);
    assert_eq!(f.snapshot()["b/a/inner.txt"], "i");
    assert!(!f.path("a").exists());
    undo(&out.record, &f.trash).unwrap();
    assert_eq!(f.snapshot(), before);

    assert!(matches!(
        plan(Request::Move { paths: paths(vec![f.path("a")]), into: f.path("a") }),
        Err(OpError::IntoItself(_))
    ));
    assert!(
        plan(Request::Move { paths: paths(vec![f.path("a")]), into: f.root.clone() }).unwrap().items.is_empty(),
        "already there"
    );
}

#[test]
fn conflicts_are_planned_and_each_choice_is_honoured() {
    let f = Fixture::new("conflict");
    f.file("new/a.txt", "new");
    f.file("dest/a.txt", "old");
    let request = Request::Copy { paths: paths(vec![f.path("new/a.txt")]), into: f.path("dest") };
    let planned = plan(request.clone()).unwrap();
    assert_eq!(planned.conflicts().count(), 1);

    let target = f.path("dest/a.txt");
    let skip = f.run_with(request.clone(), &HashMap::from([(target.clone(), Resolution::Skip)]));
    ok(&skip);
    assert_eq!(f.snapshot()["dest/a.txt"], "old");
    assert!(skip.record.steps.is_empty());

    ok(&f.run(request.clone()));
    assert_eq!(f.snapshot()["dest/a 2.txt"], "new", "keep both is the default");
    assert_eq!(f.snapshot()["dest/a.txt"], "old");

    let before = f.snapshot();
    let replace = f.run_with(request, &HashMap::from([(target.clone(), Resolution::Replace)]));
    ok(&replace);
    assert_eq!(f.snapshot()["dest/a.txt"], "new");
    assert!(std::fs::read_dir(f.path(".trash")).unwrap().count() == 1, "the replaced file went to the Trash");
    undo(&replace.record, &f.trash).unwrap();
    assert_eq!(f.snapshot(), before, "undoing a replace brings the old file back");
}

#[test]
fn a_name_taken_after_planning_is_never_overwritten() {
    let f = Fixture::new("race");
    f.file("src/a.txt", "mine");
    let dest = f.dir("dest");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest }).unwrap();
    assert_eq!(planned.conflicts().count(), 0);
    f.file("dest/a.txt", "appeared meanwhile");
    ok(&execute(&planned, &HashMap::new(), &f.trash, &AtomicBool::new(false), &mut |_| {}));
    assert_eq!(f.snapshot()["dest/a.txt"], "appeared meanwhile");
    assert_eq!(f.snapshot()["dest/a 2.txt"], "mine");
}

#[test]
fn cancelling_stops_between_items_and_leaves_no_partial_copies() {
    let f = Fixture::new("cancel");
    for i in 0..5 {
        f.file(&format!("src/{i}.txt"), &"x".repeat(1000));
    }
    let paths: Arc<[PathBuf]> = (0..5).map(|i| f.path(&format!("src/{i}.txt"))).collect::<Vec<_>>().into();
    let planned = plan(Request::Copy { paths, into: f.dir("dest") }).unwrap();
    let cancel = AtomicBool::new(false);
    let out = execute(&planned, &HashMap::new(), &f.trash, &cancel, &mut |p| {
        if p.done_items == 2 {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert!(out.cancelled && out.error.is_none());
    let copied: Vec<String> = f.snapshot().into_keys().filter(|k| k.starts_with("dest/")).collect();
    assert_eq!(copied.len(), out.record.steps.len(), "every copied item is in the record");
    assert!(copied.len() < 5);
    assert!(!copied.iter().any(|k| k.contains(".crow-partial")), "no partial copies");
    undo(&out.record, &f.trash).unwrap();
    assert!(!f.snapshot().keys().any(|k| k.starts_with("dest/")), "a cancelled copy undoes cleanly");
}

#[test]
fn a_failed_copy_leaves_nothing_behind_and_keeps_the_source() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("readonly");
    f.file("src/a.txt", "a");
    let dest = f.dir("dest");
    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o555)).unwrap();
    let out = f.run(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() });
    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(out.error.is_some(), "writing into a read-only folder fails");
    assert!(out.record.steps.is_empty());
    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0, "no partial copy");
    assert_eq!(f.snapshot()["src/a.txt"], "a");
}

#[test]
fn a_vanished_source_stops_the_operation_with_a_clear_error() {
    let f = Fixture::new("vanished");
    f.file("a.txt", "a");
    f.file("b.txt", "b");
    let planned =
        plan(Request::Copy { paths: paths(vec![f.path("a.txt"), f.path("b.txt")]), into: f.dir("dest") }).unwrap();
    std::fs::remove_file(f.path("b.txt")).unwrap();
    let out = execute(&planned, &HashMap::new(), &f.trash, &AtomicBool::new(false), &mut |_| {});
    assert!(matches!(out.error, Some(OpError::NotFound(_))));
    assert_eq!(out.record.steps.len(), 1, "the first copy happened and is recorded");
}

#[test]
fn undo_never_overwrites_what_appeared_meanwhile() {
    let f = Fixture::new("undo-safe");
    f.file("a.txt", "original");
    let out = f.run(Request::Rename { path: f.path("a.txt"), new_name: "b.txt".into() });
    ok(&out);
    f.file("a.txt", "newcomer");
    assert!(matches!(undo(&out.record, &f.trash), Err(OpError::WouldOverwrite(_))));
    assert_eq!(f.snapshot()["a.txt"], "newcomer");
    assert_eq!(f.snapshot()["b.txt"], "original");
}

/// Swap the item in the Trash for a different file of the same name, as Put Back
/// followed by trashing another file of that name would.
fn replace_trash_copy(record: &Record, original: &Path) {
    let trashed = record
        .steps
        .iter()
        .find_map(|step| match step {
            Step::Trashed { original: o, trashed, .. } if o == original => Some(trashed.clone()),
            _ => None,
        })
        .expect("trashed step");
    std::fs::remove_file(&trashed).unwrap();
    std::fs::write(&trashed, "a different file").unwrap();
}

#[test]
fn a_partial_undo_returns_the_steps_it_reversed() {
    let f = Fixture::new("undo-partial-trash");
    for name in ["a.txt", "b.txt", "c.txt"] {
        f.file(name, name);
    }
    let out = f.run(Request::Trash { paths: paths(vec![f.path("a.txt"), f.path("b.txt"), f.path("c.txt")]) });
    ok(&out);
    // Undo runs newest first: c, then b, then a. The first item's copy changed, so
    // two of three come back and the third is refused.
    replace_trash_copy(&out.record, &f.path("a.txt"));
    let Err(OpError::PartlyUndone { reversed, kept, error }) = undo(&out.record, &f.trash) else {
        panic!("expected a partial undo");
    };
    assert_eq!(kept, 1, "a.txt, the refused step, stays");
    assert!(matches!(*error, OpError::Changed(ref p) if p.to_string_lossy().ends_with("a.txt")), "{error:?}");
    let whole = OpError::PartlyUndone { reversed: reversed.clone(), kept, error: error.clone() };
    assert_eq!(whole.to_string(), error.to_string(), "the message is the stop's own");
    let originals: Vec<_> = reversed
        .steps
        .iter()
        .map(|step| match step {
            Step::Restored { original, .. } => original.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(originals, vec![f.path("c.txt"), f.path("b.txt")], "exactly the reversed steps, in run order");
    let snapshot = f.snapshot();
    assert_eq!(snapshot.get("b.txt").map(String::as_str), Some("b.txt"));
    assert_eq!(snapshot.get("c.txt").map(String::as_str), Some("c.txt"));
    assert!(!snapshot.contains_key("a.txt"));
    // The reversed part redoes on its own.
    undo(&reversed, &f.trash).expect("redo the reversed part");
    assert!(f.snapshot().is_empty());
}

#[test]
fn a_partial_undo_stops_at_the_middle_item() {
    let f = Fixture::new("undo-partial-middle");
    for name in ["a.txt", "b.txt", "c.txt"] {
        f.file(name, name);
    }
    let out = f.run(Request::Trash { paths: paths(vec![f.path("a.txt"), f.path("b.txt"), f.path("c.txt")]) });
    ok(&out);
    replace_trash_copy(&out.record, &f.path("b.txt"));
    let Err(OpError::PartlyUndone { reversed, kept, error }) = undo(&out.record, &f.trash) else {
        panic!("expected a partial undo");
    };
    assert_eq!(kept, 2, "a.txt and the refused b.txt stay");
    assert!(matches!(*error, OpError::Changed(ref p) if p.to_string_lossy().ends_with("b.txt")), "{error:?}");
    assert_eq!(reversed.steps.len(), 1, "only the newest step ran before the refusal");
    assert_eq!(f.snapshot().keys().collect::<Vec<_>>(), vec!["c.txt"]);
}

#[test]
fn a_partial_undo_of_a_move_keeps_what_moved_back() {
    let f = Fixture::new("undo-partial-move");
    f.file("a.txt", "a");
    f.file("b.txt", "b");
    let dest = f.dir("dest");
    let out = f.run(Request::Move { paths: paths(vec![f.path("a.txt"), f.path("b.txt")]), into: dest });
    ok(&out);
    // Something takes a.txt's old place, so its move back is refused; b's runs first.
    f.file("a.txt", "newcomer");
    let Err(OpError::PartlyUndone { reversed, kept, error }) = undo(&out.record, &f.trash) else {
        panic!("expected a partial undo");
    };
    assert_eq!(kept, 1);
    assert!(matches!(*error, OpError::WouldOverwrite(ref p) if *p == f.path("a.txt")), "{error:?}");
    assert!(matches!(reversed.steps.as_slice(), [Step::Moved { to, .. }] if *to == f.path("b.txt")));
    let snapshot = f.snapshot();
    assert_eq!(snapshot["a.txt"], "newcomer");
    assert_eq!(snapshot["b.txt"], "b");
    assert_eq!(snapshot["dest/a.txt"], "a");
}

#[test]
fn a_records_parts_are_labelled_for_their_own_items() {
    let f = Fixture::new("record-parts");
    for name in ["a.txt", "b.txt", "c.txt"] {
        f.file(name, name);
    }
    let all = || paths(vec![f.path("a.txt"), f.path("b.txt"), f.path("c.txt")]);
    let trash = f.run(Request::Trash { paths: all() });
    ok(&trash);
    assert_eq!(trash.record.label, "Trash “a.txt”, “b.txt” and 1 more");
    let tail = trash.record.part(trash.record.steps[1..].to_vec());
    assert_eq!(tail.label, "Trash “b.txt” and “c.txt”");
    assert_eq!(tail.steps.len(), 2);
    assert_eq!(trash.record.part(trash.record.steps[..1].to_vec()).label, "Trash “a.txt”");
    let restored = undo(&trash.record, &f.trash).unwrap();
    assert_eq!(restored.part(restored.steps[..1].to_vec()).label, "Undo Trash “c.txt”");

    let dest = f.dir("dest");
    let moved = f.run(Request::Move { paths: all(), into: dest.clone() });
    ok(&moved);
    assert_eq!(moved.record.part(moved.record.steps[2..].to_vec()).label, "Move “c.txt” to dest");
    let back = undo(&moved.record, &f.trash).unwrap();
    assert_eq!(back.part(back.steps[..2].to_vec()).label, "Undo Move “b.txt” and “c.txt” to dest");

    let copied = f.run(Request::Copy { paths: all(), into: dest });
    ok(&copied);
    assert_eq!(copied.record.part(copied.record.steps[..2].to_vec()).label, "Copy “a.txt” and “b.txt” to dest");
}

#[test]
fn an_undo_refused_at_its_first_step_is_a_plain_error() {
    let f = Fixture::new("undo-partial-none");
    f.file("a.txt", "a");
    let out = f.run(Request::Trash { paths: paths(vec![f.path("a.txt")]) });
    ok(&out);
    replace_trash_copy(&out.record, &f.path("a.txt"));
    assert!(matches!(undo(&out.record, &f.trash), Err(OpError::Changed(_))));
}

#[test]
fn renames_check_names_and_handle_case_changes() {
    let f = Fixture::new("rename");
    f.file("Notes.txt", "n");
    f.file("other.txt", "o");
    assert!(matches!(
        plan(Request::Rename { path: f.path("Notes.txt"), new_name: "other.txt".into() }),
        Err(OpError::NameTaken(_))
    ));
    assert!(matches!(
        plan(Request::Rename { path: f.path("Notes.txt"), new_name: "a/b".into() }),
        Err(OpError::InvalidName(_))
    ));
    let out = f.run(Request::Rename { path: f.path("Notes.txt"), new_name: "notes.txt".into() });
    ok(&out);
    assert!(f.snapshot().contains_key("notes.txt"), "case-only rename works on case-insensitive volumes");
    undo(&out.record, &f.trash).unwrap();
    assert!(f.snapshot().contains_key("Notes.txt"));
}

/// The identity a New File record carries.
fn created_identity(record: &Record) -> Option<FileIdentity> {
    match record.steps.as_slice() {
        [Step::Created(_, identity)] => identity.clone(),
        other => panic!("expected one Created step, got {other:?}"),
    }
}

/// Activity bug: New File, Rename, then Undo on the older New File entry left the
/// file in place and still reported the undo as done.
#[test]
fn undoing_an_older_creation_follows_later_renames_and_never_succeeds_empty() {
    let f = Fixture::new("forward");
    let created = f.run(Request::NewFile { parent: f.root.clone() });
    ok(&created);
    let folder = f.run(Request::NewFolder { parent: f.root.clone() });
    ok(&folder);
    f.file("untitled folder/inner.txt", "i");
    let renamed = f.run(Request::Rename { path: f.path("untitled"), new_name: "Notes".into() });
    ok(&renamed);
    let moved = f.run(Request::Move { paths: paths(vec![f.path("Notes")]), into: f.path("untitled folder") });
    ok(&moved);
    let folder_renamed = f.run(Request::Rename { path: f.path("untitled folder"), new_name: "Docs".into() });
    ok(&folder_renamed);
    assert!(f.path("Docs/Notes").is_file());

    // Without forwarding the stale path is gone: that is an error, not an empty success.
    assert!(matches!(undo(&created.record, &f.trash), Err(OpError::NotFound(_))));
    assert!(f.path("Docs/Notes").is_file(), "the refused undo changed nothing");

    let later = [&renamed.record, &moved.record, &folder_renamed.record];
    let forwarded = created.record.forwarded(later).unwrap();
    assert_eq!(forwarded.steps, vec![Step::Created(f.path("Docs/Notes"), created_identity(&created.record))]);
    let reversed = undo(&forwarded, &f.trash).expect("the forwarded undo trashes the file where it is now");
    assert_eq!(reversed.steps.len(), 1);
    assert!(!f.path("Docs/Notes").exists());
    assert_eq!(f.snapshot()["Docs/inner.txt"], "i", "nothing else moved");

    // An older rename follows the later parent rename too.
    let older_move = moved.record.forwarded([&folder_renamed.record]).unwrap();
    assert!(matches!(&older_move.steps[..], [Step::Moved { to, .. }] if *to == f.path("Docs/Notes")));
}

#[test]
fn new_folder_trash_and_permanent_delete() {
    let f = Fixture::new("misc");
    let out = f.run(Request::NewFolder { parent: f.root.clone() });
    ok(&out);
    assert_eq!(f.snapshot()["untitled folder"], "<dir>");
    ok(&f.run(Request::NewFolder { parent: f.root.clone() }));
    assert!(f.snapshot().contains_key("untitled folder 2"));

    f.file("t.txt", "t");
    let trashed = f.run(Request::Trash { paths: paths(vec![f.path("t.txt")]) });
    ok(&trashed);
    assert!(!f.path("t.txt").exists());
    undo(&trashed.record, &f.trash).unwrap();
    assert_eq!(f.snapshot()["t.txt"], "t", "Put Back");

    let deleted = f.run(Request::DeletePermanently { paths: paths(vec![f.path("t.txt")]) });
    ok(&deleted);
    assert!(!deleted.record.is_undoable());
    assert!(matches!(undo(&deleted.record, &f.trash), Err(OpError::NotUndoable)));
}

#[test]
fn new_file_creates_an_empty_file_with_a_free_name() {
    let f = Fixture::new("new-file");
    let out = f.run(Request::NewFile { parent: f.root.clone() });
    ok(&out);
    assert_eq!(f.snapshot()["untitled"], "");
    ok(&f.run(Request::NewFile { parent: f.root.clone() }));
    assert!(f.snapshot().contains_key("untitled 2"), "a taken name gets the next number");
    assert!(!f.path("untitled 2").is_dir(), "a file, not a folder");

    // Undo moves the new file to the Trash and can be redone.
    let undone = undo(&out.record, &f.trash).expect("undo");
    assert!(!f.path("untitled").exists(), "undo removes the new file");
    assert!(f.snapshot().contains_key("untitled 2"), "and leaves the other one");
    undo(&undone, &f.trash).expect("redo");
    assert!(f.path("untitled").exists(), "undoing the undo puts it back");
}

#[test]
fn progress_counts_items_and_bytes() {
    let f = Fixture::new("progress");
    f.file("src/a", &"x".repeat(3000));
    f.file("src/b", &"y".repeat(1000));
    let planned =
        plan(Request::Copy { paths: paths(vec![f.path("src/a"), f.path("src/b")]), into: f.dir("dest") }).unwrap();
    assert_eq!(planned.total_bytes, 4000);
    let mut last = Progress::default();
    ok(&execute(&planned, &HashMap::new(), &f.trash, &AtomicBool::new(false), &mut |p| last = p.clone()));
    assert_eq!((last.done_items, last.total_items, last.done_bytes), (2, 2, 4000));
}

/// Random trees, random operations: doing then undoing always restores the tree exactly.
#[test]
fn do_then_undo_restores_the_tree() {
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut rand = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let mut exercised = 0;
    for round in 0..40 {
        let f = Fixture::new(&format!("prop-{round}"));
        let mut items = Vec::new();
        for i in 0..(2 + rand(5)) {
            let p = if rand(3) == 0 {
                f.file(&format!("d{i}/f{}.txt", rand(3)), &format!("c{i}"))
            } else {
                f.file(&format!("f{i}.txt"), &format!("c{i}"))
            };
            items.push(p);
        }
        let sub = f.dir(&format!("target{}", rand(2)));
        // Make a conflict sometimes.
        if rand(2) == 0 {
            f.file(&format!("{}/f0.txt", sub.file_name().unwrap().to_string_lossy()), "occupied");
        }
        let before = f.snapshot();
        let pick = items[rand(items.len())].clone();
        let request = match rand(5) {
            0 => Request::Copy { paths: paths(vec![pick]), into: sub.clone() },
            1 => Request::Move { paths: paths(vec![pick]), into: sub.clone() },
            2 => Request::Trash { paths: paths(vec![pick]) },
            3 => Request::Duplicate { paths: paths(vec![pick]) },
            _ => Request::Rename { path: pick, new_name: format!("renamed-{round}.txt") },
        };
        let resolution = [Resolution::KeepBoth, Resolution::Replace, Resolution::Skip][rand(3)];
        let resolutions: HashMap<PathBuf, Resolution> = plan(request.clone())
            .unwrap()
            .items
            .iter()
            .filter(|i| i.conflict)
            .map(|i| (i.target.clone(), resolution))
            .collect();
        let out = f.run_with(request.clone(), &resolutions);
        ok(&out);
        if out.record.steps.is_empty() {
            assert_eq!(f.snapshot(), before, "round {round}: a skipped operation changes nothing");
            continue;
        }
        assert_ne!(f.snapshot(), before, "round {round}: {request:?} changed something");
        undo(&out.record, &f.trash).unwrap_or_else(|e| panic!("round {round}: undo {request:?}: {e}"));
        assert_eq!(f.snapshot(), before, "round {round}: undo of {request:?} with {resolution:?}");
        exercised += 1;
    }
    assert!(exercised >= 25, "only {exercised} of 40 rounds did something; the test is too weak");
}

/// SF7: makes `path` unreadable until dropped, so the fixture can still clean up.
struct Unreadable(PathBuf);

impl Unreadable {
    fn new(path: PathBuf) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        Self(path)
    }
}

impl Drop for Unreadable {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
    }
}

/// An error that names `name` (the item copyfile could not copy), not the tree.
fn names_item(error: &Option<OpError>, name: &str) -> bool {
    matches!(error, Some(OpError::Io(path, _)) if path.file_name().is_some_and(|n| n == name))
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

#[test]
fn copying_a_folder_with_an_unreadable_item_fails_and_names_it() {
    let f = Fixture::new("copy-unreadable");
    f.file("src/tree/a.txt", "a");
    f.file("src/tree/secret.txt", "s");
    let dest = f.dir("dest");
    let secret = Unreadable::new(f.path("src/tree/secret.txt"));
    let out = f.run(Request::Copy { paths: paths(vec![f.path("src/tree")]), into: dest.clone() });
    assert!(names_item(&out.error, "secret.txt"), "{:?}", out.error);
    assert!(entries(&dest).is_empty(), "no partial copy or stage is left: {:?}", entries(&dest));
    assert!(out.record.steps.is_empty(), "nothing to undo");
    drop(secret);
    assert_eq!(f.snapshot().get("src/tree/secret.txt").map(String::as_str), Some("s"));
}

#[test]
fn duplicating_a_folder_with_an_unreadable_item_fails_and_names_it() {
    let f = Fixture::new("duplicate-unreadable");
    f.file("tree/a.txt", "a");
    f.file("tree/secret.txt", "s");
    let secret = Unreadable::new(f.path("tree/secret.txt"));
    let out = f.run(Request::Duplicate { paths: paths(vec![f.path("tree")]) });
    assert!(names_item(&out.error, "secret.txt"), "{:?}", out.error);
    drop(secret);
    assert_eq!(entries(&f.root), [".trash", "tree"], "no half copy beside it");
}

#[test]
fn a_cross_volume_move_of_a_folder_with_an_unreadable_item_keeps_the_source() {
    let f = Fixture::new("move-unreadable");
    f.file("src/tree/a.txt", "a");
    f.file("src/tree/secret.txt", "s");
    let dest = f.dir("dest");
    let secret = Unreadable::new(f.path("src/tree/secret.txt"));
    FORCE_CROSS_DEVICE.set(true);
    let out = f.run(Request::Move { paths: paths(vec![f.path("src/tree")]), into: dest.clone() });
    FORCE_CROSS_DEVICE.set(false);
    assert!(names_item(&out.error, "secret.txt"), "{:?}", out.error);
    assert!(entries(&dest).is_empty(), "{:?}", entries(&dest));
    drop(secret);
    let snapshot = f.snapshot();
    assert_eq!(snapshot.get("src/tree/secret.txt").map(String::as_str), Some("s"), "the item is not lost");
    assert_eq!(snapshot.get("src/tree/a.txt").map(String::as_str), Some("a"));
}

#[test]
fn undoing_a_cross_volume_move_of_a_folder_with_an_unreadable_item_keeps_it_in_place() {
    // Undo moves back without a job (`move_item`); across volumes that is a copy too.
    let f = Fixture::new("undo-move-unreadable");
    f.file("dest/tree/a.txt", "a");
    f.file("dest/tree/secret.txt", "s");
    f.dir("src");
    let record = Record {
        locked: Vec::new(),
        label: "Move “tree” to dest".into(),
        steps: vec![Step::Moved {
            from: f.path("src/tree"),
            to: f.path("dest/tree"),
            identity: FileIdentity::of(&f.path("dest/tree")).ok(),
        }],
    };
    let secret = Unreadable::new(f.path("dest/tree/secret.txt"));
    FORCE_CROSS_DEVICE.set(true);
    let result = undo(&record, &f.trash);
    FORCE_CROSS_DEVICE.set(false);
    assert!(names_item(&result.as_ref().err().cloned(), "secret.txt"), "{result:?}");
    assert!(entries(&f.path("src")).is_empty(), "{:?}", entries(&f.path("src")));
    drop(secret);
    assert_eq!(f.snapshot().get("dest/tree/secret.txt").map(String::as_str), Some("s"), "the item is not lost");
}

#[test]
fn copying_into_a_read_only_folder_fails() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("copy-read-only");
    f.file("src/tree/a.txt", "a");
    let dest = f.dir("dest");
    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o555)).unwrap();
    let out = f.run(Request::Copy { paths: paths(vec![f.path("src/tree")]), into: dest.clone() });
    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(out.error, Some(OpError::Io(..))), "{:?}", out.error);
    assert!(out.record.steps.is_empty(), "no copy is claimed");
    assert!(entries(&dest).is_empty(), "{:?}", entries(&dest));
}

#[test]
fn moving_across_volumes_copies_then_removes_the_source() {
    let f = Fixture::new("cross");
    f.file("src/tree/a.txt", "a");
    f.file("src/tree/sub/b.txt", "b");
    let before = f.snapshot();
    FORCE_CROSS_DEVICE.set(true);
    let out = f.run(Request::Move { paths: paths(vec![f.path("src/tree")]), into: f.dir("dest") });
    let undone = undo(&out.record, &f.trash);
    FORCE_CROSS_DEVICE.set(false);
    ok(&out);
    undone.expect("undo across volumes");
    let after_undo = f.snapshot();
    assert_eq!(after_undo.get("src/tree/sub/b.txt").map(String::as_str), Some("b"));
    assert!(!after_undo.keys().any(|k| k.starts_with("dest/tree")), "the moved copy went back");
    assert_eq!(after_undo.into_iter().filter(|(k, _)| k != "dest").collect::<BTreeMap<_, _>>(), before);
}

// ----- job engine -----

#[derive(Default)]
struct EventState {
    events: Vec<JobEvent>,
    terminal: bool,
}

struct EventLog {
    state: Mutex<EventState>,
    cv: Condvar,
}

impl EventLog {
    fn new() -> Self {
        Self { state: Mutex::new(EventState::default()), cv: Condvar::new() }
    }

    fn push(&self, event: JobEvent) {
        let mut state = self.state.lock().unwrap();
        if matches!(event, JobEvent::Terminal { .. }) {
            state.terminal = true;
        }
        state.events.push(event);
        self.cv.notify_all();
    }

    fn wait_for(&self, predicate: impl Fn(&JobEvent) -> bool) -> JobEvent {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(event) = state.events.iter().find(|event| predicate(event)) {
                return event.clone();
            }
            assert!(!state.terminal, "terminal before the expected event: {:?}", state.events);
            let now = Instant::now();
            assert!(now < deadline, "timed out waiting; events: {:?}", state.events);
            let (next, _) = self.cv.wait_timeout(state, deadline - now).unwrap();
            state = next;
        }
    }

    fn terminal(&self) -> Arc<Outcome> {
        match self.wait_for(|event| matches!(event, JobEvent::Terminal { .. })) {
            JobEvent::Terminal { outcome, .. } => outcome,
            _ => unreachable!(),
        }
    }

    fn events(&self) -> Vec<JobEvent> {
        self.state.lock().unwrap().events.clone()
    }
}

struct Harness {
    job: Job,
    log: Arc<EventLog>,
}

impl Harness {
    fn terminal(&self) -> Arc<Outcome> {
        self.log.terminal()
    }
}

#[derive(Default)]
struct GateState {
    reached: bool,
    released: bool,
}

struct Gate {
    state: Mutex<GateState>,
    cv: Condvar,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(GateState::default()), cv: Condvar::new() })
    }

    fn reach(&self) {
        let mut state = self.state.lock().unwrap();
        state.reached = true;
        self.cv.notify_all();
        while !state.released {
            state = self.cv.wait(state).unwrap();
        }
    }

    fn wait_reached(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut state = self.state.lock().unwrap();
        while !state.reached {
            let now = Instant::now();
            assert!(now < deadline, "the transfer never reached the test gate");
            let (next, _) = self.cv.wait_timeout(state, deadline - now).unwrap();
            state = next;
        }
    }

    fn release(&self) {
        let mut state = self.state.lock().unwrap();
        state.released = true;
        self.cv.notify_all();
    }
}

fn gate_hook(gate: &Arc<Gate>) -> Arc<dyn Fn() + Send + Sync> {
    let gate = gate.clone();
    Arc::new(move || gate.reach())
}

fn job_options(hooks: TestHooks) -> JobOptions {
    JobOptions { progress_interval: Duration::ZERO, hooks: Some(hooks), ..Default::default() }
}

impl Fixture {
    fn start_plan(&self, plan: Plan, options: JobOptions) -> Harness {
        let log = Arc::new(EventLog::new());
        let sink = log.clone();
        let job = Job::spawn(plan, options, Arc::new(FolderTrash(self.path(".trash"))), move |event| sink.push(event))
            .expect("spawn job");
        Harness { job, log }
    }

    fn start(&self, request: Request, options: JobOptions) -> Harness {
        self.start_plan(plan(request).expect("plan"), options)
    }
}

fn stage_container(f: &Fixture, dir: &str) -> PathBuf {
    std::fs::read_dir(f.path(dir))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.file_name().is_some_and(|name| name.to_string_lossy().starts_with(".crow-partial-")))
        .expect("a staging container")
}

#[test]
fn a_paused_copy_resumes_the_staged_transfer() {
    let f = Fixture::new("job-pause");
    let data = vec![b'x'; 8 * 1024 * 1024];
    f.file_bytes("src/big.bin", &data);
    let dest = f.dir("dest");
    let gate = Gate::new();
    let options =
        job_options(TestHooks { on_first_bytes: Some(gate_hook(&gate)), no_clone: true, ..Default::default() });
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/big.bin")]), into: dest.clone() }).unwrap();
    let harness = f.start_plan(planned, options);

    gate.wait_reached();
    assert!(harness.job.pause(), "a transfer accepts a pause");
    gate.release();
    let ack = harness.log.wait_for(|event| matches!(event, JobEvent::PauseAcknowledged { .. }));
    let paused_bytes = match ack {
        JobEvent::PauseAcknowledged { progress, .. } => progress.done_bytes,
        _ => unreachable!(),
    };
    assert!(paused_bytes > 0 && paused_bytes < data.len() as u64, "paused inside the transfer: {paused_bytes}");

    let stage = stage_container(&f, "dest");
    let staged = std::fs::metadata(stage.join("item")).unwrap().len();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(std::fs::metadata(stage.join("item")).unwrap().len(), staged, "bytes stay put while paused");
    assert!(!dest.join("big.bin").exists(), "the target is untouched while paused");

    harness.job.resume();
    let outcome = harness.terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(!outcome.cancelled);
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), data);
    assert_eq!(
        harness.log.events().iter().filter(|event| matches!(event, JobEvent::Terminal { .. })).count(),
        1,
        "exactly one terminal outcome"
    );
    assert!(
        !std::fs::read_dir(&dest)
            .unwrap()
            .any(|entry| { entry.unwrap().file_name().to_string_lossy().starts_with(".crow-partial-") }),
        "the stage is removed after commit"
    );
}

#[test]
fn a_paused_copy_cancels_and_removes_only_its_stage() {
    let f = Fixture::new("job-pause-cancel");
    let data = vec![b'y'; 8 * 1024 * 1024];
    f.file_bytes("src/big.bin", &data);
    let dest = f.dir("dest");
    let gate = Gate::new();
    let options =
        job_options(TestHooks { on_first_bytes: Some(gate_hook(&gate)), no_clone: true, ..Default::default() });
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/big.bin")]), into: dest.clone() }).unwrap();
    let harness = f.start_plan(planned, options);

    gate.wait_reached();
    assert!(harness.job.pause());
    gate.release();
    harness.log.wait_for(|event| matches!(event, JobEvent::PauseAcknowledged { .. }));
    harness.job.cancel();
    let outcome = harness.terminal();
    assert!(outcome.cancelled, "{outcome:?}");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.record.steps.is_empty());
    assert!(!dest.join("big.bin").exists());
    assert!(
        !std::fs::read_dir(&dest)
            .unwrap()
            .any(|entry| { entry.unwrap().file_name().to_string_lossy().starts_with(".crow-partial-") }),
        "the stage is gone"
    );
    assert_eq!(std::fs::read(f.path("src/big.bin")).unwrap(), data, "the source is untouched");
}

#[test]
fn a_late_conflict_wait_is_keyed_and_current() {
    let f = Fixture::new("job-late");
    f.file("src/a.txt", "new");
    let dest = f.dir("dest");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    f.file("dest/a.txt", "occupied");
    let harness = f.start_plan(planned, JobOptions { progress_interval: Duration::ZERO, ..Default::default() });

    let event = harness.log.wait_for(|event| matches!(event, JobEvent::Conflict { .. }));
    let conflict = match event {
        JobEvent::Conflict(conflict) => conflict,
        _ => unreachable!(),
    };
    assert_eq!(conflict.reason, ConflictReason::Appeared);
    assert_eq!(conflict.target, dest.join("a.txt"));
    assert_eq!(f.snapshot()["dest/a.txt"], "occupied", "the occupant is untouched while waiting");
    assert!(!harness.job.resolve(ConflictKey { attempt: 999, ..conflict.key }, Resolution::Skip, false));
    assert!(harness.job.resolve(conflict.key, Resolution::KeepBoth, false));

    let outcome = harness.terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(f.snapshot()["dest/a.txt"], "occupied");
    assert_eq!(f.snapshot()["dest/a 2.txt"], "new");
}

#[test]
fn resolving_for_an_old_attempt_is_a_no_op() {
    let f = Fixture::new("job-stale");
    f.file("src/a.txt", "new");
    f.file("dest/a.txt", "old");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: f.dir("dest") }).unwrap();
    let harness = f.start_plan(planned, JobOptions { progress_interval: Duration::ZERO, ..Default::default() });
    let first = match harness.log.wait_for(|event| matches!(event, JobEvent::Conflict { .. })) {
        JobEvent::Conflict(conflict) => conflict,
        _ => unreachable!(),
    };
    // Replace the occupant, then answer the old attempt: the engine must notice
    // the change and ask again rather than trash the new occupant.
    f.file("dest/a.txt", "different");
    assert!(harness.job.resolve(first.key, Resolution::Replace, false));
    let second = match harness
        .log
        .wait_for(|event| matches!(event, JobEvent::Conflict(conflict) if conflict.reason == ConflictReason::Changed))
    {
        JobEvent::Conflict(conflict) => conflict,
        _ => unreachable!(),
    };
    assert_ne!(second.key, first.key);
    assert!(!harness.job.resolve(first.key, Resolution::Skip, false), "the old key is stale");
    assert!(harness.job.resolve(second.key, Resolution::Skip, false));
    let outcome = harness.terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(f.snapshot()["dest/a.txt"], "different", "the new occupant is preserved");
    assert_eq!(f.snapshot()["src/a.txt"], "new");
}

#[test]
fn an_approved_target_replaced_while_paused_reopens_the_conflict() {
    let f = Fixture::new("job-approved-changed");
    f.file("src/a.txt", "new");
    let dest = f.dir("dest");
    f.file("dest/a.txt", "old");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    let gate = Gate::new();
    let mut options =
        job_options(TestHooks { after_stage: Some(gate_hook(&gate)), no_clone: true, ..Default::default() });
    options.resolutions.insert(dest.join("a.txt"), Resolution::Replace);
    let harness = f.start_plan(planned, options);

    gate.wait_reached();
    assert!(harness.job.pause());
    gate.release();
    harness.log.wait_for(|event| matches!(event, JobEvent::PauseAcknowledged { .. }));
    std::fs::remove_file(dest.join("a.txt")).unwrap();
    f.file("dest/a.txt", "new occupant");
    harness.job.resume();

    let conflict = match harness
        .log
        .wait_for(|event| matches!(event, JobEvent::Conflict(conflict) if conflict.reason == ConflictReason::Changed))
    {
        JobEvent::Conflict(conflict) => conflict,
        _ => unreachable!(),
    };
    assert!(harness.job.resolve(conflict.key, Resolution::Skip, false));
    let outcome = harness.terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.record.steps.is_empty(), "the old approval was discarded, not applied");
    assert_eq!(conflict.source, f.path("src/a.txt"), "the conflict names the original source, not its stage");
    assert_eq!(f.snapshot()["dest/a.txt"], "new occupant");
    assert!(!f.snapshot().contains_key("dest/a 2.txt"));
}

#[test]
fn a_cancel_during_final_placement_keeps_the_committed_step() {
    let f = Fixture::new("job-cancel-commit");
    f.file("src/a.txt", "a");
    let dest = f.dir("dest");
    let gate = Gate::new();
    let options = job_options(TestHooks { before_commit: Some(gate_hook(&gate)), ..Default::default() });
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    let harness = f.start_plan(planned, options);
    gate.wait_reached();
    harness.job.cancel();
    gate.release();
    let outcome = harness.terminal();
    assert!(outcome.cancelled, "{outcome:?}");
    assert_eq!(outcome.record.steps.len(), 1, "the placement finished its journal step");
    assert_eq!(f.snapshot()["dest/a.txt"], "a");
}

#[test]
fn keep_both_retries_a_collision() {
    let f = Fixture::new("job-keep-both-race");
    f.file("src/a.txt", "new");
    let dest = f.dir("dest");
    f.file("dest/a.txt", "old");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    let gate = Gate::new();
    let mut options = job_options(TestHooks { before_commit: Some(gate_hook(&gate)), ..Default::default() });
    options.resolutions.insert(dest.join("a.txt"), Resolution::KeepBoth);
    let harness = f.start_plan(planned, options);
    gate.wait_reached();
    f.file("dest/a 2.txt", "raced");
    gate.release();
    let outcome = harness.terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(f.snapshot()["dest/a.txt"], "old");
    assert_eq!(f.snapshot()["dest/a 2.txt"], "raced");
    assert_eq!(f.snapshot()["dest/a 3.txt"], "new");
}

fn xattrs(path: &Path) -> String {
    String::from_utf8_lossy(&std::process::Command::new("/usr/bin/xattr").arg("-l").arg(path).output().unwrap().stdout)
        .into_owned()
}

fn acl(path: &Path) -> String {
    String::from_utf8_lossy(&std::process::Command::new("/bin/ls").arg("-led").arg(path).output().unwrap().stdout)
        .into_owned()
}

#[test]
fn metadata_xattrs_and_acl_survive_both_copy_paths() {
    use std::os::unix::fs::MetadataExt;
    let f = Fixture::new("job-metadata");
    let tree = f.dir("src/tree");
    f.file("src/tree/meta.txt", "metadata");
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    f.file("src/tree/sub/deep.txt", "deep");
    std::os::unix::fs::symlink("/nonexistent/crow-target", tree.join("dangling")).unwrap();
    let meta = tree.join("meta.txt");
    assert!(
        std::process::Command::new("/usr/bin/xattr")
            .args(["-w", "user.crow-test", "hello", meta.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow read", meta.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    let source_meta = std::fs::metadata(&meta).unwrap();

    for (dest, no_clone) in [("dest-clone", false), ("dest-noclone", true)] {
        let out = f
            .start(
                Request::Copy { paths: paths(vec![tree.clone()]), into: f.dir(dest) },
                job_options(TestHooks { no_clone, ..Default::default() }),
            )
            .terminal();
        assert!(out.error.is_none(), "{dest}: {:?}", out.error);
        let copy = f.path(&format!("{dest}/tree/meta.txt"));
        let copied = std::fs::metadata(&copy).unwrap();
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "metadata");
        assert_eq!(copied.mtime(), source_meta.mtime());
        assert_eq!(copied.mtime_nsec(), source_meta.mtime_nsec());
        assert_eq!(copied.mode(), source_meta.mode());
        assert!(xattrs(&copy).contains("user.crow-test: hello"), "{dest}: {}", xattrs(&copy));
        assert!(acl(&copy).contains("everyone allow read"), "{dest}: {}", acl(&copy));
        assert!(std::fs::symlink_metadata(f.path(&format!("{dest}/tree/dangling"))).unwrap().file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(f.path(&format!("{dest}/tree/dangling"))).unwrap(),
            Path::new("/nonexistent/crow-target")
        );
    }
}

#[test]
fn a_cross_volume_move_keeps_late_nested_writes_recoverable() {
    let f = Fixture::new("source-race");
    f.file("src/tree/dir/original.txt", "original");
    let late = f.path("src/tree/dir/late.txt");
    let dest = f.dir("dest");
    let options = job_options(TestHooks {
        force_cross_device: true,
        before_source_retire: Some(Arc::new(move || std::fs::write(&late, "only copy").unwrap())),
        ..Default::default()
    });
    let outcome = f.start(Request::Move { paths: paths(vec![f.path("src/tree")]), into: dest }, options).terminal();
    ok(&outcome);
    assert!(!f.path("src/tree").exists(), "the original is in the Trash");
    assert!(!f.path("dest/tree/dir/late.txt").exists(), "the file arrived after staging");
    let retired = std::fs::read_dir(f.path(".trash")).unwrap().next().unwrap().unwrap().path();
    assert_eq!(std::fs::read(retired.join("dir/late.txt")).unwrap(), b"only copy");

    f.file("dest/tree/dir/original.txt", "edited after the move");
    FORCE_CROSS_DEVICE.set(true);
    let undone = undo(&outcome.record, &f.trash).unwrap();
    assert_eq!(std::fs::read(f.path("src/tree/dir/original.txt")).unwrap(), b"edited after the move");
    assert!(!f.path("dest/tree").exists());

    f.file("src/tree/dir/original.txt", "edited after undo");
    undo(&undone, &f.trash).unwrap();
    FORCE_CROSS_DEVICE.set(false);
    assert_eq!(std::fs::read(f.path("dest/tree/dir/original.txt")).unwrap(), b"edited after undo");
    assert!(!f.path("src/tree").exists());
    assert_eq!(std::fs::read(retired.join("dir/late.txt")).unwrap(), b"only copy");
    assert_eq!(entries(&f.path(".trash")).len(), 3, "all retired versions are recoverable");
}

#[test]
fn a_cross_volume_move_keeps_the_destination_when_the_source_cannot_be_trashed() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("job-source-kept");
    f.file("src/tree/a.txt", "a");
    let dest = f.dir("dest");
    let gate = Gate::new();
    let options = job_options(TestHooks {
        force_cross_device: true,
        before_source_retire: Some(gate_hook(&gate)),
        no_clone: true,
        ..Default::default()
    });
    let planned = plan(Request::Move { paths: paths(vec![f.path("src/tree")]), into: dest.clone() }).unwrap();
    let harness = f.start_plan(planned, options);
    gate.wait_reached();
    std::fs::set_permissions(f.path("src"), std::fs::Permissions::from_mode(0o555)).unwrap();
    gate.release();
    let outcome = harness.terminal();
    std::fs::set_permissions(f.path("src"), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(outcome.error, Some(OpError::SourceKept { .. })), "{:?}", outcome.error);
    assert_eq!(f.snapshot()["dest/tree/a.txt"], "a", "the complete destination stays");
    assert_eq!(std::fs::read(f.path("src/tree/a.txt")).unwrap(), b"a", "the complete original stays");
    assert!(
        matches!(outcome.record.steps.as_slice(), [Step::Created(target, Some(_))] if *target == dest.join("tree"))
    );
    undo(&outcome.record, &f.trash).unwrap();
    assert!(!f.path("dest/tree").exists(), "the partial record is undoable");
}

#[test]
fn a_failed_placement_restores_the_old_target() {
    let f = Fixture::new("job-restore");
    f.file("src/a.txt", "new");
    let dest = f.dir("dest");
    f.file("dest/a.txt", "old");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    let gate = Gate::new();
    let mut options =
        job_options(TestHooks { after_replace_trash: Some(gate_hook(&gate)), no_clone: true, ..Default::default() });
    options.resolutions.insert(dest.join("a.txt"), Resolution::Replace);
    let harness = f.start_plan(planned, options);
    gate.wait_reached();
    let stage = stage_container(&f, "dest");
    std::fs::remove_file(stage.join("item")).unwrap();
    gate.release();
    let outcome = harness.terminal();
    assert!(outcome.error.is_some(), "the placement failed");
    assert!(outcome.record.steps.is_empty(), "a fully restored replacement has no step");
    assert_eq!(f.snapshot()["dest/a.txt"], "old", "the old target is back");
    assert!(
        !std::fs::read_dir(&dest)
            .unwrap()
            .any(|entry| { entry.unwrap().file_name().to_string_lossy().starts_with(".crow-partial-") })
    );
}

#[test]
fn a_blocked_restore_keeps_the_recoverable_trash_step() {
    let f = Fixture::new("job-restore-blocked");
    f.file("src/a.txt", "new");
    let dest = f.dir("dest");
    f.file("dest/a.txt", "old");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    let gate = Gate::new();
    let mut options =
        job_options(TestHooks { after_replace_trash: Some(gate_hook(&gate)), no_clone: true, ..Default::default() });
    options.resolutions.insert(dest.join("a.txt"), Resolution::Replace);
    let harness = f.start_plan(planned, options);
    gate.wait_reached();
    f.file("dest/a.txt", "new occupant");
    gate.release();
    let outcome = harness.terminal();
    let (trashed, original) = match &outcome.error {
        Some(OpError::RestoreBlocked { target, trashed, .. }) => (trashed.clone(), target.clone()),
        other => panic!("expected a blocked restore, got {other:?}"),
    };
    assert_eq!(original, dest.join("a.txt"));
    assert_eq!(f.snapshot()["dest/a.txt"], "new occupant", "the new occupant is preserved");
    assert_eq!(std::fs::read_to_string(&trashed).unwrap(), "old", "the old target is recoverable");
    assert!(
        matches!(outcome.record.steps.as_slice(), [Step::Trashed { original: o, trashed: t, identity: Some(_) }] if *o == original && *t == trashed)
    );
}

#[test]
fn a_same_volume_move_replaces_and_undoes() {
    let f = Fixture::new("job-move-replace");
    f.file("src/a.txt", "new");
    let dest = f.dir("dest");
    f.file("dest/a.txt", "old");
    let before = f.snapshot();
    let planned = plan(Request::Move { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    let mut options = JobOptions { progress_interval: Duration::ZERO, ..Default::default() };
    options.resolutions.insert(dest.join("a.txt"), Resolution::Replace);
    let outcome = f.start_plan(planned, options).terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(!f.path("src/a.txt").exists());
    assert_eq!(f.snapshot()["dest/a.txt"], "new");
    assert!(
        matches!(
            outcome.record.steps.as_slice(),
            [Step::Trashed { .. }, Step::Moved { from, to, identity: Some(_) }] if *from == f.path("src/a.txt") && *to == dest.join("a.txt")
        ),
        "{:?}",
        outcome.record.steps
    );
    undo(&outcome.record, &f.trash).unwrap();
    assert_eq!(f.snapshot(), before);
}

#[test]
fn cancel_after_replace_trash_still_places_and_records() {
    let f = Fixture::new("job-cancel-replace");
    f.file("src/a.txt", "new");
    let dest = f.dir("dest");
    f.file("dest/a.txt", "old");
    let before = f.snapshot();
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    let gate = Gate::new();
    let mut options =
        job_options(TestHooks { after_replace_trash: Some(gate_hook(&gate)), no_clone: true, ..Default::default() });
    options.resolutions.insert(dest.join("a.txt"), Resolution::Replace);
    let harness = f.start_plan(planned, options);
    gate.wait_reached();
    harness.job.cancel();
    gate.release();
    let outcome = harness.terminal();
    assert!(outcome.cancelled, "{outcome:?}");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.record.steps.len(), 2, "trash and placement both finished: {:?}", outcome.record.steps);
    assert_eq!(f.snapshot()["dest/a.txt"], "new");
    undo(&outcome.record, &f.trash).unwrap();
    assert_eq!(f.snapshot(), before);
}

#[test]
fn apply_to_all_answers_later_conflicts() {
    let f = Fixture::new("job-apply-all");
    f.file("src/a.txt", "A");
    f.file("src/b.txt", "B");
    let dest = f.dir("dest");
    f.file("dest/a.txt", "old A");
    f.file("dest/b.txt", "old B");
    let planned =
        plan(Request::Copy { paths: paths(vec![f.path("src/a.txt"), f.path("src/b.txt")]), into: dest.clone() })
            .unwrap();
    let harness = f.start_plan(planned, JobOptions { progress_interval: Duration::ZERO, ..Default::default() });
    let first = match harness.log.wait_for(|event| matches!(event, JobEvent::Conflict { .. })) {
        JobEvent::Conflict(conflict) => conflict,
        _ => unreachable!(),
    };
    assert!(harness.job.resolve(first.key, Resolution::Replace, true));
    let auto =
        match harness.log.wait_for(|event| matches!(event, JobEvent::Conflict(conflict) if conflict.auto.is_some())) {
            JobEvent::Conflict(conflict) => conflict,
            _ => unreachable!(),
        };
    assert_eq!(auto.auto, Some(Resolution::Replace));
    assert_eq!(auto.policy, Some(Resolution::Replace));
    let outcome = harness.terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(f.snapshot()["dest/a.txt"], "A");
    assert_eq!(f.snapshot()["dest/b.txt"], "B");
    assert_eq!(outcome.record.steps.len(), 4, "trash + create for each item");
    undo(&outcome.record, &f.trash).unwrap();
    assert_eq!(f.snapshot()["dest/a.txt"], "old A");
    assert_eq!(f.snapshot()["dest/b.txt"], "old B");
}

#[test]
fn cancelling_after_one_commit_leaves_an_undoable_prefix() {
    let f = Fixture::new("job-prefix");
    f.file("src/a.txt", "A");
    f.file("src/b.txt", "B");
    let dest = f.dir("dest");
    let gate = Gate::new();
    let options = job_options(TestHooks { after_commit: Some(gate_hook(&gate)), no_clone: true, ..Default::default() });
    let planned =
        plan(Request::Copy { paths: paths(vec![f.path("src/a.txt"), f.path("src/b.txt")]), into: dest.clone() })
            .unwrap();
    let harness = f.start_plan(planned, options);
    gate.wait_reached();
    harness.job.cancel();
    gate.release();
    let outcome = harness.terminal();
    assert!(outcome.cancelled);
    assert_eq!(outcome.record.steps.len(), 1);
    assert_eq!(f.snapshot().get("dest/a.txt").map(String::as_str), Some("A"));
    assert!(!f.snapshot().contains_key("dest/b.txt"));
    undo(&outcome.record, &f.trash).unwrap();
    assert!(!f.path("dest/a.txt").exists(), "the committed prefix is undoable");
}

#[test]
fn a_source_change_while_paused_fails_before_the_target_is_touched() {
    let f = Fixture::new("job-source-changed");
    f.file("src/a.txt", "one");
    let dest = f.dir("dest");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    let gate = Gate::new();
    let options = job_options(TestHooks { after_stage: Some(gate_hook(&gate)), no_clone: true, ..Default::default() });
    let harness = f.start_plan(planned, options);
    gate.wait_reached();
    assert!(harness.job.pause());
    gate.release();
    harness.log.wait_for(|event| matches!(event, JobEvent::PauseAcknowledged { .. }));
    f.file("src/a.txt", "one and a half");
    harness.job.resume();
    let outcome = harness.terminal();
    assert!(matches!(outcome.error, Some(OpError::SourceChanged(_))), "{:?}", outcome.error);
    assert!(!f.snapshot().contains_key("dest/a.txt"));
    assert!(outcome.record.steps.is_empty());
    assert!(
        !std::fs::read_dir(&dest)
            .unwrap()
            .any(|entry| { entry.unwrap().file_name().to_string_lossy().starts_with(".crow-partial-") })
    );
}

#[test]
fn progress_never_goes_backwards() {
    let f = Fixture::new("job-progress-monotonic");
    let a = f.file_bytes("src/tree/a.bin", &vec![b'z'; 4 * 1024 * 1024]);
    f.file_bytes("src/tree/b.bin", &vec![b'z'; 4 * 1024 * 1024]);
    assert!(
        std::process::Command::new("/usr/bin/xattr")
            .args(["-w", "user.crow-test", "hello", a.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    let dest = f.dir("dest");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/tree")]), into: dest }).unwrap();
    let harness = f.start_plan(planned, job_options(TestHooks { no_clone: true, ..Default::default() }));
    let outcome = harness.terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let mut last = 0;
    for event in harness.log.events() {
        if let JobEvent::Progress { progress, .. } = event {
            assert!(progress.done_bytes >= last, "progress went backwards: {last} -> {}", progress.done_bytes);
            last = progress.done_bytes;
        }
    }
    assert_eq!(last, 8 * 1024 * 1024);
}

#[test]
fn a_case_folded_target_is_a_conflict() {
    let f = Fixture::new("job-case-fold");
    f.file("src/a.txt", "new");
    let dest = f.dir("dest");
    f.file("dest/A.txt", "old");
    if !dest.join("a.txt").exists() {
        eprintln!("the test volume is case-sensitive; skipping the case-folded alias");
        return;
    }
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    assert!(planned.items[0].conflict, "the case-folded name is taken");
    let mut options = JobOptions { progress_interval: Duration::ZERO, ..Default::default() };
    options.resolutions.insert(dest.join("a.txt"), Resolution::KeepBoth);
    let outcome = f.start_plan(planned, options).terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(f.snapshot()["dest/A.txt"], "old");
    assert_eq!(f.snapshot()["dest/a 2.txt"], "new");
}

#[test]
fn a_dangling_symlink_is_copied_as_a_link() {
    let f = Fixture::new("job-dangling");
    let src = f.dir("src");
    std::os::unix::fs::symlink("/nonexistent/crow-target", src.join("link")).unwrap();
    let out = f
        .start(
            Request::Copy { paths: paths(vec![src]), into: f.dir("dest") },
            job_options(TestHooks { no_clone: true, ..Default::default() }),
        )
        .terminal();
    assert!(out.error.is_none(), "{:?}", out.error);
    let copied = f.path("dest/src/link");
    assert!(std::fs::symlink_metadata(&copied).unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read_link(copied).unwrap(), Path::new("/nonexistent/crow-target"));
}

#[test]
fn duplicate_basenames_are_planned_as_conflicts_and_duplicates_get_unique_names() {
    let f = Fixture::new("job-duplicates");
    f.file("one/a.txt", "1");
    f.file("two/a.txt", "2");
    let dest = f.dir("dest");
    let planned =
        plan(Request::Copy { paths: paths(vec![f.path("one/a.txt"), f.path("two/a.txt")]), into: dest.clone() })
            .unwrap();
    assert_eq!(planned.items[0].target, dest.join("a.txt"));
    assert_eq!(planned.items[1].target, dest.join("a.txt"));
    assert!(!planned.items[0].conflict);
    assert!(planned.items[1].conflict);
    let mut options = JobOptions { progress_interval: Duration::ZERO, ..Default::default() };
    options.resolutions.insert(dest.join("a.txt"), Resolution::KeepBoth);
    let outcome = f.start_plan(planned, options).terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(f.snapshot()["dest/a.txt"], "1");
    assert_eq!(f.snapshot()["dest/a 2.txt"], "2");

    let planned = plan(Request::Duplicate { paths: paths(vec![f.path("one/a.txt"), f.path("two/a.txt")]) }).unwrap();
    assert_eq!(planned.items[0].target, f.path("one/a copy.txt"));
    assert_eq!(planned.items[1].target, f.path("two/a copy.txt"));
    let outcome =
        f.start_plan(planned, JobOptions { progress_interval: Duration::ZERO, ..Default::default() }).terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(f.path("one/a copy.txt").exists());
    assert!(f.path("two/a copy.txt").exists());
}

#[test]
fn nesting_through_a_symlink_is_refused() {
    let f = Fixture::new("job-nested-link");
    f.dir("root/sub");
    std::os::unix::fs::symlink(f.path("root"), f.path("root/link")).unwrap();
    assert!(matches!(
        plan(Request::Copy { paths: paths(vec![f.path("root")]), into: f.path("root/link/sub") }),
        Err(OpError::IntoItself(_))
    ));
    assert!(matches!(
        plan(Request::Copy { paths: paths(vec![f.path("root")]), into: f.path("root/sub/nope") }),
        Err(OpError::Io(..))
    ));
}

#[test]
fn a_symlinked_parent_counts_as_the_same_folder() {
    let f = Fixture::new("job-parent-link");
    f.file("root/a.txt", "a");
    std::os::unix::fs::symlink(f.path("root"), f.path("link")).unwrap();

    let planned = plan(Request::Move { paths: paths(vec![f.path("root/a.txt")]), into: f.path("link") }).unwrap();
    assert!(planned.items.is_empty(), "moving through a symlinked parent is already there: {:?}", planned.items);

    let out = f
        .start(
            Request::Copy { paths: paths(vec![f.path("root/a.txt")]), into: f.path("link") },
            job_options(TestHooks { no_clone: true, ..Default::default() }),
        )
        .terminal();
    assert!(out.error.is_none(), "{:?}", out.error);
    assert_eq!(std::fs::read_to_string(f.path("root/a.txt")).unwrap(), "a");
    assert_eq!(
        std::fs::read_to_string(f.path("root/a copy.txt")).unwrap(),
        "a",
        "the copy uses Duplicate naming, not a conflict"
    );
    assert!(!f.path("root/a 2.txt").exists());
}

#[test]
fn a_cancelled_plan_stops_measuring() {
    let f = Fixture::new("job-plan-cancel");
    for i in 0..100 {
        f.file(&format!("src/{i}.txt"), "x");
    }
    let cancel = AtomicBool::new(true);
    assert!(matches!(
        plan_cancellable(Request::Copy { paths: paths(vec![f.path("src")]), into: f.dir("dest") }, &cancel),
        Err(OpError::Cancelled)
    ));
}

#[test]
fn pause_is_unavailable_while_waiting_on_a_conflict() {
    let f = Fixture::new("job-pause-conflict");
    f.file("src/a.txt", "new");
    f.file("dest/a.txt", "old");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: f.path("dest") }).unwrap();
    let harness = f.start_plan(planned, JobOptions { progress_interval: Duration::ZERO, ..Default::default() });
    let conflict = match harness.log.wait_for(|event| matches!(event, JobEvent::Conflict { .. })) {
        JobEvent::Conflict(conflict) => conflict,
        _ => unreachable!(),
    };
    assert!(!harness.job.pause(), "Pause is unavailable while a conflict waits");
    assert!(harness.job.resolve(conflict.key, Resolution::Skip, false));
    harness.terminal();
}

#[test]
fn a_clone_acknowledges_pause_after_the_clone() {
    let f = Fixture::new("job-clone-pause");
    f.file("src/a.txt", "clone me");
    let dest = f.dir("dest");
    let gate = Gate::new();
    let options = job_options(TestHooks { after_stage: Some(gate_hook(&gate)), ..Default::default() });
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    let harness = f.start_plan(planned, options);
    gate.wait_reached();
    assert!(harness.job.pause());
    gate.release();
    let ack = harness.log.wait_for(|event| matches!(event, JobEvent::PauseAcknowledged { .. }));
    let done = match ack {
        JobEvent::PauseAcknowledged { progress, .. } => progress.done_bytes,
        _ => unreachable!(),
    };
    assert_eq!(done, 8, "the clone is complete before the pause is acknowledged");
    assert!(!dest.join("a.txt").exists(), "the clone is still staged");
    harness.job.resume();
    let outcome = harness.terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"clone me");
}

#[test]
fn cancelling_while_a_conflict_waits_leaves_the_target_alone() {
    let f = Fixture::new("job-cancel-conflict");
    f.file("src/a.txt", "new");
    f.file("dest/a.txt", "old");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: f.path("dest") }).unwrap();
    let harness = f.start_plan(planned, JobOptions { progress_interval: Duration::ZERO, ..Default::default() });
    harness.log.wait_for(|event| matches!(event, JobEvent::Conflict { .. }));
    harness.job.cancel();
    let outcome = harness.terminal();
    assert!(outcome.cancelled);
    assert!(outcome.record.steps.is_empty());
    assert_eq!(f.snapshot()["dest/a.txt"], "old");
    assert_eq!(f.snapshot()["src/a.txt"], "new");
}

fn make_pipe(path: &Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: a valid NUL-terminated path and a normal mode.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

#[test]
fn copying_a_selection_skips_a_top_level_pipe_before_conflict_resolution() {
    let f = Fixture::new("top-pipe");
    let file = f.file("src/file", "data");
    let pipe = f.path("src/pipe");
    make_pipe(&pipe);
    f.file("dest/pipe", "existing data");
    let out = f.run_with(
        Request::Copy { paths: paths(vec![pipe, file]), into: f.path("dest") },
        &HashMap::from([(f.path("dest/pipe"), Resolution::Replace)]),
    );
    ok(&out);
    assert_eq!(out.skipped.to_string(), "1 pipe");
    assert_eq!(out.record.results(), [f.path("dest/file")]);
    assert_eq!(std::fs::read(f.path("dest/pipe")).unwrap(), b"existing data");
    assert!(entries(&f.path(".trash")).is_empty());
}

#[test]
fn copying_a_folder_skips_a_pipe_and_socket() {
    use std::os::unix::{fs::symlink, net::UnixListener};

    let f = Fixture::new("sp");
    f.file("src/tree/dir/data", "data");
    make_pipe(&f.path("src/tree/dir/p"));
    let _socket = UnixListener::bind(f.path("src/tree/s")).unwrap();
    symlink("dir/p", f.path("src/tree/link")).unwrap();
    let out = f.run(Request::Copy { paths: paths(vec![f.path("src/tree")]), into: f.dir("dest") });
    ok(&out);
    assert_eq!(out.skipped.to_string(), "1 pipe and 1 socket");
    assert!(!out.kept_source);
    assert_eq!(entries(&f.path("dest/tree")), ["dir", "link"]);
    assert_eq!(entries(&f.path("dest/tree/dir")), ["data"]);
    assert_eq!(std::fs::read(f.path("dest/tree/dir/data")).unwrap(), b"data");
    assert_eq!(std::fs::read_link(f.path("dest/tree/link")).unwrap(), Path::new("dir/p"));
    assert_eq!(entries(&f.path("src/tree")), ["dir", "link", "s"]);
    assert_eq!(entries(&f.path("src/tree/dir")), ["data", "p"]);
}

#[test]
fn a_cross_volume_move_with_skipped_special_files_keeps_the_entire_source() {
    use std::os::unix::{fs::FileTypeExt, net::UnixListener};

    let f = Fixture::new("spmv");
    f.file("src/tree/data", "data");
    make_pipe(&f.path("src/tree/p"));
    let _socket = UnixListener::bind(f.path("src/tree/s")).unwrap();
    let request = Request::Move { paths: paths(vec![f.path("src/tree")]), into: f.dir("dest") };
    let out = f.start(request, job_options(TestHooks { force_cross_device: true, ..Default::default() })).terminal();
    ok(&out);
    assert_eq!(out.skipped.to_string(), "1 pipe and 1 socket");
    assert!(out.kept_source);
    assert_eq!(out.record.label, "Copy “tree” to dest");
    assert_eq!(entries(&f.path("dest/tree")), ["data"]);
    assert_eq!(std::fs::read(f.path("dest/tree/data")).unwrap(), b"data");
    assert_eq!(std::fs::read(f.path("src/tree/data")).unwrap(), b"data");
    assert!(f.path("src/tree/p").symlink_metadata().unwrap().file_type().is_fifo());
    assert!(f.path("src/tree/s").symlink_metadata().unwrap().file_type().is_socket());
    assert!(entries(&f.path(".trash")).is_empty(), "the original was not retired");
    assert!(matches!(&out.record.steps[..], [Step::Created(path, _)] if *path == f.path("dest/tree")));

    undo(&out.record, &f.trash).unwrap();
    assert!(entries(&f.path("dest")).is_empty());
    assert_eq!(entries(&f.path("src/tree")), ["data", "p", "s"]);
    assert_eq!(entries(&f.path(".trash")).len(), 1, "Undo trashes only the destination copy");
}

#[test]
fn copying_into_a_file_is_refused() {
    let f = Fixture::new("job-into-file");
    f.file("src/a.txt", "a");
    f.file("not-a-folder", "nope");
    assert!(matches!(
        plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: f.path("not-a-folder") }),
        Err(OpError::NotAFolder(_))
    ));
}

#[test]
fn replace_stages_before_trashing_the_old_target() {
    struct ProbeTrash {
        inner: FolderTrash,
        parent: PathBuf,
    }

    impl Trash for ProbeTrash {
        fn trash(&self, path: &Path) -> io::Result<PathBuf> {
            let staged = std::fs::read_dir(&self.parent)
                .unwrap()
                .any(|entry| entry.unwrap().file_name().to_string_lossy().starts_with(".crow-partial-"));
            assert!(staged, "Replace must stage the new bytes before touching the old target");
            self.inner.trash(path)
        }
    }

    let f = Fixture::new("stage-before-trash");
    f.file("src/a.txt", "new");
    let dest = f.dir("dest");
    f.file("dest/a.txt", "old");
    let request = Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() };
    let planned = plan(request).unwrap();
    let trash = ProbeTrash { inner: FolderTrash(f.path(".trash")), parent: dest.clone() };
    let resolutions = HashMap::from([(dest.join("a.txt"), Resolution::Replace)]);
    let outcome = execute(&planned, &resolutions, &trash, &AtomicBool::new(false), &mut |_| {});
    ok(&outcome);
    assert_eq!(f.snapshot()["dest/a.txt"], "new");
    assert_eq!(std::fs::read_dir(f.path(".trash")).unwrap().count(), 1);
}

#[test]
fn a_target_swapped_between_verify_and_trash_is_restored() {
    let f = Fixture::new("job-swap-before-trash");
    f.file("src/a.txt", "new");
    let dest = f.dir("dest");
    f.file("dest/a.txt", "approved old");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    let gate = Gate::new();
    let mut options =
        job_options(TestHooks { before_replace_trash: Some(gate_hook(&gate)), no_clone: true, ..Default::default() });
    options.resolutions.insert(dest.join("a.txt"), Resolution::Replace);
    let harness = f.start_plan(planned, options);
    gate.wait_reached();
    // This is the Q1 boundary: the approval covered the old inode, but the
    // Trash call will move whatever is at the path now.
    std::fs::remove_file(dest.join("a.txt")).unwrap();
    f.file("dest/a.txt", "new occupant");
    gate.release();
    let conflict = match harness
        .log
        .wait_for(|event| matches!(event, JobEvent::Conflict(conflict) if conflict.reason == ConflictReason::Changed))
    {
        JobEvent::Conflict(conflict) => conflict,
        _ => unreachable!(),
    };
    assert!(harness.job.resolve(conflict.key, Resolution::Skip, false));
    let outcome = harness.terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.record.steps.is_empty(), "the swapped occupant was restored, not recorded");
    assert_eq!(f.snapshot()["dest/a.txt"], "new occupant");
}

// ----- batch rename -----

fn batch_inputs(paths: &[(PathBuf, &str)]) -> Vec<BatchRenameInput> {
    paths
        .iter()
        .map(|(path, target)| BatchRenameInput {
            source: path.clone(),
            name: path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
            is_dir: path.is_dir(),
            target_name: (*target).to_owned(),
        })
        .collect()
}

fn batch_moves(paths: &[(PathBuf, &str)]) -> Vec<BatchRenameEntry> {
    let inputs = batch_inputs(paths);
    validate_batch_rename(&inputs, &AtomicBool::new(false)).expect("validation").moves
}

fn run_batch(f: &Fixture, paths: &[(PathBuf, &str)]) -> Outcome {
    let moves = batch_moves(paths);
    assert!(!moves.is_empty(), "the batch has moves");
    f.run(Request::BatchRename { moves: moves.into() })
}

#[test]
fn batch_preflight_reports_duplicates_occupants_and_vanished_sources() {
    let f = Fixture::new("batch-preflight");
    f.file("a.txt", "a");
    f.file("b.txt", "b");
    let duplicate = batch_inputs(&[(f.path("a.txt"), "same.txt"), (f.path("b.txt"), "same.txt")]);
    let checked = validate_batch_rename(&duplicate, &AtomicBool::new(false)).unwrap();
    assert!(checked.rows.iter().all(|row| matches!(row, BatchRowState::Invalid(_))), "{:?}", checked.rows);
    assert!(checked.moves.is_empty());

    let occupied = batch_inputs(&[(f.path("a.txt"), "b.txt")]);
    let checked = validate_batch_rename(&occupied, &AtomicBool::new(false)).unwrap();
    assert!(matches!(checked.rows[0], BatchRowState::Invalid(_)), "an unchanged b.txt blocks the target");

    let vanished = batch_inputs(&[(f.path("a.txt"), "x.txt")]);
    std::fs::remove_file(f.path("a.txt")).unwrap();
    let checked = validate_batch_rename(&vanished, &AtomicBool::new(false)).unwrap();
    assert!(matches!(checked.rows[0], BatchRowState::Invalid(_)));
    std::fs::write(f.path("a.txt"), "a").unwrap();
}

#[test]
fn batch_swap_is_one_record_and_undo_redo_reverse_it() {
    let f = Fixture::new("batch-swap");
    f.file("a.txt", "A");
    f.file("b.txt", "B");
    let out = run_batch(&f, &[(f.path("a.txt"), "b.txt"), (f.path("b.txt"), "a.txt")]);
    ok(&out);
    assert_eq!(f.snapshot()["a.txt"], "B");
    assert_eq!(f.snapshot()["b.txt"], "A");
    assert_eq!(out.record.steps.len(), 1, "one grouped step");
    assert!(matches!(out.record.steps[0], Step::BatchRenamed { .. }));
    assert_eq!(out.record.results(), vec![f.path("b.txt"), f.path("a.txt")]);

    let undone = undo(&out.record, &f.trash).unwrap();
    assert_eq!(f.snapshot()["a.txt"], "A");
    assert_eq!(f.snapshot()["b.txt"], "B");
    undo(&undone, &f.trash).unwrap();
    assert_eq!(f.snapshot()["a.txt"], "B");
    assert_eq!(f.snapshot()["b.txt"], "A");
}

#[test]
fn batch_long_cycle_completes_in_display_order() {
    let f = Fixture::new("batch-cycle");
    f.file("a.txt", "A");
    f.file("b.txt", "B");
    f.file("c.txt", "C");
    let out = run_batch(&f, &[(f.path("a.txt"), "b.txt"), (f.path("b.txt"), "c.txt"), (f.path("c.txt"), "a.txt")]);
    ok(&out);
    assert_eq!(f.snapshot()["b.txt"], "A");
    assert_eq!(f.snapshot()["c.txt"], "B");
    assert_eq!(f.snapshot()["a.txt"], "C");
    undo(&out.record, &f.trash).unwrap();
    assert_eq!(f.snapshot()["a.txt"], "A");
    assert_eq!(f.snapshot()["b.txt"], "B");
    assert_eq!(f.snapshot()["c.txt"], "C");
}

#[test]
fn batch_case_only_rename_keeps_one_entry() {
    let f = Fixture::new("batch-case");
    f.file("Notes.txt", "n");
    let out = run_batch(&f, &[(f.path("Notes.txt"), "notes.txt")]);
    ok(&out);
    let names: Vec<String> = std::fs::read_dir(&f.root)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".txt"))
        .collect();
    assert_eq!(names.len(), 1, "one directory entry, new spelling: {names:?}");
    assert_eq!(names[0], "notes.txt");
    undo(&out.record, &f.trash).unwrap();
    assert!(f.path("Notes.txt").exists());
}

#[test]
fn batch_hard_links_and_unselected_entries_block_targets() {
    let f = Fixture::new("batch-hard-link");
    let a = f.file("a.txt", "shared");
    let b = f.path("b.txt");
    std::fs::hard_link(&a, &b).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(std::fs::metadata(&a).unwrap().ino(), std::fs::metadata(&b).unwrap().ino());

    let blocked = batch_inputs(&[(a.clone(), "b.txt")]);
    let checked = validate_batch_rename(&blocked, &AtomicBool::new(false)).unwrap();
    assert!(matches!(checked.rows[0], BatchRowState::Invalid(_)), "an unselected hard link still occupies b");

    let vacated = batch_inputs(&[(a.clone(), "b.txt"), (b.clone(), "c.txt")]);
    let checked = validate_batch_rename(&vacated, &AtomicBool::new(false)).unwrap();
    assert!(checked.rows.iter().all(|row| *row == BatchRowState::Ready), "{:?}", checked.rows);
    let out = f.run(Request::BatchRename { moves: checked.moves.into() });
    ok(&out);
    assert_eq!(f.snapshot()["b.txt"], "shared");
    assert_eq!(f.snapshot()["c.txt"], "shared");
    assert!(!a.exists());
    undo(&out.record, &f.trash).unwrap();
    assert!(a.exists() && b.exists());
}

#[test]
fn batch_same_entry_through_a_symlinked_parent_is_refused() {
    let f = Fixture::new("batch-source-alias");
    f.dir("one");
    f.file("one/a.txt", "A");
    let link = f.path("one-link");
    std::os::unix::fs::symlink("one", &link).unwrap();
    let inputs = batch_inputs(&[(f.path("one/a.txt"), "x.txt"), (link.join("a.txt"), "y.txt")]);
    let checked = validate_batch_rename(&inputs, &AtomicBool::new(false)).unwrap();
    assert!(checked.rows.iter().all(|row| matches!(row, BatchRowState::Invalid(_))), "{:?}", checked.rows);
    assert!(checked.moves.is_empty(), "the same directory entry is not renamed twice");
}

#[test]
fn batch_multiple_parents_folders_packages_and_symlinks() {
    let f = Fixture::new("batch-parents");
    f.file("one/a.txt", "a");
    f.file("two/b.txt", "b");
    f.dir("one/folder.bin");
    f.dir("one/Tool.app");
    let link = f.path("one/link");
    std::os::unix::fs::symlink("a.txt", &link).unwrap();
    let moves = batch_moves(&[
        (f.path("one/a.txt"), "a 1.txt"),
        (f.path("two/b.txt"), "b 1.txt"),
        (f.path("one/folder.bin"), "folder 1.bin"),
        (f.path("one/Tool.app"), "Tool 1.app"),
        (link.clone(), "link 1"),
    ]);
    let out = f.run(Request::BatchRename { moves: moves.into() });
    ok(&out);
    assert!(f.path("one/a 1.txt").is_file());
    assert!(f.path("two/b 1.txt").is_file());
    assert!(f.path("one/folder 1.bin").is_dir());
    assert!(f.path("one/Tool 1.app").is_dir());
    assert_eq!(std::fs::read_link(f.path("one/link 1")).unwrap().to_string_lossy(), "a.txt");
    undo(&out.record, &f.trash).unwrap();
    assert!(f.path("one/a.txt").exists());
    assert!(f.path("one/Tool.app").exists());
}

#[test]
fn batch_ancestor_and_non_utf8_sources_are_refused() {
    let f = Fixture::new("batch-refuse");
    let dir = f.dir("folder");
    f.file("folder/a.txt", "a");
    let ancestor = batch_inputs(&[(dir.clone(), "renamed"), (f.path("folder/a.txt"), "b.txt")]);
    let checked = validate_batch_rename(&ancestor, &AtomicBool::new(false)).unwrap();
    assert!(checked.error.is_some(), "a folder and its child are not independent");
    assert!(checked.moves.is_empty());

    use std::os::unix::ffi::OsStringExt;
    let raw = f.root.join(std::ffi::OsString::from_vec(b"raw-\xff.txt".to_vec()));
    match std::fs::write(&raw, "r") {
        Ok(()) => {
            let lossy = raw.file_name().unwrap().to_string_lossy().into_owned();
            let checked = validate_batch_rename(
                &[BatchRenameInput {
                    source: raw.clone(),
                    name: lossy,
                    is_dir: false,
                    target_name: "fixed.txt".into(),
                }],
                &AtomicBool::new(false),
            )
            .unwrap();
            assert!(matches!(checked.rows[0], BatchRowState::Invalid(_)), "raw path cannot round-trip");
            assert!(raw.exists(), "nothing moved");
        }
        // APFS rejects non-UTF-8 directory-entry names. Exercise the same
        // round-trip guard with a mismatched text name instead.
        Err(err) if err.raw_os_error() == Some(92) => {
            f.file("text.txt", "t");
            let checked = validate_batch_rename(
                &[BatchRenameInput {
                    source: f.path("text.txt"),
                    name: "other.txt".into(),
                    is_dir: false,
                    target_name: "fixed.txt".into(),
                }],
                &AtomicBool::new(false),
            )
            .unwrap();
            assert!(matches!(checked.rows[0], BatchRowState::Invalid(_)), "mismatched name cannot round-trip");
        }
        Err(err) => panic!("raw path write: {err}"),
    }
}

#[test]
fn batch_stage_failure_restores_the_earlier_items() {
    let f = Fixture::new("batch-stage-fail");
    f.file("a.txt", "A");
    f.file("b.txt", "B");
    let moves = batch_moves(&[(f.path("a.txt"), "x.txt"), (f.path("b.txt"), "y.txt")]);
    let second = f.path("b.txt");
    let hooks = BatchHooks {
        before_stage: Some(Arc::new(move |index| {
            if index == 1 {
                std::fs::write(&second, "changed while the batch ran").unwrap();
            }
        })),
        ..Default::default()
    };
    let result = execute_batch(&moves, &|| false, &mut |_| {}, &hooks);
    assert!(matches!(result, Err(OpError::BatchChanged(_))), "{result:?}");
    assert_eq!(f.snapshot()["a.txt"], "A", "the first staged source is back");
    assert_eq!(f.snapshot()["b.txt"], "changed while the batch ran", "the changed source is untouched");
    assert!(!f.snapshot().keys().any(|key| key.contains(".crow-batch")), "stage removed");
}

#[test]
fn batch_post_stage_identity_failure_restores_the_staged_item() {
    let f = Fixture::new("batch-post-stage-fail");
    f.file("a.txt", "A");
    let moves = batch_moves(&[(f.path("a.txt"), "x.txt")]);
    f.file("replacement.txt", "replacement bytes");
    let replacement = f.path("replacement.txt");
    let hooks = BatchHooks {
        after_stage: Some(Arc::new(move |staged| {
            std::fs::rename(&replacement, staged).unwrap();
        })),
        ..Default::default()
    };

    let result = execute_batch(&moves, &|| false, &mut |_| {}, &hooks);
    assert!(matches!(result, Err(OpError::BatchChanged(_))), "{result:?}");
    assert_eq!(std::fs::read_to_string(f.path("a.txt")).unwrap(), "replacement bytes");
    assert!(
        !std::fs::read_dir(&f.root)
            .unwrap()
            .any(|entry| { entry.unwrap().file_name().to_string_lossy().starts_with(".crow-batch-") })
    );
}

#[test]
fn batch_placement_failure_rolls_back_without_touching_an_external_file() {
    let f = Fixture::new("batch-place-fail");
    f.file("a.txt", "A");
    f.file("b.txt", "B");
    let moves = batch_moves(&[(f.path("a.txt"), "x.txt"), (f.path("b.txt"), "y.txt")]);
    let before = f.snapshot();
    let target = f.path("y.txt");
    let hooks = BatchHooks {
        before_place: Some(Arc::new(move |index| {
            if index == 1 {
                std::fs::write(&target, "external").unwrap();
            }
        })),
        ..Default::default()
    };
    let result = execute_batch(&moves, &|| false, &mut |_| {}, &hooks);
    assert!(matches!(result, Err(OpError::BatchChanged(_))), "{result:?}");
    assert_eq!(f.snapshot()["a.txt"], "A");
    assert_eq!(f.snapshot()["b.txt"], "B");
    assert_eq!(f.snapshot()["y.txt"], "external", "the concurrent writer keeps its file");
    assert!(!f.snapshot().keys().any(|key| key.contains(".crow-batch")), "stage removed");
    let _ = before;
}

#[test]
fn batch_blocked_restore_keeps_the_data_and_reports_exact_locations() {
    let f = Fixture::new("batch-recovery");
    f.file("a.txt", "A");
    f.file("b.txt", "B");
    let moves = batch_moves(&[(f.path("a.txt"), "x.txt"), (f.path("b.txt"), "y.txt")]);
    let y = f.path("y.txt");
    let a = f.path("a.txt");
    let hooks = BatchHooks {
        before_place: Some(Arc::new(move |index| {
            if index == 1 {
                std::fs::write(&y, "external").unwrap();
            }
        })),
        before_restore: Some(Arc::new(move |index| {
            if index == 0 {
                std::fs::write(&a, "newcomer").unwrap();
            }
        })),
        ..Default::default()
    };
    let error = execute_batch(&moves, &|| false, &mut |_| {}, &hooks).expect_err("rollback is blocked");
    let OpError::BatchRecovery { items } = &error else { panic!("expected recovery, got {error:?}") };
    assert!(!items.is_empty());
    assert_eq!(std::fs::read_to_string(f.path("a.txt")).unwrap(), "newcomer");
    let kept = items.iter().find(|item| item.original == f.path("a.txt")).expect("the staged data path is reported");
    assert_ne!(kept.current, f.path("a.txt"), "the data is retained in staging");
    assert_eq!(kept.intended, f.path("a.txt"), "recovery wants the original name, not the planned final one");
    for item in items {
        assert!(item.current.exists(), "reported current path exists: {item:?}");
    }
    assert!(error.to_string().contains("wanted"));
}

#[test]
fn batch_rollback_does_not_move_a_replacement_at_the_final_name() {
    let f = Fixture::new("batch-recovery-target");
    f.file("a.txt", "A");
    f.file("b.txt", "B");
    let moves = batch_moves(&[(f.path("a.txt"), "x.txt"), (f.path("b.txt"), "y.txt")]);
    let x = f.path("x.txt");
    let replacement_at = x.clone();
    let y = f.path("y.txt");
    let a = f.path("a.txt");
    let hooks = BatchHooks {
        before_place: Some(Arc::new(move |index| {
            if index == 1 {
                std::fs::write(&y, "external").unwrap();
            }
        })),
        before_restore: Some(Arc::new(move |index| {
            if index == 0 {
                std::fs::remove_file(&replacement_at).unwrap();
                std::fs::write(&replacement_at, "replacement").unwrap();
            }
        })),
        ..Default::default()
    };
    let error = execute_batch(&moves, &|| false, &mut |_| {}, &hooks).expect_err("rollback is blocked");
    let OpError::BatchRecovery { items } = &error else { panic!("expected recovery, got {error:?}") };
    assert_eq!(std::fs::read_to_string(&x).unwrap(), "replacement", "an unrelated writer keeps its file");
    assert!(!a.exists(), "the replacement is not moved to the original name");
    let item = items.iter().find(|item| item.original == a).expect("the changed target is reported");
    assert_eq!(item.current, x);
    assert_eq!(item.intended, a);
}

#[test]
fn batch_undo_refuses_an_unrelated_occupant_and_changes_nothing() {
    let f = Fixture::new("batch-undo-block");
    f.file("a.txt", "A");
    f.file("b.txt", "B");
    let out = run_batch(&f, &[(f.path("a.txt"), "x.txt"), (f.path("b.txt"), "y.txt")]);
    ok(&out);
    f.file("a.txt", "newcomer");
    let error = undo(&out.record, &f.trash).expect_err("undo must refuse");
    assert!(matches!(error, OpError::BatchChanged(_) | OpError::NameTaken(_)), "{error:?}");
    assert_eq!(f.snapshot()["a.txt"], "newcomer");
    assert_eq!(f.snapshot()["x.txt"], "A", "the renamed item is still there");
}

#[test]
fn batch_name_semantics_compare_case_and_normalization() {
    let case_sensitive = NameSemantics { case_sensitive: true, normalization_insensitive: true };
    let case_insensitive = NameSemantics { case_sensitive: false, normalization_insensitive: true };
    assert!(names_equal("Notes.txt", "notes.txt", case_insensitive));
    assert!(!names_equal("Notes.txt", "notes.txt", case_sensitive));
    assert!(names_equal("e\u{301}.txt", "é.txt", case_sensitive), "APFS canonical equivalence");
    assert!(!names_equal("e\u{301}.txt", "e.txt", case_sensitive));
    let exact = NameSemantics { case_sensitive: true, normalization_insensitive: false };
    assert!(!names_equal("e\u{301}.txt", "é.txt", exact));
}

#[test]
fn batch_normalization_alias_keeps_one_entry() {
    let f = Fixture::new("batch-normalize");
    let nfd = f.path("e\u{301}.txt");
    std::fs::write(&nfd, "accent").unwrap();
    let out = run_batch(&f, &[(nfd.clone(), "é.txt")]);
    ok(&out);
    let entries: Vec<PathBuf> = std::fs::read_dir(&f.root)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "txt"))
        .collect();
    assert_eq!(entries.len(), 1, "one directory entry: {entries:?}");
    assert_eq!(std::fs::read_to_string(&entries[0]).unwrap(), "accent");
    undo(&out.record, &f.trash).unwrap();
    assert_eq!(std::fs::read_to_string(f.path("e\u{301}.txt")).unwrap(), "accent");
}

#[test]
fn batch_blocked_vacating_row_also_blocks_the_row_behind_it() {
    let f = Fixture::new("batch-cascade");
    f.file("a.txt", "A");
    f.file("b.txt", "B");
    f.file("x.txt", "X");
    // B would vacate b.txt for A, but B's own target is occupied, so B cannot move.
    let inputs = batch_inputs(&[(f.path("a.txt"), "b.txt"), (f.path("b.txt"), "x.txt")]);
    let checked = validate_batch_rename(&inputs, &AtomicBool::new(false)).unwrap();
    assert!(checked.rows.iter().all(|row| matches!(row, BatchRowState::Invalid(_))), "{:?}", checked.rows);
    assert!(checked.moves.is_empty(), "a row that cannot vacate must not leave its dependent ready");

    // The same refusal propagates through a longer chain, not just one hop.
    f.file("c.txt", "C");
    let inputs = batch_inputs(&[(f.path("a.txt"), "b.txt"), (f.path("b.txt"), "c.txt"), (f.path("c.txt"), "x.txt")]);
    let checked = validate_batch_rename(&inputs, &AtomicBool::new(false)).unwrap();
    assert!(checked.rows.iter().all(|row| matches!(row, BatchRowState::Invalid(_))), "{:?}", checked.rows);
    assert!(checked.moves.is_empty(), "a blocked tail invalidates every row waiting behind it");
}

// ----- audit leftovers: names, hard links, symlinks, deep trees -----

#[test]
fn keep_both_skips_taken_names_without_spending_its_retries() {
    let f = Fixture::new("keep-both-many");
    f.file("src/a.txt", "new");
    let dest = f.dir("dest");
    f.file("dest/a.txt", "old");
    for n in 2..=70 {
        f.file(&format!("dest/a {n}.txt"), "taken");
    }
    let planned = plan(Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() }).unwrap();
    let mut options = job_options(TestHooks::default());
    options.resolutions.insert(dest.join("a.txt"), Resolution::KeepBoth);
    let outcome = f.start_plan(planned, options).terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(f.snapshot()["dest/a 71.txt"], "new");
    assert_eq!(f.snapshot()["dest/a.txt"], "old");
}

#[test]
fn renaming_onto_another_hard_link_is_a_name_conflict() {
    let f = Fixture::new("hard-link-rename");
    let a = f.file("a.txt", "x");
    std::fs::hard_link(&a, f.path("b.txt")).unwrap();
    let error = plan(Request::Rename { path: a.clone(), new_name: "b.txt".into() }).unwrap_err();
    assert!(matches!(error, OpError::NameTaken(_)), "{error:?}");
    assert!(f.path("a.txt").exists() && f.path("b.txt").exists());
}

#[test]
fn a_symlink_to_a_folder_is_duplicated_as_a_file() {
    let f = Fixture::new("symlink-duplicate");
    f.dir("target");
    std::os::unix::fs::symlink("target", f.path("link.txt")).unwrap();
    let outcome = f.run(Request::Duplicate { paths: paths(vec![f.path("link.txt")]) });
    ok(&outcome);
    assert!(f.path("link copy.txt").symlink_metadata().is_ok(), "{:?}", f.snapshot());
}

#[test]
fn undoing_a_move_across_volumes_can_retry_after_the_source_cannot_be_trashed() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("undo-source-kept");
    f.file("dest/x.txt", "x");
    f.dir("src");
    let record = Record {
        locked: Vec::new(),
        label: "Move".into(),
        steps: vec![Step::Moved {
            from: f.path("src/x.txt"),
            to: f.path("dest/x.txt"),
            identity: FileIdentity::of(&f.path("dest/x.txt")).ok(),
        }],
    };
    std::fs::set_permissions(f.path("dest"), std::fs::Permissions::from_mode(0o555)).unwrap();
    FORCE_CROSS_DEVICE.set(true);
    let result = undo(&record, &f.trash);
    std::fs::set_permissions(f.path("dest"), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(result, Err(OpError::CannotTrashSource(..))), "{result:?}");
    assert!(result.unwrap_err().to_string().contains("was left in place"));
    assert_eq!(std::fs::read(f.path("dest/x.txt")).unwrap(), b"x");
    assert!(entries(&f.path("src")).is_empty(), "the failed undo never publishes a copy");
    assert!(entries(&f.path(".trash")).is_empty());

    let undone = undo(&record, &f.trash).expect("retry with a writable source folder");
    assert_eq!(std::fs::read(f.path("src/x.txt")).unwrap(), b"x");
    assert!(!f.path("dest/x.txt").exists());
    undo(&undone, &f.trash).expect("redo");
    FORCE_CROSS_DEVICE.set(false);
    assert_eq!(std::fs::read(f.path("dest/x.txt")).unwrap(), b"x");
    assert!(!f.path("src/x.txt").exists());
}

#[test]
fn undoing_a_cross_volume_move_restores_the_original_if_placement_conflicts() {
    struct TrashWithConflict {
        inner: FolderTrash,
        target: PathBuf,
    }

    impl Trash for TrashWithConflict {
        fn trash(&self, path: &Path) -> io::Result<PathBuf> {
            let trashed = self.inner.trash(path)?;
            std::fs::write(&self.target, "new occupant")?;
            Ok(trashed)
        }
    }

    let f = Fixture::new("undo-place-conflict");
    let from = f.file("dest/x.txt", "original");
    let to = f.dir("src").join("x.txt");
    let trash = TrashWithConflict { inner: FolderTrash(f.path(".trash")), target: to.clone() };
    let record = Record {
        locked: Vec::new(),
        label: "Move".into(),
        steps: vec![Step::Moved { from: to.clone(), to: from.clone(), identity: FileIdentity::of(&from).ok() }],
    };
    FORCE_CROSS_DEVICE.set(true);
    let result = undo(&record, &trash);
    FORCE_CROSS_DEVICE.set(false);
    assert!(matches!(result, Err(OpError::Io(..))), "{result:?}");
    assert_eq!(std::fs::read(&to).unwrap(), b"new occupant", "do not replace the new occupant");
    assert_eq!(std::fs::read(&from).unwrap(), b"original", "restore the original to the source");
    assert!(entries(&f.path(".trash")).is_empty());
}

#[test]
fn restoring_from_trash_across_volumes_keeps_the_retired_copy_recoverable() {
    let f = Fixture::new("undo-trash-cross");
    let original = f.file("tree/x.txt", "data");
    let outcome = f.run(Request::Trash { paths: paths(vec![original.clone()]) });
    ok(&outcome);
    let trashed = outcome.record.items()[0].now.clone().unwrap();
    FORCE_CROSS_DEVICE.set(true);
    let restored = undo(&outcome.record, &f.trash).unwrap();
    FORCE_CROSS_DEVICE.set(false);
    assert_eq!(std::fs::read(&original).unwrap(), b"data");
    assert_eq!(std::fs::read(&trashed).unwrap(), b"data");
    undo(&restored, &f.trash).expect("redo");
    assert!(!original.exists());
    assert_eq!(std::fs::read(&trashed).unwrap(), b"data");
}

#[test]
fn a_very_deep_tree_is_measured_and_planned_without_recursion() {
    // Deep enough to need a heap worklist and still inside PATH_MAX.
    let f = Fixture::new("deep");
    let mut rel = String::from("deep");
    for _ in 0..180 {
        rel.push_str("/d");
    }
    f.file(&format!("{rel}/leaf.txt"), "12345");
    let planned = plan(Request::Copy { paths: paths(vec![f.path("deep")]), into: f.dir("dest") }).unwrap();
    assert_eq!(planned.items[0].bytes, 5);
    let measured = crate::sizes::measure(&f.path("deep"), &crate::sizes::Cancel::new()).unwrap();
    assert_eq!((measured.bytes, measured.folders), (5, 180));
}

#[test]
fn forwarding_through_a_batch_applies_one_entry_per_item() {
    let f = Fixture::new("forward-batch");
    let created = f.run(Request::NewFile { parent: f.root.clone() });
    ok(&created);
    let renamed = f.run(Request::Rename { path: f.path("untitled"), new_name: "1.txt".into() });
    ok(&renamed);
    f.file("2.txt", "two");
    let shift = run_batch(&f, &[(f.path("1.txt"), "2.txt"), (f.path("2.txt"), "3.txt")]);
    ok(&shift);
    let forwarded = created.record.forwarded([&renamed.record, &shift.record]).unwrap();
    assert_eq!(
        forwarded.steps,
        vec![Step::Created(f.path("2.txt"), created_identity(&created.record))],
        "a shift moves the file once, not twice"
    );
    ok(&f.run(Request::Rename { path: f.path("2.txt"), new_name: "a.txt".into() }));

    let f = Fixture::new("forward-swap");
    let created = f.run(Request::NewFile { parent: f.root.clone() });
    ok(&created);
    f.file("b.txt", "b");
    let renamed = f.run(Request::Rename { path: f.path("untitled"), new_name: "a.txt".into() });
    ok(&renamed);
    let swap = run_batch(&f, &[(f.path("a.txt"), "b.txt"), (f.path("b.txt"), "a.txt")]);
    ok(&swap);
    let forwarded = created.record.forwarded([&renamed.record, &swap.record]).unwrap();
    assert_eq!(
        forwarded.steps,
        vec![Step::Created(f.path("b.txt"), created_identity(&created.record))],
        "a swap sends a to b"
    );
}

#[test]
fn forwarding_stops_at_a_later_trash_and_never_follows_a_new_item_with_the_name() {
    let f = Fixture::new("forward-trash");
    let created = f.run(Request::NewFile { parent: f.root.clone() });
    ok(&created);
    let trashed = f.run(Request::Trash { paths: paths(vec![f.path("untitled")]) });
    ok(&trashed);
    let again = f.run(Request::NewFile { parent: f.root.clone() });
    ok(&again);
    let renamed = f.run(Request::Rename { path: f.path("untitled"), new_name: "Other".into() });
    ok(&renamed);
    let later = [&trashed.record, &again.record, &renamed.record];
    assert!(matches!(created.record.forwarded(later), Err(OpError::NotFound(_))));
    assert!(f.path("Other").is_file(), "the newer file is left alone");
}

#[test]
fn a_vacated_path_follows_its_parent_but_not_a_new_item_in_its_place() {
    let f = Fixture::new("forward-vacated");
    f.file("A/x.txt", "x");
    f.file("B/keep.txt", "k");
    let moved = f.run(Request::Move { paths: paths(vec![f.path("A/x.txt")]), into: f.path("B") });
    ok(&moved);
    let parent = f.run(Request::Rename { path: f.path("A"), new_name: "A2".into() });
    ok(&parent);
    let forwarded = moved.record.forwarded([&parent.record]).unwrap();
    assert_eq!(
        forwarded.steps,
        vec![Step::Moved {
            from: f.path("A2/x.txt"),
            to: f.path("B/x.txt"),
            identity: FileIdentity::of(&f.path("B/x.txt")).ok()
        }]
    );
    undo(&forwarded, &f.trash).expect("the move goes back into the renamed folder");
    assert_eq!(f.snapshot()["A2/x.txt"], "x");

    let f = Fixture::new("forward-vacated-name");
    f.file("A/x.txt", "x");
    f.file("B/keep.txt", "k");
    let moved = f.run(Request::Move { paths: paths(vec![f.path("A/x.txt")]), into: f.path("B") });
    ok(&moved);
    f.file("A/x.txt", "new");
    let renamed = f.run(Request::Rename { path: f.path("A/x.txt"), new_name: "y.txt".into() });
    ok(&renamed);
    let forwarded = moved.record.forwarded([&renamed.record]).unwrap();
    assert_eq!(forwarded.steps, moved.record.steps, "the new item's rename does not move the vacated path");
}

// ----- undo checks the file, not only the path -----

/// Put a different file at `path` the way another app would: the new file exists
/// before the old one goes, so the two can never share an inode.
fn swap_in(f: &Fixture, path: &Path, content: &str) {
    let temp = f.path(".swap");
    std::fs::write(&temp, content).unwrap();
    std::fs::remove_file(path).unwrap();
    std::fs::rename(&temp, path).unwrap();
}

#[test]
fn undoing_a_trash_refuses_when_another_file_took_the_trash_slot() {
    // Finder's Put Back moved the file out of the Trash, and a later trash reused the name.
    let f = Fixture::new("undo-changed-trashed");
    f.file("a.txt", "mine");
    let out = f.run(Request::Trash { paths: paths(vec![f.path("a.txt")]) });
    ok(&out);
    let Step::Trashed { trashed, identity: Some(_), .. } = &out.record.steps[0] else { panic!("{:?}", out.record) };
    std::fs::rename(trashed, f.path("put-back.txt")).unwrap();
    std::fs::write(trashed, "someone else's").unwrap();
    let before = f.snapshot();
    let trash_before = std::fs::read_to_string(trashed).unwrap();
    assert!(matches!(undo(&out.record, &f.trash), Err(OpError::Changed(p)) if p == *trashed));
    assert_eq!(f.snapshot(), before, "the refused undo changed nothing");
    assert_eq!(std::fs::read_to_string(trashed).unwrap(), trash_before);
    assert!(!f.path("a.txt").exists(), "the other file was not restored over the name");
}

#[test]
fn undoing_a_new_file_refuses_when_a_different_file_has_its_name() {
    let f = Fixture::new("undo-changed-created");
    let out = f.run(Request::NewFile { parent: f.root.clone() });
    ok(&out);
    swap_in(&f, &f.path("untitled"), "not the new file");
    let before = f.snapshot();
    assert!(matches!(undo(&out.record, &f.trash), Err(OpError::Changed(p)) if p == f.path("untitled")));
    assert_eq!(f.snapshot(), before, "the other file stays where it is");
}

#[test]
fn undoing_a_move_refuses_when_the_moved_file_was_replaced() {
    let f = Fixture::new("undo-changed-moved");
    f.file("src/a.txt", "mine");
    let dest = f.dir("dest");
    let out = f.run(Request::Move { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() });
    ok(&out);
    swap_in(&f, &dest.join("a.txt"), "replacement");
    let before = f.snapshot();
    assert!(matches!(undo(&out.record, &f.trash), Err(OpError::Changed(p)) if p == dest.join("a.txt")));
    assert_eq!(f.snapshot(), before);

    // A rename is the same step, so the same check.
    let f = Fixture::new("undo-changed-renamed");
    f.file("a.txt", "mine");
    let out = f.run(Request::Rename { path: f.path("a.txt"), new_name: "b.txt".into() });
    ok(&out);
    swap_in(&f, &f.path("b.txt"), "replacement");
    assert!(matches!(undo(&out.record, &f.trash), Err(OpError::Changed(_))));
    assert_eq!(f.snapshot()["b.txt"], "replacement");
}

#[test]
fn a_redo_checks_the_restored_file_too() {
    let f = Fixture::new("redo-changed");
    f.file("a.txt", "mine");
    let trashed = f.run(Request::Trash { paths: paths(vec![f.path("a.txt")]) });
    ok(&trashed);
    let restored = undo(&trashed.record, &f.trash).unwrap();
    assert!(matches!(&restored.steps[0], Step::Restored { identity: Some(_), .. }));
    // Untouched, the redo goes through and records the new Trash copy's identity.
    let again = undo(&restored, &f.trash).unwrap();
    assert!(matches!(&again.steps[0], Step::Trashed { identity: Some(_), .. }));
    assert!(!f.path("a.txt").exists());
    // Put back by hand, replaced outside Crow: the redo refuses.
    let restored = undo(&again, &f.trash).unwrap();
    swap_in(&f, &f.path("a.txt"), "replacement");
    assert!(matches!(undo(&restored, &f.trash), Err(OpError::Changed(p)) if p == f.path("a.txt")));
    assert_eq!(f.snapshot()["a.txt"], "replacement");
}

#[test]
fn a_user_edit_does_not_make_undo_refuse_a_created_or_moved_file() {
    let f = Fixture::new("undo-edited");
    let out = f.run(Request::NewFile { parent: f.root.clone() });
    ok(&out);
    std::fs::write(f.path("untitled"), "typed by the user").unwrap();
    undo(&out.record, &f.trash).expect("the same file, edited in place");
    assert!(!f.path("untitled").exists());
}

#[test]
fn a_new_file_that_was_renamed_still_undoes() {
    // A rename keeps the inode, so the identity follows the file to its new name.
    let f = Fixture::new("undo-renamed-created");
    let created = f.run(Request::NewFile { parent: f.root.clone() });
    ok(&created);
    let renamed = f.run(Request::Rename { path: f.path("untitled"), new_name: "Notes".into() });
    ok(&renamed);
    let forwarded = created.record.forwarded([&renamed.record]).unwrap();
    undo(&forwarded, &f.trash).expect("the file is the one Crow made");
    assert!(!f.path("Notes").exists());
}

#[test]
fn a_cross_volume_move_records_the_copy_and_undoes() {
    let f = Fixture::new("undo-cross-volume");
    f.file("src/a.txt", "mine");
    let dest = f.dir("dest");
    let source_inode = FileIdentity::of(&f.path("src/a.txt")).unwrap().ino;
    FORCE_CROSS_DEVICE.set(true);
    let out = f.run(Request::Move { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() });
    FORCE_CROSS_DEVICE.set(false);
    ok(&out);
    let Step::Moved { identity: Some(recorded), .. } = &out.record.steps[0] else { panic!("{:?}", out.record) };
    assert_ne!(recorded.ino, source_inode, "the identity is the copy's, not the deleted source's");
    assert!(recorded.same_object(&FileIdentity::of(&dest.join("a.txt")).unwrap()));
    let redo = undo(&out.record, &f.trash).unwrap();
    assert_eq!(f.snapshot()["src/a.txt"], "mine");
    assert!(matches!(&redo.steps[0], Step::Moved { identity: Some(_), .. }));

    // A replaced copy is refused like a replaced rename.
    let out = f.run(Request::Move { paths: paths(vec![f.path("src/a.txt")]), into: dest.clone() });
    ok(&out);
    swap_in(&f, &dest.join("a.txt"), "replacement");
    assert!(matches!(undo(&out.record, &f.trash), Err(OpError::Changed(_))));
}

#[test]
fn a_step_without_an_identity_cannot_be_undone() {
    let f = Fixture::new("undo-no-identity");
    f.file("a.txt", "mine");
    let record =
        Record { label: "New File".into(), steps: vec![Step::Created(f.path("a.txt"), None)], locked: Vec::new() };
    assert!(matches!(undo(&record, &f.trash), Err(OpError::Changed(_))));
    assert_eq!(f.snapshot()["a.txt"], "mine");
}

#[test]
fn the_changed_message_names_the_file() {
    let message = OpError::Changed(PathBuf::from("/x/example.txt")).to_string();
    assert_eq!(message, "“example.txt” isn't the file Crow acted on; it changed outside Crow");
}

#[test]
fn an_edited_restored_item_still_redoes() {
    let f = Fixture::new("redo-edited");
    f.file("a.txt", "mine");
    let trashed = f.run(Request::Trash { paths: paths(vec![f.path("a.txt")]) });
    ok(&trashed);
    let restored = undo(&trashed.record, &f.trash).unwrap();
    std::fs::write(f.path("a.txt"), "edited after the undo, a different size").unwrap();
    undo(&restored, &f.trash).expect("the same file, edited in place, goes back to the Trash");
    assert!(!f.path("a.txt").exists());
}

#[test]
fn undoing_an_older_creation_follows_a_later_cross_volume_move() {
    let f = Fixture::new("forward-cross-volume");
    let created = f.run(Request::NewFile { parent: f.root.clone() });
    ok(&created);
    let dest = f.dir("dest");
    FORCE_CROSS_DEVICE.set(true);
    let moved = f.run(Request::Move { paths: paths(vec![f.path("untitled")]), into: dest.clone() });
    FORCE_CROSS_DEVICE.set(false);
    ok(&moved);
    let forwarded = created.record.forwarded([&moved.record]).unwrap();
    undo(&forwarded, &f.trash).expect("the copy is the item the move left, so the older entry undoes");
    assert!(!dest.join("untitled").exists());

    // A replaced copy is still refused.
    let f = Fixture::new("forward-cross-volume-replaced");
    let created = f.run(Request::NewFile { parent: f.root.clone() });
    ok(&created);
    let dest = f.dir("dest");
    FORCE_CROSS_DEVICE.set(true);
    let moved = f.run(Request::Move { paths: paths(vec![f.path("untitled")]), into: dest.clone() });
    FORCE_CROSS_DEVICE.set(false);
    ok(&moved);
    swap_in(&f, &dest.join("untitled"), "replacement");
    let forwarded = created.record.forwarded([&moved.record]).unwrap();
    assert!(matches!(undo(&forwarded, &f.trash), Err(OpError::Changed(_))));
}

fn id_of(path: &Path) -> Option<FileIdentity> {
    FileIdentity::of(path).ok()
}

#[test]
fn a_record_lists_its_items_for_every_step_kind() {
    let p = |s: &str| PathBuf::from(s);
    let record = Record {
        locked: Vec::new(),
        label: "x".into(),
        steps: vec![
            Step::Created(p("/a/new"), None),
            Step::Moved { from: p("/a/from"), to: p("/b/to"), identity: None },
            Step::Trashed { original: p("/a/old"), trashed: p("/t/old"), identity: None },
            Step::Restored { original: p("/a/back"), trashed: p("/t/back"), identity: None },
            Step::Deleted(p("/a/gone")),
        ],
    };
    let items = record.items();
    let shape: Vec<_> = items
        .iter()
        .map(|i| (i.was.as_deref().map(Path::to_owned), i.now.as_deref().map(Path::to_owned), i.in_trash, i.replaced))
        .collect();
    assert_eq!(
        shape,
        vec![
            (None, Some(p("/a/new")), false, false),
            (Some(p("/a/from")), Some(p("/b/to")), false, false),
            (Some(p("/t/back")), Some(p("/a/back")), false, false),
            (Some(p("/a/gone")), None, false, false),
            // The Trash step in a record with other steps is a replaced copy, listed last.
            (Some(p("/a/old")), Some(p("/t/old")), true, true),
        ]
    );
    // Only the restored item came from the Trash.
    let from_trash: Vec<bool> = items.iter().map(|i| i.was_in_trash).collect();
    assert_eq!(from_trash, [false, false, true, false, false]);

    // A plain Trash is the row's own item.
    let trash = Record {
        locked: Vec::new(),
        label: "x".into(),
        steps: vec![Step::Trashed { original: p("/a/o"), trashed: p("/t/o"), identity: None }],
    };
    assert!(trash.items().iter().all(|i| i.in_trash && !i.replaced));
}

#[test]
fn a_batch_rename_lists_one_item_per_entry() {
    let f = Fixture::new("items-batch");
    let a = f.file("a", "1");
    let b = f.file("b", "22");
    let entry = |source: &Path, target: &str| BatchRenameEntry {
        source: source.to_path_buf(),
        target: f.path(target),
        identity: id_of(source).unwrap(),
    };
    let record = Record {
        locked: Vec::new(),
        label: "Rename".into(),
        steps: vec![Step::BatchRenamed { moves: vec![entry(&a, "a2"), entry(&b, "b2")] }],
    };
    let items = record.items();
    assert_eq!(items.len(), 2);
    assert_eq!(items[1].was.as_deref(), Some(b.as_path()));
    assert_eq!(items[1].now.as_deref(), Some(f.path("b2").as_path()));
    assert!(items[1].identity.is_some());
}

#[test]
fn trash_with_a_replace_lists_the_new_item_first() {
    let f = Fixture::new("items-replace");
    let dest = f.dir("dest");
    f.file("dest/a", "old");
    let src = f.file("a", "new");
    let moved = f.run_with(
        Request::Move { paths: paths(vec![src]), into: dest.clone() },
        &HashMap::from([(dest.join("a"), Resolution::Replace)]),
    );
    ok(&moved);
    let items = moved.record.items();
    assert_eq!(items.len(), 2);
    assert!(!items[0].replaced && items[0].now.as_deref() == Some(dest.join("a").as_path()));
    assert!(items[1].replaced && items[1].in_trash);
}

#[test]
fn check_item_tells_same_changed_and_gone() {
    let f = Fixture::new("check-item");
    let a = f.file("a", "hello");
    let id = id_of(&a);
    assert_eq!(check_item(&a, &id, false).unwrap(), ItemState::Same);
    // Edited in place: still the object, so not a Trash copy's concern.
    std::fs::write(&a, "hello, edited").unwrap();
    assert_eq!(check_item(&a, &id, false).unwrap(), ItemState::Same);
    // In the Trash, an edit (size and mtime) counts as a change.
    assert_eq!(check_item(&a, &id, true).unwrap(), ItemState::Changed);
    // No identity recorded: cannot be vouched for.
    assert_eq!(check_item(&a, &None, false).unwrap(), ItemState::Changed);
    // Replaced by another file at the same path.
    let id = id_of(&a);
    let other = f.file("other", "x");
    std::fs::remove_file(&a).unwrap();
    std::fs::rename(&other, &a).unwrap();
    assert_eq!(check_item(&a, &id, false).unwrap(), ItemState::Changed);
    std::fs::remove_file(&a).unwrap();
    assert_eq!(check_item(&a, &id, false).unwrap(), ItemState::Gone);
}

// ----- Compress (M11 A1) -----

/// Expand `archive` with `ditto -x -k` and list what it holds: relative path → content
/// (or "<dir>", "<link>"). `__MACOSX/` (the AppleDouble metadata) is left out.
#[cfg(target_os = "macos")]
fn expanded(archive: &Path) -> BTreeMap<String, String> {
    let out = crate::test_support::TempDir::new("crow-compress-expand-");
    let status = std::process::Command::new("/usr/bin/ditto").args(["-x", "-k"]).arg(archive).arg(&*out).status();
    assert!(status.unwrap().success(), "ditto could not expand {}", archive.display());
    fn walk(base: &Path, dir: &Path, tree: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap().filter_map(Result::ok) {
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap().to_string_lossy().into_owned();
            if rel.starts_with("__MACOSX") {
                continue;
            }
            let meta = path.symlink_metadata().unwrap();
            if meta.is_symlink() {
                tree.insert(rel, "<link>".into());
            } else if meta.is_dir() {
                tree.insert(rel, "<dir>".into());
                walk(base, &path, tree);
            } else {
                tree.insert(rel, std::fs::read_to_string(&path).unwrap_or_else(|_| "<binary>".into()));
            }
        }
    }
    let mut tree = BTreeMap::new();
    walk(&out, &out, &mut tree);
    tree
}

fn tree(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
}

fn no_staging_left(f: &Fixture, dir: &str) {
    let left: Vec<_> = std::fs::read_dir(f.path(dir))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".crow-"))
        .collect();
    assert!(left.is_empty(), "staging left behind: {left:?}");
}

fn compress(f: &Fixture, items: Vec<PathBuf>) -> Outcome {
    f.run(Request::Compress { paths: paths(items) })
}

#[cfg(target_os = "macos")]
#[test]
fn compressing_one_file_gives_name_dot_zip_with_the_file_at_the_top() {
    let f = Fixture::new("zip-file");
    let a = f.file("src/a.txt", "alpha");
    let out = compress(&f, vec![a.clone()]);
    ok(&out);
    let archive = f.path("src/a.txt.zip");
    assert_eq!(out.record.results(), vec![archive.clone()]);
    assert_eq!(out.record.label, "Compress “a.txt”");
    assert_eq!(expanded(&archive), tree(&[("a.txt", "alpha")]));
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "alpha", "the original is untouched");
    no_staging_left(&f, "src");
}

#[cfg(target_os = "macos")]
#[test]
fn compressing_one_folder_keeps_the_folder_in_the_archive() {
    let f = Fixture::new("zip-folder");
    f.file("src/dir/a.txt", "alpha");
    f.file("src/dir/sub/b.txt", "beta");
    let out = compress(&f, vec![f.path("src/dir")]);
    ok(&out);
    assert_eq!(
        expanded(&f.path("src/dir.zip")),
        tree(&[("dir", "<dir>"), ("dir/a.txt", "alpha"), ("dir/sub", "<dir>"), ("dir/sub/b.txt", "beta")])
    );
    no_staging_left(&f, "src");
}

#[cfg(target_os = "macos")]
#[test]
fn compressing_several_items_puts_them_at_the_top_of_archive_zip() {
    let f = Fixture::new("zip-several");
    let a = f.file("src/a.txt", "alpha");
    f.file("src/dir/b.txt", "beta");
    let link = f.path("src/link");
    std::os::unix::fs::symlink("a.txt", &link).unwrap();
    let out = compress(&f, vec![a, f.path("src/dir"), link]);
    ok(&out);
    assert_eq!(out.record.label, "Compress “a.txt”, “dir” and 1 more");
    assert_eq!(
        expanded(&f.path("src/Archive.zip")),
        tree(&[("a.txt", "alpha"), ("dir", "<dir>"), ("dir/b.txt", "beta"), ("link", "<link>")]),
        "a symlink stays a link"
    );
    no_staging_left(&f, "src");
}

#[cfg(target_os = "macos")]
#[test]
fn a_taken_archive_name_gets_finders_keep_both_name() {
    let f = Fixture::new("zip-clash");
    let a = f.file("src/a.txt", "alpha");
    let b = f.file("src/b.txt", "beta");
    f.file("src/Archive.zip", "not mine");
    f.file("src/a.txt.zip", "not mine either");
    let several = compress(&f, vec![a.clone(), b]);
    ok(&several);
    assert_eq!(several.record.results(), vec![f.path("src/Archive 2.zip")]);
    let one = compress(&f, vec![a]);
    ok(&one);
    assert_eq!(one.record.results(), vec![f.path("src/a.txt 2.zip")]);
    assert_eq!(std::fs::read_to_string(f.path("src/Archive.zip")).unwrap(), "not mine", "nothing is replaced");
}

#[cfg(target_os = "macos")]
#[test]
fn a_folder_holding_a_pipe_and_a_socket_is_compressed_without_them_and_they_are_counted() {
    use std::os::unix::net::UnixListener;
    let f = Fixture::new("zip-special");
    f.file("src/d/a.txt", "alpha");
    make_pipe(&f.path("src/d/p"));
    let _socket = UnixListener::bind(f.path("src/d/s")).unwrap();
    let plan = plan(Request::Compress { paths: paths(vec![f.path("src/d")]) }).unwrap();
    assert!(plan.compress_staged, "ditto would hang on the pipe");
    let out = compress(&f, vec![f.path("src/d")]);
    ok(&out);
    assert_eq!(out.skipped, SkippedSpecialFiles { pipes: 1, sockets: 1 });
    assert_eq!(expanded(&f.path("src/d.zip")), tree(&[("d", "<dir>"), ("d/a.txt", "alpha")]));
    no_staging_left(&f, "src");
}

#[cfg(target_os = "macos")]
#[test]
fn an_unreadable_file_fails_the_compress_and_leaves_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("zip-unreadable");
    f.file("src/d/a.txt", "alpha");
    let secret = f.file("src/d/secret.txt", "s");
    let other = f.file("src/other.txt", "o");
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
    // One folder: ditto itself (it would skip the file and exit 0).
    let one = compress(&f, vec![f.path("src/d")]);
    // Several: the staging copy.
    let several = compress(&f, vec![f.path("src/d"), other]);
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();
    for out in [one, several] {
        match &out.error {
            Some(OpError::Io(path, error)) => {
                assert_eq!(path, &secret, "the item, not the tree");
                assert!(error.to_string().contains("ermission denied"), "{error}");
            }
            other => panic!("expected the unreadable item's error, got {other:?}"),
        }
        assert!(out.record.steps.is_empty());
    }
    assert!(!f.path("src/d.zip").exists() && !f.path("src/Archive.zip").exists());
    no_staging_left(&f, "src");
}

#[cfg(target_os = "macos")]
#[test]
fn undo_trashes_the_archive_and_refuses_once_it_was_replaced() {
    let f = Fixture::new("zip-undo");
    let a = f.file("src/a.txt", "alpha");
    let out = compress(&f, vec![a.clone()]);
    ok(&out);
    let archive = f.path("src/a.txt.zip");
    let undone = undo(&out.record, &f.trash).expect("undo");
    assert!(!archive.exists(), "Undo trashed the archive");
    assert!(a.exists(), "and left the original alone");
    undo(&undone, &f.trash).expect("redo puts it back");
    assert!(archive.exists());

    let again = compress(&f, vec![f.file("src/b.txt", "beta")]);
    ok(&again);
    let b_zip = f.path("src/b.txt.zip");
    std::fs::remove_file(&b_zip).unwrap();
    std::fs::write(&b_zip, "someone else's").unwrap();
    assert!(matches!(undo(&again.record, &f.trash), Err(OpError::Changed(_))), "H1: not the archive Crow made");
    assert_eq!(std::fs::read_to_string(&b_zip).unwrap(), "someone else's");
}

#[cfg(target_os = "macos")]
#[test]
fn compress_keeps_a_name_with_a_combining_character() {
    let f = Fixture::new("zip-nfd");
    let nfd = f.file("src/e\u{301}.txt", "accent");
    let out = compress(&f, vec![nfd]);
    ok(&out);
    let archive = out.record.results().pop().unwrap();
    assert_eq!(
        archive.file_name().unwrap().to_string_lossy().trim_end_matches(".zip").chars().count(),
        "e\u{301}.txt".chars().count()
    );
    let inside = expanded(&archive);
    assert_eq!(inside.len(), 1);
    let (name, content) = inside.into_iter().next().unwrap();
    assert!(names_equal(&name, "é.txt", NameSemantics { case_sensitive: true, normalization_insensitive: true }));
    assert_eq!(content, "accent");
}

#[test]
fn compress_names_the_selection_and_skips_selected_children_of_a_selected_folder() {
    let f = Fixture::new("zip-plan");
    let a = f.file("src/dir/a.txt", "a");
    let planned = plan(Request::Compress { paths: paths(vec![f.path("src/dir"), a]) }).unwrap();
    assert_eq!(planned.items.len(), 1);
    assert_eq!(planned.items[0].target, f.path("src/dir.zip"), "one outermost item");
    assert!(!planned.compress_staged);
    assert_eq!(planned.total_bytes, 1);
    assert_eq!(request_label(&Request::Compress { paths: paths(vec![f.path("x.png")]) }), "Compress “x.png”");
    // A mixed selection (search results) lands beside the first item.
    let b = f.file("other/b.txt", "b");
    let mixed = plan(Request::Compress { paths: paths(vec![b, f.path("src/dir")]) }).unwrap();
    assert_eq!(mixed.items[0].target, f.path("other/Archive.zip"));
    assert!(mixed.compress_staged);
    assert_eq!(
        OpError::InCloudOnly(f.path("Report.pdf")).to_string(),
        "“Report.pdf” is in iCloud only. Download it first."
    );
}

/// Writes a fixed archive; with a gate, waits there (reporting progress, so a
/// cancel is seen) before writing.
struct FakeArchiver {
    gate: Option<Arc<Gate>>,
}

impl Archiver for FakeArchiver {
    fn archive(
        &self,
        _source: &Path,
        _keep_parent: bool,
        archive: &Path,
        progress: &mut dyn FnMut(u64) -> Result<(), OpError>,
    ) -> Result<(), OpError> {
        std::fs::write(archive, "partial").map_err(|e| OpError::Io(archive.to_path_buf(), Arc::new(e)))?;
        if let Some(gate) = &self.gate {
            let released = Arc::new(AtomicBool::new(false));
            let (g, r) = (gate.clone(), released.clone());
            std::thread::spawn(move || {
                g.reach();
                r.store(true, Ordering::SeqCst);
            });
            while !released.load(Ordering::SeqCst) {
                progress(0)?;
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        progress(1)?;
        std::fs::write(archive, "zip").map_err(|e| OpError::Io(archive.to_path_buf(), Arc::new(e)))
    }
}

#[test]
fn a_cancelled_compress_leaves_no_archive_or_staging_and_offers_no_pause() {
    let f = Fixture::new("zip-cancel");
    let a = f.file("src/a.txt", "alpha");
    let b = f.file("src/b.txt", "beta");
    let gate = Gate::new();
    let options = JobOptions {
        progress_interval: Duration::ZERO,
        archiver: Arc::new(FakeArchiver { gate: Some(gate.clone()) }),
        ..Default::default()
    };
    let harness = f.start(Request::Compress { paths: paths(vec![a, b]) }, options);
    assert!(!harness.job.pause_supported(), "a killed ditto can't resume");
    assert!(!harness.job.pause());
    gate.wait_reached();
    harness.job.cancel();
    let outcome = harness.terminal();
    gate.release();
    assert!(outcome.cancelled);
    assert!(outcome.record.steps.is_empty());
    assert!(!f.path("src/Archive.zip").exists());
    no_staging_left(&f, "src");
    assert!(harness.log.events().iter().any(|e| matches!(e, JobEvent::Started { pause_supported: false, .. })));
}

#[test]
fn a_fake_archiver_result_is_placed_and_recorded() {
    let f = Fixture::new("zip-fake");
    let a = f.file("src/a.txt", "alpha");
    let options = JobOptions {
        progress_interval: Duration::ZERO,
        archiver: Arc::new(FakeArchiver { gate: None }),
        ..Default::default()
    };
    let outcome = f.start(Request::Compress { paths: paths(vec![a]) }, options).terminal();
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let archive = f.path("src/a.txt.zip");
    assert_eq!(std::fs::read_to_string(&archive).unwrap(), "zip");
    assert!(matches!(&outcome.record.steps[..], [Step::Created(path, Some(_))] if *path == archive));
    no_staging_left(&f, "src");
}

// ----- Make Alias and Make Symbolic Link (M11 B1) -----

/// Writes "alias of <original>" instead of a bookmark file, so tests see what was asked.
struct FakeAliasWriter;

impl AliasWriter for FakeAliasWriter {
    fn write_alias(&self, original: &Path, alias: &Path) -> io::Result<()> {
        std::fs::write(alias, format!("alias of {}", original.display()))
    }
}

fn make_aliases(f: &Fixture, items: Vec<PathBuf>) -> Arc<Outcome> {
    let options =
        JobOptions { progress_interval: Duration::ZERO, alias_writer: Arc::new(FakeAliasWriter), ..Default::default() };
    f.start(Request::MakeAlias { paths: paths(items) }, options).terminal()
}

#[test]
fn make_symlink_names_the_link_after_the_whole_name_and_stores_the_absolute_path() {
    let f = Fixture::new("symlink");
    let a = f.file("src/a.txt", "alpha");
    let dir = f.dir("src/dir");
    let package = f.dir("src/Tool.app");
    let out = f.run(Request::MakeSymlink { paths: paths(vec![a.clone(), dir.clone(), package.clone()]) });
    ok(&out);
    let links = [f.path("src/a.txt symlink"), f.path("src/dir symlink"), f.path("src/Tool.app symlink")];
    assert_eq!(out.record.results(), links.to_vec());
    assert_eq!(out.record.label, "Make Symbolic Link to “a.txt”, “dir” and 1 more");
    for (link, original) in links.iter().zip([&a, &dir, &package]) {
        assert_eq!(&std::fs::read_link(link).unwrap(), original, "absolute, so the link can move anywhere");
    }
    // Moved to another folder, the link still reaches the original.
    let moved = f.dir("elsewhere").join("a.txt symlink");
    std::fs::rename(&links[0], &moved).unwrap();
    assert_eq!(std::fs::read_to_string(&moved).unwrap(), "alpha");
}

#[test]
fn make_symlink_takes_the_next_free_name_and_never_replaces() {
    let f = Fixture::new("symlink-clash");
    let a = f.file("a.txt", "alpha");
    f.file("a.txt symlink", "not mine");
    let out = f.run(Request::MakeSymlink { paths: paths(vec![a.clone()]) });
    ok(&out);
    assert_eq!(out.record.results(), vec![f.path("a.txt symlink 2")]);
    assert_eq!(std::fs::read_to_string(f.path("a.txt symlink")).unwrap(), "not mine");

    // A name taken between planning and running moves on to the next one.
    let planned = plan(Request::MakeSymlink { paths: paths(vec![a]) }).unwrap();
    assert_eq!(planned.items[0].target, f.path("a.txt symlink 3"));
    f.file("a.txt symlink 3", "raced");
    let out = execute(&planned, &HashMap::new(), &f.trash, &AtomicBool::new(false), &mut |_| {});
    ok(&out);
    assert_eq!(out.record.results(), vec![f.path("a.txt symlink 4")]);
    assert_eq!(std::fs::read_to_string(f.path("a.txt symlink 3")).unwrap(), "raced");
}

#[test]
fn undoing_a_symlink_trashes_the_link_and_leaves_the_original() {
    let f = Fixture::new("symlink-undo");
    let a = f.file("a.txt", "alpha");
    let out = f.run(Request::MakeSymlink { paths: paths(vec![a.clone()]) });
    ok(&out);
    let link = f.path("a.txt symlink");
    assert!(matches!(&out.record.steps[..], [Step::Created(path, Some(_))] if *path == link));
    undo(&out.record, &f.trash).expect("undo");
    assert!(link.symlink_metadata().is_err(), "the link is gone");
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "alpha", "the original is untouched");
}

#[test]
fn undo_refuses_when_the_link_was_replaced() {
    let f = Fixture::new("symlink-replaced");
    let a = f.file("a.txt", "alpha");
    let out = f.run(Request::MakeSymlink { paths: paths(vec![a]) });
    ok(&out);
    let link = f.path("a.txt symlink");
    std::fs::remove_file(&link).unwrap();
    std::fs::write(&link, "someone else's").unwrap();
    assert!(matches!(undo(&out.record, &f.trash), Err(OpError::Changed(_))));
    assert_eq!(std::fs::read_to_string(&link).unwrap(), "someone else's");
}

#[test]
fn make_alias_writes_through_the_writer_beside_each_item() {
    let f = Fixture::new("alias");
    let a = f.file("src/a.txt", "alpha");
    let dir = f.dir("src/dir");
    f.file("src/dir alias", "not mine");
    let out = make_aliases(&f, vec![a.clone(), dir.clone()]);
    assert!(out.error.is_none(), "{:?}", out.error);
    assert_eq!(out.record.results(), vec![f.path("src/a.txt alias"), f.path("src/dir alias 2")]);
    assert_eq!(out.record.label, "Make Alias of “a.txt” and “dir”");
    assert_eq!(std::fs::read_to_string(f.path("src/a.txt alias")).unwrap(), format!("alias of {}", a.display()));
    assert_eq!(std::fs::read_to_string(f.path("src/dir alias")).unwrap(), "not mine", "nothing is replaced");
    no_staging_left(&f, "src");
    undo(&out.record, &f.trash).expect("undo");
    assert!(!f.path("src/a.txt alias").exists());
    assert!(a.exists() && dir.exists());
}

#[test]
fn make_alias_without_a_writer_fails_and_leaves_nothing() {
    let f = Fixture::new("alias-none");
    let a = f.file("a.txt", "alpha");
    let out = f.run(Request::MakeAlias { paths: paths(vec![a]) });
    assert!(out.error.is_some());
    assert!(out.record.steps.is_empty());
    assert!(!f.path("a.txt alias").exists());
    no_staging_left(&f, "");
}

#[test]
fn link_names_keep_non_utf8_and_combining_characters() {
    use std::os::unix::ffi::OsStrExt;
    let f = Fixture::new("symlink-names");
    let nfd = f.file("Cafe\u{301}.txt", "x");
    let raw = f.root.join(std::ffi::OsStr::from_bytes(b"bad\xff.txt"));
    if std::fs::write(&raw, "y").is_err() {
        // APFS refuses invalid UTF-8 names; the combining character still counts.
        let out = f.run(Request::MakeSymlink { paths: paths(vec![nfd]) });
        ok(&out);
        assert_eq!(out.record.results(), vec![f.path("Cafe\u{301}.txt symlink")]);
        return;
    }
    let out = f.run(Request::MakeSymlink { paths: paths(vec![nfd, raw]) });
    ok(&out);
    assert_eq!(
        out.record.results(),
        vec![f.path("Cafe\u{301}.txt symlink"), f.root.join(std::ffi::OsStr::from_bytes(b"bad\xff.txt symlink"))]
    );
}

// ----- tags (M12 A1) -----

fn tag(name: &str, color: u8) -> crate::tags::Tag {
    crate::tags::Tag::new(name, color)
}

fn set_tags(paths_: Vec<PathBuf>, add: Vec<crate::tags::Tag>, remove: Vec<&str>) -> Request {
    Request::SetTags {
        paths: paths(paths_),
        add: add.into(),
        remove: remove.into_iter().map(str::to_owned).collect::<Vec<_>>().into(),
    }
}

#[test]
fn set_tags_adds_and_removes_and_undo_puts_them_back() {
    use crate::tags::{BLUE, RED, read, write};
    let f = Fixture::new("tags");
    let a = f.file("a.txt", "a");
    let dir = f.dir("dir");
    let inner = f.file("dir/inner.txt", "i");
    write(&a, &[tag("Work", BLUE)]).unwrap();

    let out = f.run(set_tags(vec![a.clone(), dir.clone(), inner.clone()], vec![tag("Red", RED)], vec![]));
    ok(&out);
    assert_eq!(out.record.label, "Add “Red” to “a.txt”, “dir” and 1 more");
    assert_eq!(read(&a).unwrap(), vec![tag("Work", BLUE), tag("Red", RED)]);
    assert_eq!(read(&dir).unwrap(), vec![tag("Red", RED)]);
    assert_eq!(read(&inner).unwrap(), vec![tag("Red", RED)], "a folder and items inside it are each tagged");
    assert!(out.record.results().is_empty(), "tagging selects nothing new");
    assert_eq!(out.record.items().len(), 3);

    let redo = undo(&out.record, &f.trash).expect("undo");
    assert_eq!(read(&a).unwrap(), vec![tag("Work", BLUE)]);
    assert_eq!(read(&dir).unwrap(), Vec::new());
    undo(&redo, &f.trash).expect("redo");
    assert_eq!(read(&a).unwrap(), vec![tag("Work", BLUE), tag("Red", RED)]);
}

#[test]
fn set_tags_records_only_the_items_it_changed() {
    use crate::tags::{RED, read, write};
    let f = Fixture::new("tags-mixed");
    let a = f.file("a.txt", "a");
    let b = f.file("b.txt", "b");
    write(&a, &[tag("Red", RED)]).unwrap();
    let out = f.run(set_tags(vec![a.clone(), b.clone()], vec![tag("Red", RED)], vec![]));
    ok(&out);
    assert_eq!(out.record.steps.len(), 1, "a already had Red");
    assert_eq!(out.record.label, "Add “Red” to “b.txt”", "the label names only the item that changed");
    let out = f.run(set_tags(vec![a.clone(), b.clone()], vec![], vec!["Red"]));
    ok(&out);
    assert_eq!(out.record.label, "Remove “Red” from “a.txt” and “b.txt”");
    assert_eq!((read(&a).unwrap(), read(&b).unwrap()), (Vec::new(), Vec::new()));
    let out = f.run(set_tags(vec![a.clone()], vec![], vec!["Red"]));
    ok(&out);
    assert!(out.record.steps.is_empty() && !out.record.is_undoable(), "nothing to remove is no History step");
}

#[test]
fn set_tags_goes_on_past_an_item_it_cannot_write() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("tags-fail");
    let a = f.file("a.txt", "a");
    let locked = f.file("locked.txt", "l");
    let c = f.file("c.txt", "c");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o444)).unwrap();
    let out = f.run(set_tags(vec![a.clone(), locked.clone(), c.clone()], vec![tag("Work", 0)], vec![]));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
    let error = out.error.expect("the locked item is reported");
    assert!(matches!(&error, OpError::SomeFailed { failed: 1, .. }), "{error:?}");
    assert!(error.to_string().starts_with("“locked.txt”"), "{error}");
    assert_eq!(out.record.steps.len(), 2, "the others were tagged and can be undone");
    assert_eq!(crate::tags::read(&c).unwrap(), vec![tag("Work", 0)]);
}

#[test]
fn undo_of_tags_refuses_after_they_changed_outside_crow() {
    use crate::tags::{read, write};
    let f = Fixture::new("tags-changed");
    let a = f.file("a.txt", "a");
    let out = f.run(set_tags(vec![a.clone()], vec![tag("Work", 0)], vec![]));
    ok(&out);
    write(&a, &[tag("Work", 0), tag("Home", 0)]).unwrap();
    assert!(matches!(undo(&out.record, &f.trash), Err(OpError::Changed(_))));
    assert_eq!(read(&a).unwrap(), vec![tag("Work", 0), tag("Home", 0)], "Finder's change is kept");

    // A different file under the same name is not touched either.
    let out = f.run(set_tags(vec![a.clone()], vec![tag("Late", 0)], vec![]));
    ok(&out);
    std::fs::remove_file(&a).unwrap();
    std::fs::write(&a, "new").unwrap();
    write(
        &a,
        &read(&a).unwrap().into_iter().chain([tag("Work", 0), tag("Home", 0), tag("Late", 0)]).collect::<Vec<_>>(),
    )
    .unwrap();
    assert!(matches!(undo(&out.record, &f.trash), Err(OpError::Changed(_))));
}

#[test]
fn tagged_items_follow_a_later_rename() {
    use crate::tags::read;
    let f = Fixture::new("tags-forward");
    let a = f.file("a.txt", "a");
    let tagged = f.run(set_tags(vec![a.clone()], vec![tag("Work", 0)], vec![]));
    ok(&tagged);
    let renamed = f.run(Request::Rename { path: a.clone(), new_name: "b.txt".into() });
    ok(&renamed);
    let forwarded = tagged.record.forwarded([&renamed.record]).unwrap();
    undo(&forwarded, &f.trash).expect("undo finds the renamed item");
    assert_eq!(read(&f.path("b.txt")).unwrap(), Vec::new());
}

#[test]
fn tag_labels_name_the_tags() {
    let a = PathBuf::from("/x/a.png");
    let label = |add: Vec<crate::tags::Tag>, remove: Vec<&str>| request_label(&set_tags(vec![a.clone()], add, remove));
    assert_eq!(label(vec![tag("Red", 6)], vec![]), "Add “Red” to “a.png”");
    assert_eq!(label(vec![tag("Red", 6), tag("Work", 0)], vec![]), "Add “Red” and “Work” to “a.png”");
    assert_eq!(label(vec![tag("A", 0), tag("B", 0), tag("C", 0)], vec![]), "Add 3 tags to “a.png”");
    assert_eq!(label(vec![], vec!["Work"]), "Remove “Work” from “a.png”");
    assert_eq!(label(vec![tag("Red", 6)], vec!["Work"]), "Change Tags of “a.png”");
}

fn put_back_items(items: &[(&Path, &Path)], recreate_folders: bool) -> Request {
    let items: Vec<PutBackItem> = items
        .iter()
        .map(|(trashed, original)| PutBackItem { trashed: trashed.to_path_buf(), original: original.to_path_buf() })
        .collect();
    Request::PutBack { items: items.into(), recreate_folders }
}

/// Trash `rel` with the fixture's Trash and return where it went.
fn trashed(f: &Fixture, rel: &str) -> PathBuf {
    let out = f.run(Request::Trash { paths: paths(vec![f.path(rel)]) });
    ok(&out);
    match out.record.steps.as_slice() {
        [Step::Trashed { trashed, .. }] => trashed.clone(),
        steps => panic!("unexpected steps {steps:?}"),
    }
}

#[test]
fn put_back_restores_the_item_and_undo_trashes_it_through_the_trash() {
    let f = Fixture::new("put-back");
    f.file("docs/a.txt", "a");
    let before = f.snapshot();
    let in_trash = trashed(&f, "docs/a.txt");

    let out = f.run(put_back_items(&[(&in_trash, &f.path("docs/a.txt"))], false));
    ok(&out);
    assert_eq!(f.snapshot(), before);
    assert_eq!(out.record.label, "Put Back “a.txt”");
    assert!(
        matches!(out.record.steps.as_slice(), [Step::Restored { original, .. }] if *original == f.path("docs/a.txt"))
    );

    let trash = CountingTrash { inner: FolderTrash(f.root.join(".trash")), calls: AtomicU64::new(0) };
    let undone = undo(&out.record, &trash).expect("undo");
    assert_eq!(trash.calls.load(Ordering::Relaxed), 1, "undo trashes through the Trash, so Put Back keeps working");
    assert!(!f.path("docs/a.txt").exists());
    assert_eq!(undone.label, "Undo Put Back “a.txt”");
    undo(&undone, &trash).expect("redo puts it back again");
    assert_eq!(f.snapshot(), before);
}

#[test]
fn put_back_keeps_both_when_the_name_is_taken() {
    let f = Fixture::new("put-back-taken");
    f.file("a.txt", "old");
    let first = trashed(&f, "a.txt");
    f.file("a.txt", "new");
    let second = f.file(".trash/other-a.txt", "older");

    let out = f.run(put_back_items(&[(&first, &f.path("a.txt")), (&second, &f.path("a.txt"))], false));
    ok(&out);
    assert_eq!(std::fs::read_to_string(f.path("a.txt")).unwrap(), "new", "nothing is replaced");
    assert_eq!(std::fs::read_to_string(f.path("a 2.txt")).unwrap(), "old");
    assert_eq!(std::fs::read_to_string(f.path("a 3.txt")).unwrap(), "older");
    assert_eq!(out.record.label, "Put Back “a.txt” and “a.txt”", "two items, both named");
}

#[test]
fn put_back_asks_before_recreating_a_missing_folder_and_undo_removes_it_again() {
    let f = Fixture::new("put-back-gone");
    f.file("Projects/2026/a.txt", "a");
    let in_trash = trashed(&f, "Projects/2026/a.txt");
    std::fs::remove_dir_all(f.path("Projects")).unwrap();
    let before = f.snapshot();
    let original = f.path("Projects/2026/a.txt");

    match plan(put_back_items(&[(&in_trash, &original)], false)) {
        Err(OpError::FolderGone(folder)) => assert_eq!(folder, f.path("Projects"), "the outermost missing folder"),
        other => panic!("expected FolderGone, got {other:?}"),
    }
    assert!(in_trash.exists(), "nothing moved");

    let out = f.run(put_back_items(&[(&in_trash, &original)], true));
    ok(&out);
    assert_eq!(std::fs::read_to_string(&original).unwrap(), "a");
    assert!(matches!(
        out.record.steps.as_slice(),
        [Step::Created(projects, _), Step::Created(year, _), Step::Restored { .. }]
            if *projects == f.path("Projects") && *year == f.path("Projects/2026")
    ));
    assert_eq!(out.record.label, "Put Back “a.txt”");

    let undone = undo(&out.record, &f.trash).expect("undo");
    assert_eq!(f.snapshot(), before, "the item and the recreated folders are in the Trash again");
    assert_eq!(undone.label, "Undo Put Back “a.txt”");
}

#[test]
fn put_back_of_an_item_no_longer_in_the_trash_fails() {
    let f = Fixture::new("put-back-missing");
    let gone = f.path(".trash/9-a.txt");
    assert!(
        matches!(plan(put_back_items(&[(&gone, &f.path("a.txt"))], false)), Err(OpError::NotFound(p)) if p == gone)
    );
}

#[test]
fn put_back_refuses_an_item_swapped_in_the_trash_after_planning() {
    let f = Fixture::new("put-back-swapped");
    f.file("a.txt", "a");
    let in_trash = trashed(&f, "a.txt");
    let planned = plan(put_back_items(&[(&in_trash, &f.path("a.txt"))], false)).expect("plan");
    std::fs::remove_file(&in_trash).unwrap();
    std::fs::write(&in_trash, "someone else's").unwrap();
    let out = execute(&planned, &HashMap::new(), &f.trash, &AtomicBool::new(false), &mut |_| {});
    assert!(matches!(out.error, Some(OpError::Changed(_))), "{:?}", out.error);
    assert!(!f.path("a.txt").exists());
}

#[test]
fn put_back_does_not_recreate_a_folder_deleted_after_planning_without_consent() {
    let f = Fixture::new("put-back-late-gone");
    f.file("docs/a.txt", "a");
    let in_trash = trashed(&f, "docs/a.txt");
    let planned = plan(put_back_items(&[(&in_trash, &f.path("docs/a.txt"))], false)).expect("plan");
    std::fs::remove_dir(f.path("docs")).unwrap();
    let out = execute(&planned, &HashMap::new(), &f.trash, &AtomicBool::new(false), &mut |_| {});
    assert!(matches!(&out.error, Some(OpError::FolderGone(p)) if *p == f.path("docs")), "{:?}", out.error);
    assert!(!f.path("docs").exists());
    assert!(in_trash.exists());
}

// ----- Get Info's changes -----

fn set_metadata(paths_: Vec<PathBuf>, change: crate::attributes::Change) -> Request {
    Request::SetMetadata { paths: paths(paths_), change }
}

fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn mode_of(path: &Path) -> u32 {
    crate::attributes::attributes(path).unwrap().mode
}

#[test]
fn a_permission_change_records_what_changed_and_undoes() {
    use crate::attributes::{Access, Change, Who};
    let f = Fixture::new("mode");
    let a = f.file("a.txt", "a");
    let b = f.file("b.txt", "b");
    chmod(&a, 0o644);
    chmod(&b, 0o664);
    let change = Change::Mode { who: Who::Group, access: Access::ReadWrite };
    let out = f.run(set_metadata(vec![a.clone(), b.clone()], change));
    ok(&out);
    assert_eq!((mode_of(&a), mode_of(&b)), (0o664, 0o664));
    assert_eq!(out.record.steps.len(), 1, "b already was Read & Write");
    assert_eq!(out.record.label, "Change Permissions of “a.txt”");
    assert!(out.record.results().is_empty());

    let redo = undo(&out.record, &f.trash).expect("undo");
    assert_eq!((mode_of(&a), mode_of(&b)), (0o644, 0o664));
    undo(&redo, &f.trash).expect("redo");
    assert_eq!(mode_of(&a), 0o664);

    chmod(&a, 0o600);
    assert!(matches!(undo(&out.record, &f.trash), Err(OpError::Changed(_))));
    assert_eq!(mode_of(&a), 0o600, "the outside change is kept");
}

#[test]
fn lock_and_hide_extension_undo_and_a_locked_item_says_so() {
    use crate::attributes::{Access, Change, Who, attributes};
    let f = Fixture::new("lock");
    let a = f.file("a.txt", "a");
    let b = f.file("b.txt", "b");

    let hidden = f.run(set_metadata(vec![a.clone()], Change::HideExtension(true)));
    ok(&hidden);
    assert_eq!(hidden.record.label, "Hide Extension of “a.txt”");
    assert!(attributes(&a).unwrap().hidden_extension);
    undo(&hidden.record, &f.trash).expect("undo");
    assert!(!attributes(&a).unwrap().hidden_extension);

    let lock = f.run(set_metadata(vec![a.clone()], Change::Locked(true)));
    ok(&lock);
    assert_eq!(lock.record.label, "Lock “a.txt”");
    let refused =
        f.run(set_metadata(vec![a.clone(), b.clone()], Change::Mode { who: Who::Owner, access: Access::ReadOnly }));
    let error = refused.error.expect("a is locked");
    assert_eq!(error.to_string(), "“a.txt” is locked");
    assert_eq!(refused.record.steps.len(), 1, "b still changed");

    let redo = undo(&lock.record, &f.trash).expect("undo unlocks");
    assert!(!attributes(&a).unwrap().locked);
    let again = undo(&redo, &f.trash).expect("redo locks");
    assert!(attributes(&a).unwrap().locked);
    undo(&again, &f.trash).expect("unlock for cleanup");
}

#[test]
fn someone_elses_item_is_named_and_the_rest_apply() {
    use crate::attributes::{Access, Change, Who, attributes};
    let f = Fixture::new("eperm");
    let mine = f.file("mine.txt", "m");
    chmod(&mine, 0o600);
    // Root's, and the change asks for what it does not have, so a write is tried.
    let theirs = PathBuf::from("/etc/hosts");
    assert!(!attributes(Path::new("/private/etc/hosts")).unwrap().owned, "the tests don't run as root");
    let out = f.run(set_metadata(
        vec![PathBuf::from("/private/etc/hosts"), mine.clone()],
        Change::Mode { who: Who::Everyone, access: Access::ReadWrite },
    ));
    let error = out.error.expect("root's file is reported");
    assert_eq!(error.to_string(), "You don't have permission to change “hosts”", "{theirs:?}");
    assert_eq!(mode_of(&mine), 0o606);
    assert_eq!(out.record.steps.len(), 1);
}

#[test]
fn apply_to_enclosed_items_is_one_step_and_undo_gets_back_in() {
    use crate::attributes::Change;
    let f = Fixture::new("enclosed");
    let top = f.dir("top");
    let sub = f.dir("top/sub");
    let file = f.file("top/sub/a.txt", "a");
    let tool = f.file("top/tool", "t");
    let outside = f.file("outside.txt", "o");
    std::os::unix::fs::symlink(&outside, f.path("top/link")).unwrap();
    for (path, mode) in [(&sub, 0o755), (&file, 0o644), (&tool, 0o755), (&outside, 0o644)] {
        chmod(path, mode);
    }
    let all = || (mode_of(&sub), mode_of(&file), mode_of(&tool), mode_of(&outside));

    // Giving more: folders change before their contents.
    chmod(&top, 0o770);
    let out = f.run(set_metadata(vec![top.clone(), sub.clone()], Change::Enclosed));
    ok(&out);
    assert_eq!(all(), (0o770, 0o660, 0o771, 0o644), "the link's target is left alone");
    assert_eq!(out.record.label, "Apply Permissions to Enclosed Items of “top”");
    assert_eq!(out.record.steps.len(), 3);
    undo(&out.record, &f.trash).expect("undo");
    assert_eq!(all(), (0o755, 0o644, 0o755, 0o644));

    // Taking search away: contents first, so both the walk and Undo can get in.
    chmod(&top, 0o600);
    // The top folder itself has to be searchable for the walk.
    let refused = f.run(set_metadata(vec![top.clone()], Change::Enclosed));
    assert!(refused.error.is_some() && refused.record.steps.is_empty(), "{:?}", refused.error);
    chmod(&top, 0o700);
    chmod(&sub, 0o755);
    let out = f.run(set_metadata(vec![top.clone()], Change::Enclosed));
    ok(&out);
    assert_eq!(all(), (0o700, 0o600, 0o711, 0o644));
    let redo = undo(&out.record, &f.trash).expect("undo");
    assert_eq!(all(), (0o755, 0o644, 0o755, 0o644));
    undo(&redo, &f.trash).expect("redo");
    assert_eq!(all(), (0o700, 0o600, 0o711, 0o644));
}

#[test]
fn taking_read_away_from_a_folder_changes_what_is_selected_inside_it_first() {
    use crate::attributes::{Access, Change, Who};
    let f = Fixture::new("nested");
    let dir = f.dir("dir");
    let inner = f.file("dir/a.txt", "a");
    chmod(&dir, 0o755);
    chmod(&inner, 0o644);
    let change = Change::Mode { who: Who::Owner, access: Access::NoAccess };
    let out = f.run(set_metadata(vec![dir.clone(), inner.clone()], change));
    ok(&out);
    assert_eq!(out.record.steps.len(), 2);
    assert_eq!(mode_of(&dir), 0o055);
    undo(&out.record, &f.trash).expect("undo restores the folder first");
    assert_eq!((mode_of(&dir), mode_of(&inner)), (0o755, 0o644));
}

fn set_lock(path: &Path, locked: bool) {
    crate::attributes::write(path, crate::attributes::Value::Locked(locked)).unwrap();
}

fn locked(path: &Path) -> bool {
    crate::attributes::is_locked(path)
}

/// Unlock a tree so the fixture can be removed.
fn unlock_all(dir: &Path) {
    if locked(dir) {
        set_lock(dir, false);
    }
    if dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            unlock_all(&entry.path());
        }
    }
}

fn no_leftovers(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with(".crow-"), "left behind: {name}");
    }
}

#[test]
fn rename_and_move_refuse_a_locked_item_and_name_it() {
    let f = Fixture::new("locked-rename");
    let a = f.file("a.txt", "a");
    let into = f.dir("into");
    set_lock(&a, true);
    let rename = Request::Rename { path: a.clone(), new_name: "b.txt".into() };
    let move_it = Request::Move { paths: paths(vec![a.clone()]), into: into.clone() };
    for request in [rename, move_it] {
        let error = plan(request).expect_err("refused before anything runs");
        assert_eq!(error.to_string(), "“a.txt” is locked");
    }
    assert!(a.exists() && locked(&a));

    // Inside a locked folder, the folder is what's in the way.
    let inner = f.file("folder/inner.txt", "i");
    set_lock(&f.path("folder"), true);
    let out = f.run(Request::Rename { path: inner.clone(), new_name: "x.txt".into() });
    assert_eq!(out.error.map(|e| e.to_string()).as_deref(), Some("“folder” is locked"));
    assert_eq!(
        plan(Request::Trash { paths: paths(vec![inner]) }).err().map(|e| e.to_string()).as_deref(),
        Some("“folder” is locked")
    );
    unlock_all(&f.path(""));
}

#[test]
fn trashing_a_locked_item_asks_first_and_keeps_it_locked_through_undo_and_redo() {
    let f = Fixture::new("locked-trash");
    let a = f.file("a.txt", "a");
    let b = f.file("b.txt", "b");
    set_lock(&a, true);
    let both = paths(vec![a.clone(), b.clone()]);
    let error = plan(Request::Trash { paths: both.clone() }).expect_err("asks");
    assert!(matches!(&error, OpError::TrashLocked(items) if *items == [a.clone()]), "{error:?}");
    assert!(a.exists() && b.exists(), "nothing moved");

    let out = f.run(Request::TrashLocked { paths: both });
    ok(&out);
    assert_eq!(out.record.label, "Trash “a.txt” and “b.txt”");
    let in_trash = match &out.record.steps[0] {
        Step::Trashed { trashed, .. } => trashed.clone(),
        other => panic!("{other:?}"),
    };
    assert!(!a.exists() && locked(&in_trash), "locked in the Trash too");

    let redo = undo(&out.record, &f.trash).expect("undo");
    assert!(a.exists() && locked(&a) && b.exists());
    let again = undo(&redo, &f.trash).expect("redo");
    assert!(!a.exists() && !b.exists());
    undo(&again, &f.trash).expect("and back once more");
    assert!(a.exists() && locked(&a));
    unlock_all(&f.path(""));
}

#[test]
fn a_locked_item_copies_and_duplicates_locked_and_leaves_nothing_behind() {
    let f = Fixture::new("locked-copy");
    let a = f.file("a.txt", "a");
    let tree = f.dir("tree");
    f.file("tree/kept.txt", "k");
    f.file("tree/sub/deep.txt", "d");
    let into = f.dir("into");
    set_lock(&a, true);
    set_lock(&f.path("tree/kept.txt"), true);
    set_lock(&f.path("tree/sub"), true);
    set_lock(&tree, true);

    let duplicate = f.run(Request::Duplicate { paths: paths(vec![a.clone(), tree.clone()]) });
    ok(&duplicate);
    let copy = f.run(Request::Copy { paths: paths(vec![a.clone(), tree.clone()]), into: into.clone() });
    ok(&copy);
    for dir in [f.path(""), into.clone()] {
        no_leftovers(&dir);
    }
    for copied in ["a copy.txt", "tree copy", "tree copy/kept.txt", "tree copy/sub", "into/a.txt", "into/tree"] {
        assert!(locked(&f.path(copied)), "{copied}");
    }
    assert_eq!(std::fs::read_to_string(f.path("into/tree/sub/deep.txt")).unwrap(), "d");

    // Undo trashes Crow's own copies, locked as they are; Redo brings them back.
    let redo = undo(&copy.record, &f.trash).expect("undo");
    assert!(!f.path("into/a.txt").exists() && !f.path("into/tree").exists());
    undo(&redo, &f.trash).expect("redo");
    assert!(locked(&f.path("into/a.txt")) && locked(&f.path("into/tree")));
    unlock_all(&f.path(""));
}

#[test]
fn a_cancelled_copy_of_a_tree_with_locked_items_leaves_nothing_behind() {
    let f = Fixture::new("locked-cancel");
    let tree = f.dir("tree");
    f.file("tree/a.txt", "a");
    let into = f.dir("into");
    set_lock(&f.path("tree/a.txt"), true);
    // Hold the job once the copy is staged, locked item and all, until Cancel is in.
    let (reached, resume) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let (at, go) = (reached.clone(), resume.clone());
    let hooks = TestHooks {
        after_stage: Some(Arc::new(move || {
            at.wait();
            go.wait();
        })),
        ..Default::default()
    };
    let planned = plan(Request::Copy { paths: paths(vec![tree]), into: into.clone() }).unwrap();
    let job = Job::spawn(planned, job_options(hooks), Arc::new(FolderTrash(f.path(".trash"))), |_| {}).unwrap();
    reached.wait();
    job.cancel();
    resume.wait();
    assert!(job.wait().cancelled);
    no_leftovers(&into);
    assert!(!into.join("tree").exists());
    unlock_all(&f.path(""));
}

#[test]
fn undo_leaves_alone_a_copy_the_user_locked_later() {
    let f = Fixture::new("locked-later");
    let a = f.file("a.txt", "a");
    let out = f.run(Request::Duplicate { paths: paths(vec![a]) });
    ok(&out);
    let copy = f.path("a copy.txt");
    set_lock(&copy, true);
    let error = undo(&out.record, &f.trash).expect_err("refused");
    assert_eq!(error.to_string(), "“a copy.txt” is locked");
    assert!(copy.exists() && locked(&copy));
    unlock_all(&f.path(""));
}

#[test]
fn put_back_returns_a_locked_item_locked() {
    let f = Fixture::new("locked-put-back");
    let a = f.file("a.txt", "a");
    set_lock(&a, true);
    let trashed = match f.run(Request::TrashLocked { paths: paths(vec![a.clone()]) }).record.steps.as_slice() {
        [Step::Trashed { trashed, .. }] => trashed.clone(),
        other => panic!("{other:?}"),
    };
    let items = vec![PutBackItem { trashed, original: a.clone() }];
    let out = f.run(Request::PutBack { items: items.into(), recreate_folders: false });
    ok(&out);
    assert!(a.exists() && locked(&a));
    let redo = undo(&out.record, &f.trash).expect("undo trashes it again");
    assert!(!a.exists());
    undo(&redo, &f.trash).expect("redo");
    assert!(a.exists() && locked(&a));
    unlock_all(&f.path(""));
}

#[test]
fn open_with_is_set_per_file_and_undone() {
    use crate::attributes::read_open_with;
    let f = Fixture::new("open-with");
    let a = f.file("a.txt", "a");
    let b = f.file("b.txt", "b");
    crate::attributes::write_open_with(&b, Some(b"old")).unwrap();
    let request = Request::SetOpenWith { paths: paths(vec![a.clone(), b.clone()]), value: Arc::from(&b"new"[..]) };
    let out = f.run(request.clone());
    ok(&out);
    assert_eq!(out.record.label, "Change Open With of “a.txt” and “b.txt”");
    assert_eq!(read_open_with(&a).unwrap().as_deref(), Some(&b"new"[..]));
    assert!(f.run(request).record.steps.is_empty(), "already so");

    let redo = undo(&out.record, &f.trash).expect("undo");
    assert_eq!(read_open_with(&a).unwrap(), None);
    assert_eq!(read_open_with(&b).unwrap().as_deref(), Some(&b"old"[..]));
    undo(&redo, &f.trash).expect("redo");
    assert_eq!(read_open_with(&a).unwrap().as_deref(), Some(&b"new"[..]));
    crate::attributes::write_open_with(&a, None).unwrap();
    assert!(matches!(undo(&out.record, &f.trash), Err(OpError::Changed(_) | OpError::PartlyUndone { .. })));
}

#[test]
fn deleting_for_good_takes_locked_items_and_folders_with_locked_items_inside() {
    let f = Fixture::new("locked-delete");
    let a = f.file("a.txt", "a");
    let tree = f.dir("tree");
    f.file("tree/plain.txt", "p");
    f.file("tree/sub/kept.txt", "k");
    let outside = f.file("outside.txt", "o");
    std::os::unix::fs::symlink(&outside, f.path("tree/link")).unwrap();
    for locked in [&a, &outside, &f.path("tree/sub/kept.txt"), &f.path("tree/sub"), &tree] {
        set_lock(locked, true);
    }
    assert_eq!(
        crate::attributes::locked_within(&[a.clone(), tree.clone()]),
        [a.clone(), tree.clone(), f.path("tree/sub"), f.path("tree/sub/kept.txt")],
        "folders before their contents, links not followed"
    );
    let out = f.run(Request::DeletePermanently { paths: paths(vec![a.clone(), tree.clone()]) });
    ok(&out);
    assert!(!a.exists() && !tree.exists());
    assert!(locked(&outside), "the link's target keeps its lock");
    unlock_all(&f.path(""));
}

#[test]
fn a_delete_that_cannot_finish_removes_nothing_and_keeps_the_locks() {
    let f = Fixture::new("locked-parent");
    let folder = f.dir("folder");
    let inner = f.dir("folder/inner");
    f.file("folder/inner/kept.txt", "k");
    set_lock(&f.path("folder/inner/kept.txt"), true);
    set_lock(&folder, true);
    let out = f.run(Request::DeletePermanently { paths: paths(vec![inner.clone()]) });
    assert_eq!(out.error.map(|e| e.to_string()).as_deref(), Some("“folder” is locked"));
    assert!(locked(&f.path("folder/inner/kept.txt")) && inner.exists());
    unlock_all(&f.path(""));
}

#[test]
fn replacing_a_locked_item_says_so_and_keeps_it() {
    let f = Fixture::new("replace-locked");
    f.file("src/a.txt", "new");
    let target = f.file("dest/a.txt", "old");
    set_lock(&target, true);
    let request = Request::Copy { paths: paths(vec![f.path("src/a.txt")]), into: f.path("dest") };
    let out = f.run_with(request, &HashMap::from([(target.clone(), Resolution::Replace)]));
    assert_eq!(out.error.map(|e| e.to_string()).as_deref(), Some("“a.txt” is locked"));
    assert!(out.record.steps.is_empty());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    assert!(locked(&target));
    no_leftovers(&f.path("dest"));
    unlock_all(&f.path(""));
}

#[test]
fn a_locked_copy_replaces_an_item_and_undo_brings_the_old_one_back() {
    let f = Fixture::new("locked-replaces");
    let source = f.file("src/a.txt", "new");
    let target = f.file("dest/a.txt", "old");
    set_lock(&source, true);
    let request = Request::Copy { paths: paths(vec![source]), into: f.path("dest") };
    let out = f.run_with(request, &HashMap::from([(target.clone(), Resolution::Replace)]));
    ok(&out);
    assert!(std::fs::read_to_string(&target).unwrap() == "new" && locked(&target));
    no_leftovers(&f.path("dest"));
    let redo = undo(&out.record, &f.trash).expect("undo");
    assert!(std::fs::read_to_string(&target).unwrap() == "old" && !locked(&target));
    undo(&redo, &f.trash).expect("redo");
    assert!(std::fs::read_to_string(&target).unwrap() == "new" && locked(&target));
    unlock_all(&f.path(""));
}

#[test]
fn apply_to_enclosed_items_goes_on_past_a_locked_item() {
    use crate::attributes::Change;
    let f = Fixture::new("enclosed-locked");
    let top = f.dir("top");
    let [a, b, c] = ["top/a.txt", "top/b.txt", "top/c.txt"].map(|name| f.file(name, "x"));
    for path in [&a, &b, &c] {
        chmod(path, 0o644);
    }
    chmod(&top, 0o700);
    set_lock(&b, true);
    let out = f.run(set_metadata(vec![top], Change::Enclosed));
    assert_eq!(out.error.map(|e| e.to_string()).as_deref(), Some("“b.txt” is locked"));
    assert_eq!((mode_of(&a), mode_of(&b), mode_of(&c)), (0o600, 0o644, 0o600));
    assert_eq!(out.record.steps.len(), 2);
    undo(&out.record, &f.trash).expect("undo");
    assert_eq!((mode_of(&a), mode_of(&c)), (0o644, 0o644));
    unlock_all(&f.path(""));
}

#[test]
fn a_cancelled_apply_to_enclosed_items_undoes_what_it_changed() {
    use crate::attributes::Change;
    let f = Fixture::new("enclosed-cancel");
    let top = f.dir("top");
    let files: Vec<PathBuf> = (0..20).map(|i| f.file(&format!("top/f{i:02}.txt"), "x")).collect();
    for file in &files {
        chmod(file, 0o644);
    }
    chmod(&top, 0o700);
    let planned = plan(set_metadata(vec![top], Change::Enclosed)).unwrap();
    let cancel = AtomicBool::new(false);
    let mut reported = 0;
    let out = execute(&planned, &HashMap::new(), &f.trash, &cancel, &mut |_| {
        reported += 1;
        if reported == 5 {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    });
    assert!(out.cancelled);
    let changed = files.iter().filter(|file| mode_of(file) == 0o600).count();
    assert!(changed > 0 && changed < files.len(), "stopped partway: {changed}");
    assert_eq!(out.record.steps.len(), changed, "every change is recorded");
    undo(&out.record, &f.trash).expect("undo");
    assert!(files.iter().all(|file| mode_of(file) == 0o644));
}
