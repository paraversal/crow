use super::*;
use crate::sizes::{Cache, measure};
use std::os::unix::ffi::OsStringExt;

fn temp_dir(name: &str) -> crate::test_support::CleanTree {
    crate::test_support::CleanTree::new(&format!("crow-fs-space-{name}-"))
}

fn write(path: &Path, bytes: usize) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }
    std::fs::write(path, vec![b'x'; bytes]).expect("write file");
}

fn scanned(root: &Path) -> SpaceTree {
    scan(root, &Cancel::new(), &mut |_| {}).expect("scan")
}

/// Every folder's totals in the tree equal `sizes::measure` of that folder.
fn assert_matches_measure(tree: &SpaceTree) {
    let measures = tree.folder_measures();
    assert!(!measures.is_empty());
    for (path, _inode, got) in measures {
        let want = measure(&path, &Cancel::new()).expect("measure");
        assert_eq!(got, want, "{}", path.display());
    }
}

#[test]
fn totals_match_measure_for_every_folder() {
    let root = temp_dir("match");
    write(&root.join("a.txt"), 10);
    write(&root.join("sub/b.txt"), 20);
    write(&root.join("sub/deep/c.txt"), 30);
    write(&root.join("App.app/Contents/file"), 7);
    write(&root.join("App.app/Contents/inner/file"), 9);
    std::fs::create_dir(root.join("empty")).unwrap();
    std::os::unix::fs::symlink("sub", root.join("link")).unwrap();
    std::os::unix::fs::symlink("link", root.join("loop")).unwrap();
    let tree = scanned(&root);
    assert_eq!(tree.root.totals.logical, 10 + 20 + 30 + 7 + 9 + root_link_bytes(&root));
    assert_matches_measure(&tree);
}

fn root_link_bytes(root: &Path) -> u64 {
    ["link", "loop"].iter().map(|name| std::fs::symlink_metadata(root.join(name)).unwrap().len()).sum()
}

#[test]
fn hard_links_count_once_inside_a_folder_and_across_sibling_folders() {
    let root = temp_dir("links");
    write(&root.join("one/a"), 100);
    std::fs::hard_link(root.join("one/a"), root.join("one/b")).unwrap();
    std::fs::create_dir(root.join("two")).unwrap();
    std::fs::hard_link(root.join("one/a"), root.join("two/c")).unwrap();
    std::fs::create_dir_all(root.join("two/nested")).unwrap();
    std::fs::hard_link(root.join("one/a"), root.join("two/nested/d")).unwrap();
    write(&root.join("two/own"), 5);
    let tree = scanned(&root);
    assert_eq!(tree.root.totals.logical, 105, "the shared file counts once at the root");
    assert_eq!(tree.root.totals.items, 3 + 4 + 1, "one, two, nested; a, b, c, d; own");
    // Each folder alone counts the link it holds, as `measure` of that folder does.
    assert_matches_measure(&tree);
    let one = tree.node(&root.join("one")).unwrap();
    let two = tree.node(&root.join("two")).unwrap();
    assert_eq!(one.totals.logical, 100);
    assert_eq!(two.totals.logical, 105);
}

#[test]
fn a_package_is_one_item_and_one_leaf_with_its_contents_summed() {
    let root = temp_dir("package");
    write(&root.join("App.app/Contents/file"), 10);
    write(&root.join("App.app/Contents/sub/file"), 20);
    write(&root.join("normal/file"), 5);
    let tree = scanned(&root);
    assert_eq!(tree.root.totals.logical, 35);
    assert_eq!(tree.root.totals.items, 3, "App.app, normal and normal/file");
    assert_eq!(tree.root.totals.folders, 2);
    assert_eq!(tree.root.children.len(), 1, "the package is not a folder node");
    assert_eq!(tree.root.children[0].name, "normal");
    let app = tree.root.files.iter().find(|leaf| leaf.name == "App.app").expect("App.app leaf");
    assert_eq!(app.kind, LeafKind::Package);
    assert_eq!(app.logical, 30);
}

