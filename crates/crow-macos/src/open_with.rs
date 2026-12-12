//! Open With: the apps Launch Services offers for files, and opening files in one of them.
//!
//! The lookups read the Launch Services database, so they run on a background thread
//! (`NSWorkspace` answers from any thread); only the menu's icons are drawn on the main
//! thread, from the same cache as the rows' icons.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_foundation::{
    NSArray, NSBundle, NSDictionary, NSError, NSNumber, NSPropertyListFormat, NSPropertyListSerialization, NSString,
    NSURL, ns_string,
};

use crate::{localized_display_name_at, ns_url};

/// One app that can open the files, with the name Finder shows for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenWithApp {
    pub path: PathBuf,
    pub name: String,
}

/// The apps for a set of files: the one they open in by default first, when they share it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenWithApps {
    pub apps: Vec<OpenWithApp>,
    /// `apps[0]` is the files' default app.
    pub has_default: bool,
}

/// Up to this many files are asked about one by one; a larger selection asks once per
/// extension, so a right-click on thousands of files still opens its menu at once.
pub const LOOKUP_EACH_UP_TO: usize = 64;

/// The files whose apps decide Open With for `paths`: all of them in a small selection
/// (one file can carry its own "Open with" choice from Get Info), else the first file of
/// each extension, case ignored. Files without an extension share one lookup.
pub fn lookup_paths(paths: &[PathBuf]) -> Vec<&PathBuf> {
    if paths.len() <= LOOKUP_EACH_UP_TO {
        return paths.iter().collect();
    }
    let mut seen = HashSet::new();
    paths.iter().filter(|path| seen.insert(path.extension().map(|ext| ext.to_string_lossy().to_lowercase()))).collect()
}

/// The apps that open every one of `paths` (Finder's rule for a mixed selection). The
/// shared default app comes first; the rest follow by name. Large selections are asked
/// about once per extension ([`lookup_paths`]). Blocks on Launch Services: call it off the
/// main thread.
pub fn apps_to_open(paths: &[PathBuf]) -> OpenWithApps {
    autoreleasepool(|_| {
        let workspace = NSWorkspace::sharedWorkspace();
        let mut shared: Option<Vec<PathBuf>> = None;
        let mut defaults: HashSet<Option<PathBuf>> = HashSet::new();
        for path in lookup_paths(paths) {
            let url = ns_url(path);
            let apps: Vec<PathBuf> =
                workspace.URLsForApplicationsToOpenURL(&url).iter().filter_map(|url| url_path(&url)).collect();
            defaults.insert(workspace.URLForApplicationToOpenURL(&url).and_then(|url| url_path(&url)));
            shared = Some(match shared {
                None => apps,
                Some(before) => before.into_iter().filter(|app| apps.contains(app)).collect(),
            });
        }
        let default = (defaults.len() == 1).then(|| defaults.into_iter().next().flatten()).flatten();
        let named = shared.unwrap_or_default().into_iter().map(|path| (app_name(&path), path)).collect();
        ordered(named, default.as_deref())
    })
}

/// `apps` as the submenu lists them: the default first, then by name, case ignored. Two
/// apps with one name (two copies of an editor) say which folder each is in.
fn ordered(apps: Vec<(String, PathBuf)>, default: Option<&Path>) -> OpenWithApps {
    let mut seen = HashSet::new();
    let mut apps: Vec<(String, PathBuf)> = apps.into_iter().filter(|(_, path)| seen.insert(path.clone())).collect();
    apps.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then_with(|| a.1.cmp(&b.1)));
    let has_default = match default.and_then(|default| apps.iter().position(|(_, path)| path == default)) {
        Some(at) => {
            let app = apps.remove(at);
            apps.insert(0, app);
            true
        }
        None => false,
    };
    let names: Vec<String> = apps.iter().map(|(name, _)| name.to_lowercase()).collect();
    let apps = apps
        .into_iter()
        .map(|(name, path)| {
            let twins = names.iter().filter(|other| **other == name.to_lowercase()).count() > 1;
            let name = match path.parent().and_then(Path::file_name) {
                Some(folder) if twins => format!("{name} ({})", folder.to_string_lossy()),
                _ => name,
            };
            OpenWithApp { path, name }
        })
        .collect();
    OpenWithApps { apps, has_default }
}

