//! Finder package classification. The app supplies the native type lookup.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

/// Finder's kHasBundle flag, also used on extensionless package directories.
pub(crate) const HAS_BUNDLE: u16 = 0x2000;

/// Package classification stored with a listing row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Package {
    #[default]
    Ordinary,
    Extension,
    Bundle,
    /// The displayed kind changed after this row was placed in a Kind sort.
    ExtensionSortedAsFolder,
    FolderSortedAsExtension,
}

impl Package {
    pub(crate) fn cached(path: &Path, flags: u16) -> Self {
        Self::classify(path, flags, cached_extension)
    }

    pub(crate) fn resolve(path: &Path, flags: u16) -> Self {
        Self::classify(path, flags, resolve_extension)
    }

    fn classify(path: &Path, flags: u16, is_package: impl FnOnce(&str) -> bool) -> Self {
        if flags & HAS_BUNDLE != 0 {
            Self::Bundle
        } else if path.extension().and_then(|ext| ext.to_str()).is_some_and(is_package) {
            Self::Extension
        } else {
            Self::Ordinary
        }
    }
}

const PACKAGE_EXTS: &[&str] = &["app", "bundle", "framework", "photoslibrary", "pkg"];

fn fallback(ext: &str) -> bool {
    PACKAGE_EXTS.iter().any(|known| known.eq_ignore_ascii_case(ext))
}

fn normalized(ext: &str) -> Cow<'_, str> {
    if ext.bytes().any(|byte| byte.is_ascii_uppercase()) || !ext.is_ascii() {
        Cow::Owned(ext.to_lowercase())
    } else {
        Cow::Borrowed(ext)
    }
}

type Answer = Arc<OnceLock<bool>>;

struct PackageTypes {
    lookup: fn(&str) -> bool,
    answers: Mutex<HashMap<String, Answer>>,
}

impl PackageTypes {
    fn new(lookup: fn(&str) -> bool) -> Self {
        Self { lookup, answers: Mutex::new(HashMap::new()) }
    }

    fn cached(&self, ext: &str) -> Option<bool> {
        self.answers.lock().unwrap().get(normalized(ext).as_ref())?.get().copied()
    }

    fn resolve(&self, ext: &str) -> bool {
        let ext = normalized(ext);
        let answer = {
            let mut answers = self.answers.lock().unwrap();
            if let Some(answer) = answers.get(ext.as_ref()) {
                if let Some(answer) = answer.get() {
                    return *answer;
                }
                answer.clone()
            } else {
                let answer = Arc::new(OnceLock::new());
                answers.insert(ext.to_string(), answer.clone());
                answer
            }
        };
        // A slow extension lookup doesn't hold the map lock. Readers can use
        // the fallback while the one worker for this extension is in flight.
        *answer.get_or_init(|| (self.lookup)(&ext))
    }
}

static TYPES: OnceLock<PackageTypes> = OnceLock::new();

/// Install the filesystem's package type lookup once at app startup.
pub fn install_package_types(lookup: fn(&str) -> bool) {
    TYPES.get_or_init(|| PackageTypes::new(lookup));
}

pub(crate) fn cached_extension(ext: &str) -> bool {
    #[cfg(test)]
    if let Some(answer) =
        TEST_TYPES.with_borrow(|types| types.as_ref().map(|types| types.cached(ext).unwrap_or_else(|| fallback(ext))))
    {
        return answer;
    }
    TYPES.get().and_then(|types| types.cached(ext)).unwrap_or_else(|| fallback(ext))
}

/// This can consult Launch Services. Call from a background worker.
pub(crate) fn resolve_extension(ext: &str) -> bool {
    if ext.is_empty() {
        return false;
    }
    #[cfg(test)]
    if let Some(answer) = TEST_TYPES.with_borrow(|types| types.as_ref().map(|types| types.resolve(ext))) {
        return answer;
    }
    TYPES.get().map_or_else(|| fallback(ext), |types| types.resolve(ext))
}