#[test]
fn symlinks_are_leaves_and_never_followed() {
    let root = temp_dir("symlinks");
    std::os::unix::fs::symlink("b", root.join("a")).unwrap();
    std::os::unix::fs::symlink("a", root.join("b")).unwrap();
    std::fs::create_dir(root.join("real")).unwrap();
    write(&root.join("real/inside"), 100);
    std::os::unix::fs::symlink("real", root.join("to-dir")).unwrap();
    let tree = scanned(&root);
    assert_eq!(tree.root.children.len(), 1);
    assert_eq!(tree.root.totals.folders, 1);
    assert_eq!(tree.root.totals.items, 5);
    assert!(tree.root.files.iter().filter(|leaf| leaf.kind == LeafKind::Symlink).count() == 3);
    assert_matches_measure(&tree);
}

#[test]
fn an_unreadable_folder_is_counted_and_listed_with_its_path() {
    use std::os::unix::fs::PermissionsExt;
    let root = temp_dir("unreadable");
    write(&root.join("ok.txt"), 5);
    write(&root.join("sub/inner.txt"), 6);
    let locked = root.join("sub/locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let tree = scanned(&root);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(tree.root.totals.unreadable, 1);
    assert_eq!(tree.unreadable, vec![locked.clone()]);
    assert_eq!(tree.root.totals.logical, 11);
    assert_eq!(tree.node(&root.join("sub")).unwrap().totals.unreadable, 1);
    assert_eq!(tree.node(&locked).unwrap().totals.logical, 0, "it has a node, empty");
}

#[test]
fn an_unreadable_root_or_a_file_is_none() {
    use std::os::unix::fs::PermissionsExt;
    let root = temp_dir("unreadable-root");
    write(&root.join("f"), 1);
    assert!(scan(&root.join("f"), &Cancel::new(), &mut |_| {}).is_none(), "not a folder");
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(scan(&root, &Cancel::new(), &mut |_| {}).is_none());
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_sparse_file_has_more_logical_than_allocated_bytes() {
    let root = temp_dir("sparse");
    let path = root.join("sparse.bin");
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(50_000_000).unwrap();
    drop(file);
    write(&root.join("small.txt"), 10);
    let tree = scanned(&root);
    assert_eq!(tree.root.totals.logical, 50_000_010);
    assert!(
        tree.root.totals.alloc < 10_000_000,
        "allocated {} should be far below the logical size",
        tree.root.totals.alloc
    );
}

#[test]
fn allocated_bytes_match_the_portable_walk() {
    let root = temp_dir("alloc");
    write(&root.join("a"), 5000);
    write(&root.join("b"), 1);
    write(&root.join("c"), 300_000);
    let tree = scanned(&root);
    let mut portable = Vec::new();
    portable_items(&root, &mut |items| {
        portable.extend(items);
        true
    })
    .unwrap();
    let (size, alloc) = portable.iter().fold((0, 0), |(s, a), item| (s + item.size, a + item.alloc));
    assert_eq!(tree.root.totals.logical, size);
    assert_eq!(tree.root.totals.alloc, alloc);
}

#[test]
fn each_folder_keeps_its_largest_files_and_totals_the_rest() {
    let root = temp_dir("top");
    for n in 1..=10usize {
        write(&root.join(format!("f{n:02}")), n * 10);
    }
    let tree = scan_with(&root, 3, &Cancel::new(), &mut |_| {}).expect("scan");
    let names: Vec<_> = tree.root.files.iter().map(|leaf| leaf.name.to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["f10", "f09", "f08"]);
    assert_eq!(tree.root.rest.count, 7);
    assert_eq!(tree.root.rest.logical, (1..=7).map(|n| n * 10).sum::<u64>());
    let kept: u64 = tree.root.files.iter().map(|leaf| leaf.logical).sum();
    assert_eq!(kept + tree.root.rest.logical, tree.root.totals.logical, "nothing is lost");
    assert_eq!(tree.root.totals.items, 10);
}

#[test]
fn a_huge_folder_stays_bounded_while_scanning() {
    let root = temp_dir("bounded");
    for n in 0..500usize {
        write(&root.join(format!("file-{n:04}")), n + 1);
    }
    let tree = scan_with(&root, 5, &Cancel::new(), &mut |_| {}).expect("scan");
    assert_eq!(tree.root.files.len(), 5);
    assert_eq!(tree.root.files[0].logical, 500);
    assert_eq!(tree.root.rest.count, 495);
    assert_eq!(tree.root.totals.logical, (1..=500u64).sum::<u64>());
}

#[test]
fn children_are_sorted_by_allocated_size_then_name() {
    let root = temp_dir("sorted");
    write(&root.join("small/f"), 10);
    write(&root.join("big/f"), 200_000);
    write(&root.join("mid/f"), 50_000);
    let tree = scanned(&root);
    let names: Vec<_> = tree.root.children.iter().map(|c| c.name.to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["big", "mid", "small"]);
}

#[test]
fn a_cancelled_scan_is_none() {
    let root = temp_dir("cancel");
    write(&root.join("a"), 1);
    let cancel = Cancel::new();
    cancel.cancel();
    assert!(scan(&root, &cancel, &mut |_| {}).is_none());
}

#[test]
fn cancelling_from_the_progress_callback_stops_between_folders() {
    let root = temp_dir("cancel-mid");
    for n in 0..20 {
        write(&root.join(format!("d{n:02}/f")), 1);
    }
    let cancel = Cancel::new();
    let mut reports = 0;
    let result = scan_impl(
        &root,
        TOP_FILES,
        &cancel,
        &mut |_| {
            reports += 1;
            cancel.cancel();
        },
        Duration::ZERO,
        None,
    );
    assert!(result.is_none());
    assert_eq!(reports, 1, "no folder is walked after the cancel");
}

#[test]
fn a_fake_device_boundary_is_not_crossed_and_is_listed() {
    let root = temp_dir("boundary");
    write(&root.join("a"), 10);
    write(&root.join("sub/b"), 20);
    let tree = scan_impl(&root, TOP_FILES, &Cancel::new(), &mut |_| {}, PROGRESS_EVERY, Some(u64::MAX)).expect("scan");
    assert_eq!(tree.root.totals, Totals::default());
    assert_eq!(tree.skipped, vec![Skipped { path: root.join("sub"), reason: SkipReason::OtherVolume }]);
}

#[test]
fn progress_lists_the_roots_folders_in_listing_order_with_partial_totals() {
    let root = temp_dir("progress");
    for name in ["x", "y", "z"] {
        write(&root.join(name).join("f"), 100);
    }
    let mut last: Option<Progress> = None;
    let tree = scan_impl(&root, TOP_FILES, &Cancel::new(), &mut |p| last = Some(p.clone()), Duration::ZERO, None)
        .expect("scan");
    let last = last.expect("a report");
    let mut names: Vec<_> = last.children.iter().map(|c| c.name.to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, ["x", "y", "z"], "every root folder is there from the first report");
    assert!(last.logical <= tree.root.totals.logical);
    assert!(last.children.iter().all(|c| c.logical <= 100));
}

#[test]
fn a_non_utf8_name_is_kept_as_is() {
    let root = temp_dir("non-utf8");
    let name = std::ffi::OsString::from_vec(vec![b'b', 0xff, b'd']);
    // APFS refuses names that are not valid UTF-8; the scan must still not break where they exist.
    let path = root.join(&name);
    if std::fs::write(&path, b"12345").is_err() {
        write(&root.join("plain"), 5);
        let tree = scanned(&root);
        assert_eq!(tree.root.totals.logical, 5);
        return;
    }
    let tree = scanned(&root);
    assert_eq!(tree.root.files[0].name, name);
    let mut cache = Cache::default();
    tree.feed(&mut cache, 1, 1, 100);
    assert!(cache.get(&root).is_some());
}

#[test]
fn feeding_the_cache_gives_what_measure_gives() {
    let root = temp_dir("feed");
    write(&root.join("a/x"), 100);
    write(&root.join("a/b/y"), 2000);
    write(&root.join("c/z"), 3);
    let tree = scanned(&root);
    let mut cache = Cache::default();
    tree.feed(&mut cache, 7, 9, 1000);
    for folder in [root.to_path_buf(), root.join("a"), root.join("a/b"), root.join("c")] {
        let cached = cache.get(&folder).expect("cached");
        let want = measure(&folder, &Cancel::new()).unwrap();
        assert_eq!((cached.bytes, cached.items), (want.bytes, want.items), "{}", folder.display());
        assert_eq!(cached.event_id, 7);
        assert!(!cached.stale);
    }
    // A limit keeps the largest folders.
    let mut small = Cache::default();
    tree.feed(&mut small, 0, 0, 2);
    assert!(small.get(&root).is_some() && small.get(&root.join("a")).is_some());
    assert_eq!(small.len(), 2);
}

#[test]
fn the_firmlinked_data_volume_is_left_out_of_the_cache_feed_for_its_ancestors() {
    let node = |name: &str, logical: u64, children: Vec<Node>| Node {
        name: name.into(),
        inode: 1,
        totals: Totals { logical, ..Totals::default() },
        children,
        files: Vec::new(),
        rest: Rest::default(),
    };
    let tree = SpaceTree {
        root_path: PathBuf::from("/"),
        root: node("/", 10, vec![node("System", 5, vec![node("Volumes", 4, vec![])]), node("Users", 5, vec![])]),
        unreadable: Vec::new(),
        skipped: vec![Skipped { path: PathBuf::from(DATA_VOLUME), reason: SkipReason::FirmlinkedData }],
        scanned_at: SystemTime::now(),
        elapsed: Duration::ZERO,
    };
    let fed: Vec<_> = tree.folder_measures().into_iter().map(|(path, _, _)| path).collect();
    assert_eq!(fed, vec![PathBuf::from("/Users")], "/, /System and /System/Volumes would count Data in `measure`");
}

#[test]
fn merging_subtrees_counts_a_shared_link_and_icloud_bytes_once() {
    let item = |size, dataless| Item {
        name: "f".into(),
        kind: ItemKind::File,
        finder_flags: 0,
        dev: 1,
        fileid: 42,
        nlink: 2,
        size,
        alloc: 0,
        dataless,
    };
    let mut left = Acc::default();
    left.file(&item(100, true), true);
    let mut right = Acc::default();
    right.file(&item(100, true), true);
    right.file(&item(100, true), true);
    assert_eq!(right.t.hardlinks, 1);
    left.merge(right);
    assert_eq!((left.t.logical, left.t.cloud, left.t.items, left.t.hardlinks), (100, 100, 3, 2));
}

#[test]
fn node_lookup_follows_the_tree() {
    let root = temp_dir("lookup");
    write(&root.join("a/b/f"), 1);
    let tree = scanned(&root);
    assert!(tree.node(&root.join("a/b")).is_some());
    assert!(tree.node(&root.join("a/missing")).is_none());
    assert!(tree.node(Path::new("/elsewhere")).is_none());
    assert_eq!(tree.node(&root).unwrap().totals.items, 3);
}

/// `CROW_SPACE_ROOT=<folder> cargo test -p crow-fs --release space_scan_report -- --ignored --nocapture`:
/// time, tree size and peak memory of one scan, for the progress file.
#[test]
#[ignore = "reads a real folder; set CROW_SPACE_ROOT"]
fn space_scan_report() {
    let Some(root) = std::env::var_os("CROW_SPACE_ROOT") else { return };
    let root = PathBuf::from(root);
    if std::env::var_os("CROW_SPACE_MEASURE").is_some() {
        let started = Instant::now();
        let measured = measure(&root, &Cancel::new()).expect("measure");
        println!("sizes::measure of {}: {:.2?}, {} items", root.display(), started.elapsed(), measured.items);
    }
    let before = peak_rss();
    let started = Instant::now();
    let mut reports = 0;
    let tree = scan(&root, &Cancel::new(), &mut |_| reports += 1).expect("scan");
    let took = started.elapsed();
    let after = peak_rss();
    let mut nodes = 0u64;
    let mut stack = vec![&tree.root];
    while let Some(node) = stack.pop() {
        nodes += 1;
        stack.extend(node.children.iter());
    }
    println!(
        "space scan of {}: {:.2?}, {} folder nodes, {} items, logical {}, allocated {}, in iCloud {}, \
         {} unreadable, {} skipped, {} progress reports, peak RSS {} MB (before the scan {} MB)",
        root.display(),
        took,
        nodes,
        tree.root.totals.items,
        crate::human_size(tree.root.totals.logical),
        crate::human_size(tree.root.totals.alloc),
        crate::human_size(tree.root.totals.cloud),
        tree.root.totals.unreadable,
        tree.skipped.len(),
        reports,
        after / 1_000_000,
        before / 1_000_000,
    );
    for skipped in tree.skipped.iter().take(20) {
        println!("  skipped {:?}: {}", skipped.reason, skipped.path.display());
    }
    for path in tree.unreadable.iter().take(10) {
        println!("  unreadable: {}", path.display());
    }
    for child in tree.root.children.iter().take(12) {
        println!(
            "  {:<24} on disk {:>10}  files {:>10}  iCloud {:>10}",
            child.name.to_string_lossy(),
            crate::human_size(child.totals.alloc),
            crate::human_size(child.totals.logical),
            crate::human_size(child.totals.cloud)
        );
    }
}

fn peak_rss() -> u64 {
    // SAFETY: getrusage fills the struct we hand it.
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        usage.ru_maxrss as u64 // bytes on macOS
    }
}

#[test]
fn caches_logs_and_system_scratch_are_quiet_changes() {
    let home = Path::new("/Users/me");
    let own = [PathBuf::from("/Users/me/.config/crow")];
    for quiet in [
        "/Users/me/Library/Caches/com.x/db",
        "/Users/me/Library/Logs",
        "/private/var/folders/ab/T",
        "/var/log/system.log",
        "/Library/Caches/a",
        "/Library/Logs/DiagnosticReports",
        "/Users/me/.config/crow/folder-sizes.json",
    ] {
        assert!(is_quiet_change(Path::new(quiet), home, &own), "{quiet}");
    }
    for loud in [
        "/Users/me/Documents/a.txt",
        "/Users/me/Library/Application Support/x",
        "/Users/me/Library",
        "/Applications/A.app",
        "/Users/other/Library/Caches",
    ] {
        assert!(!is_quiet_change(Path::new(loud), home, &own), "{loud}");
    }
}

#[test]
fn deep_small_files_are_counted_in_the_rest_but_deep_big_files_are_kept() {
    let root = temp_dir("deep");
    write(&root.join("a/b/c/d/small.txt"), 10);
    write(&root.join("a/b/c/d/big.bin"), 1_200_000);
    write(&root.join("a/b/c/shallow.txt"), 10);
    write(&root.join("top.txt"), 10);
    let tree = scanned(&root);
    let d = tree.node(&root.join("a/b/c/d")).expect("d");
    assert_eq!(d.files.len(), 1);
    assert_eq!(d.files[0].name, "big.bin");
    assert_eq!((d.rest.count, d.rest.logical), (1, 10));
    let c = tree.node(&root.join("a/b/c")).expect("c");
    assert_eq!(c.files.len(), 1, "depth 3 keeps small files");
    assert_eq!(tree.root.files.len(), 1);
    assert_matches_measure(&tree);
}
