//! The installed apps Open With ▸ Other… chooses from: the `.app` bundles in the usual
//! Applications folders and one level of folders inside them (Utilities, an app vendor's
//! folder), as Finder's "Choose Application" lists them.

use std::path::{Path, PathBuf};

/// The folders apps live in: `/Applications`, `/System/Applications` and `~/Applications`.
pub fn application_folders(home: &Path) -> Vec<PathBuf> {
    vec![PathBuf::from("/Applications"), PathBuf::from("/System/Applications"), home.join("Applications")]
}

/// Every `.app` bundle in `folders` and in their direct subfolders, each once, in the
/// order found. A missing or unreadable folder is skipped. Reads the disk: call it off
/// the main thread.
pub fn list_applications(folders: &[PathBuf]) -> Vec<PathBuf> {
    let mut apps = Vec::new();
    for folder in folders {
        for entry in read_folder(folder) {
            if is_app(&entry) {
                apps.push(entry);
            } else if entry.is_dir() {
                apps.extend(read_folder(&entry).into_iter().filter(|inner| is_app(inner)));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    apps.retain(|app| seen.insert(app.clone()));
    apps
}

fn read_folder(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    let mut paths: Vec<PathBuf> = entries.filter_map(|entry| entry.ok().map(|entry| entry.path())).collect();
    paths.sort();
    paths
}

fn is_app(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("app")) && path.is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_one_level_down_count_and_other_things_do_not() {
        let root = tempfile::tempdir().unwrap();
        let apps = root.path().join("Applications");
        for dir in
            ["Editor.app/Contents", "Utilities/Terminal.app", "Vendor/Tool.app", "Vendor/Deep/Hidden.app", "Plain"]
        {
            std::fs::create_dir_all(apps.join(dir)).unwrap();
        }
        std::fs::write(apps.join("notes.app"), "a file, not a bundle").unwrap();
        let other = root.path().join("Other");
        std::fs::create_dir_all(other.join("Second.app")).unwrap();
        let listed = list_applications(&[apps.clone(), root.path().join("missing"), other.clone(), apps.clone()]);
        assert_eq!(
            listed,
            [
                apps.join("Editor.app"),
                apps.join("Utilities/Terminal.app"),
                apps.join("Vendor/Tool.app"),
                other.join("Second.app"),
            ]
        );
    }

    #[test]
    fn the_folders_are_finders() {
        let folders = application_folders(Path::new("/Users/someone"));
        assert_eq!(folders[2], PathBuf::from("/Users/someone/Applications"));
        assert!(folders.contains(&PathBuf::from("/System/Applications")));
    }
}