#[cfg(test)]
thread_local! {
    static TEST_TYPES: std::cell::RefCell<Option<PackageTypes>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_test_types(lookup: fn(&str) -> bool, test: impl FnOnce()) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_TYPES.with_borrow_mut(|types| *types = None);
        }
    }
    TEST_TYPES.with_borrow_mut(|types| *types = Some(PackageTypes::new(lookup)));
    let _reset = Reset;
    test();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn answers_are_cached_case_insensitively_including_misses() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let types = PackageTypes::new(|extension| {
            CALLS.fetch_add(1, Ordering::Relaxed);
            extension == "rtfd"
        });
        assert_eq!(types.cached("RTFD"), None);
        assert!(types.resolve("RTFD"));
        assert_eq!(types.cached("rtfd"), Some(true));
        assert!(types.resolve("Rtfd"));
        assert!(!types.resolve("FOLDER"));
        assert!(!types.resolve("folder"));
        assert_eq!(types.cached("folder"), Some(false));
        assert_eq!(CALLS.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn learned_types_are_shared_by_listing_sizes_space_and_duplicate() {
        use crate::ops::{Request, plan};
        use crate::sizes::{Cancel, measure};
        use crate::space::{LeafKind, scan};

        with_test_types(
            |ext| ext == "rtfd",
            || {
                let dir = crate::test_support::TempDir::new("crow-fs-packages-");
                let package = dir.join("Notes.RTFD");
                let plain = dir.join("plain.folder");
                std::fs::create_dir_all(package.join("Contents")).unwrap();
                std::fs::write(package.join("Contents/file"), b"package").unwrap();
                std::fs::create_dir(&plain).unwrap();
                std::fs::write(plain.join("file"), b"plain").unwrap();
                std::fs::write(dir.join("ordinary.rtfd"), b"file").unwrap();

                let listed = || {
                    let mut entries = Vec::new();
                    crate::list_dir_cached(&dir, false, |batch| entries.extend(batch)).unwrap();
                    entries
                };
                let mut initial = listed();
                assert!(initial.iter().all(|entry| !entry.is_package()), "first paint uses the fallback");

                let size = measure(&dir, &Cancel::new()).unwrap();
                assert_eq!(size.items, 4, "package, ordinary folder, and two files");
                assert_eq!(size.bytes, 16, "the package's contents still contribute bytes");
                let learned = listed();
                assert!(learned.iter().find(|entry| entry.path == package).unwrap().is_package());
                assert!(!learned.iter().find(|entry| entry.name == "ordinary.rtfd").unwrap().is_package());
                let row = initial.iter_mut().find(|entry| entry.path == package).unwrap();
                row.resolve_package_in_kind_order();
                assert!(row.is_package());
                assert!(!row.sorts_as_package(), "a late kind lookup keeps the row's position");
                row.reset_package_sort();
                assert!(row.sorts_as_package(), "a requested sort uses the learned kind");

                let tree = scan(&dir, &Cancel::new(), &mut |_| {}).unwrap();
                assert_eq!(tree.root.totals.items, size.items);
                assert!(tree.root.files.iter().any(|leaf| leaf.name == "Notes.RTFD" && leaf.kind == LeafKind::Package));
                let duplicate = plan(Request::Duplicate { paths: vec![package, plain].into() }).unwrap();
                assert_eq!(duplicate.items[0].target, dir.join("Notes copy.RTFD"));
                assert_eq!(duplicate.items[1].target, dir.join("plain.folder copy"));
            },
        );
    }

    #[test]
    fn package_rule_uses_the_type_or_the_bundle_bit() {
        with_test_types(
            |ext| ext == "rtfd",
            || {
                assert_eq!(Package::resolve(Path::new("Notes.RTFD"), 0), Package::Extension);
                assert_eq!(Package::resolve(Path::new("plain.folder"), 0), Package::Ordinary);
                assert_eq!(Package::resolve(Path::new("flagged"), HAS_BUNDLE), Package::Bundle);
                assert_eq!(Package::resolve(Path::new("plain.folder"), HAS_BUNDLE), Package::Bundle);
            },
        );
    }
}