/// The name Finder shows for an app, without ".app".
pub fn app_name(path: &Path) -> String {
    let name = localized_display_name_at(path);
    name.strip_suffix(".app").map(str::to_owned).unwrap_or(name)
}

/// Open `paths` together in `app`, as Finder's Open With does. Returns at once; the app
/// reports its own errors.
pub fn open_with_app(paths: &[PathBuf], app: &Path) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    if !app.exists() {
        return Err(format!("“{}” is no longer there", app_name(app)));
    }
    autoreleasepool(|_| {
        let urls: Vec<Retained<NSURL>> = paths.iter().map(|path| ns_url(path)).collect();
        let configuration = NSWorkspaceOpenConfiguration::configuration();
        NSWorkspace::sharedWorkspace().openURLs_withApplicationAtURL_configuration_completionHandler(
            &NSArray::from_retained_slice(&urls),
            &ns_url(app),
            &configuration,
            None,
        );
    });
    Ok(())
}

/// What Finder stores on a file to open it in `app` (the
/// `com.apple.LaunchServices.OpenWith` attribute). Reads the app's bundle: call
/// it off the main thread.
pub fn open_with_value(app: &Path) -> Result<Vec<u8>, String> {
    let missing = || format!("“{}” can't be used to open files", app_name(app));
    autoreleasepool(|_| {
        let identifier = NSBundle::bundleWithURL(&ns_url(app)).and_then(|bundle| bundle.bundleIdentifier());
        let identifier = identifier.ok_or_else(missing)?;
        let path = NSString::from_str(app.to_str().ok_or_else(missing)?);
        let version = NSNumber::new_i32(0);
        let keys = [ns_string!("version"), ns_string!("path"), ns_string!("bundleidentifier")];
        let values: [&AnyObject; 3] = [&version, &path, &identifier];
        let plist = NSDictionary::from_slices(&keys, &values);
        // SAFETY: a dictionary of strings and a number is a property list.
        let data = unsafe {
            NSPropertyListSerialization::dataWithPropertyList_format_options_error(
                &plist,
                NSPropertyListFormat::BinaryFormat_v1_0,
                0,
            )
        };
        data.map(|data| data.to_vec()).map_err(|_| missing())
    })
}

/// Make `app` open every file of `like`'s type, as Get Info's Change All does. The
/// system asks the user first for some types, so this waits for its answer: call it
/// off the main thread.
pub fn set_default_app(app: &Path, like: &Path) -> Result<(), String> {
    let (sender, answer) = mpsc::channel();
    autoreleasepool(|_| {
        let handler = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: AppKit passes a valid error or null.
            let error = unsafe { error.as_ref() }.map(|error| error.localizedDescription().to_string());
            sender.send(error).ok();
        });
        NSWorkspace::sharedWorkspace().setDefaultApplicationAtURL_toOpenContentTypeOfFileAtURL_completionHandler(
            &ns_url(app),
            &ns_url(like),
            Some(&handler),
        );
    });
    match answer.recv() {
        Ok(None) => Ok(()),
        Ok(Some(error)) => Err(error),
        Err(_) => Err("macOS didn't answer".to_owned()),
    }
}

fn url_path(url: &NSURL) -> Option<PathBuf> {
    url.path().map(|path| PathBuf::from(path.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_apps_open_with_value_is_finders_dictionary() {
        let value = open_with_value(Path::new("/System/Applications/TextEdit.app")).expect("TextEdit");
        let has = |text: &str| value.windows(text.len()).any(|window| window == text.as_bytes());
        assert!(value.starts_with(b"bplist00"));
        for part in ["version", "bundleidentifier", "com.apple.TextEdit", "/System/Applications/TextEdit.app"] {
            assert!(has(part), "{part}");
        }
        assert!(open_with_value(Path::new("/no/such.app")).is_err());
    }

    fn app(name: &str, path: &str) -> (String, PathBuf) {
        (name.to_owned(), PathBuf::from(path))
    }

    #[test]
    fn the_default_leads_and_the_rest_follow_by_name() {
        let apps = vec![
            app("TextEdit", "/System/Applications/TextEdit.app"),
            app("bbedit", "/Applications/BBEdit.app"),
            app("CotEditor", "/Applications/CotEditor.app"),
        ];
        let listed = ordered(apps, Some(Path::new("/Applications/CotEditor.app")));
        let names: Vec<&str> = listed.apps.iter().map(|app| app.name.as_str()).collect();
        assert_eq!(names, ["CotEditor", "bbedit", "TextEdit"]);
        assert!(listed.has_default);
    }

    #[test]
    fn no_shared_default_lists_by_name_only() {
        let apps = vec![app("Safari", "/Applications/Safari.app"), app("Firefox", "/Applications/Firefox.app")];
        let listed = ordered(apps, None);
        assert_eq!(listed.apps[0].name, "Firefox");
        assert!(!listed.has_default);
        let listed = ordered(vec![app("Safari", "/Applications/Safari.app")], Some(Path::new("/Applications/X.app")));
        assert!(!listed.has_default, "a default that can't open all of them isn't listed first");
    }

    #[test]
    fn twins_say_where_they_are_and_repeats_go() {
        let apps = vec![
            app("Xcode", "/Applications/Xcode.app"),
            app("Xcode", "/Users/Shared/Beta/Xcode.app"),
            app("Xcode", "/Applications/Xcode.app"),
        ];
        let names: Vec<String> = ordered(apps, None).apps.into_iter().map(|app| app.name).collect();
        assert_eq!(names, ["Xcode (Applications)", "Xcode (Beta)"]);
    }

    #[test]
    fn a_text_file_opens_in_textedit_among_others() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        let listed = apps_to_open(&[file]);
        assert!(
            listed.apps.iter().any(|app| app.path.ends_with("TextEdit.app")),
            "{:?}",
            listed.apps.iter().map(|app| &app.name).collect::<Vec<_>>()
        );
        assert!(listed.has_default);
    }

    #[test]
    fn a_small_selection_asks_about_every_file() {
        let paths: Vec<PathBuf> = (0..LOOKUP_EACH_UP_TO).map(|i| PathBuf::from(format!("/t/{i}.txt"))).collect();
        assert_eq!(lookup_paths(&paths).len(), LOOKUP_EACH_UP_TO);
    }

    #[test]
    fn a_large_selection_asks_once_per_extension() {
        let mut paths: Vec<PathBuf> = (0..5000).map(|i| PathBuf::from(format!("/t/{i}.txt"))).collect();
        paths.push(PathBuf::from("/t/Photo.PNG"));
        paths.push(PathBuf::from("/t/other.png"));
        paths.push(PathBuf::from("/t/README"));
        paths.push(PathBuf::from("/t/LICENSE"));
        let asked: Vec<&str> = lookup_paths(&paths).iter().map(|path| path.to_str().unwrap()).collect();
        assert_eq!(asked, ["/t/0.txt", "/t/Photo.PNG", "/t/README"]);
    }

    #[test]
    fn the_same_file_twice_lists_each_app_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.nothingopensthis");
        std::fs::write(&file, "x").unwrap();
        let listed = apps_to_open(&[file.clone(), file]);
        assert_eq!(listed.apps.len(), listed.apps.iter().map(|app| &app.path).collect::<HashSet<_>>().len());
    }
}
