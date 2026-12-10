//! Shared plumbing for Crow's config files: where they live, writing them without
//! losing the user's comments, and `~` in paths.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use toml_edit::DocumentMut;

/// `$CROW_STATE_DIR`, else `$XDG_STATE_HOME/crow`, else `~/.local/state/crow`: data
/// Crow keeps for itself (recent folders), as opposed to settings people edit.
pub fn state_dir() -> PathBuf {
    if let Some(dir) = env::var_os("CROW_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(dir).join("crow");
    }
    home().join(".local").join("state").join("crow")
}

/// `$CROW_CACHE_DIR`, else `~/Library/Caches/crow` on macOS, else
/// `$XDG_CACHE_HOME/crow`, else `~/.cache/crow`: data that can be re-computed
/// (folder sizes). Time Machine skips `~/Library/Caches`, so losing it is cheap.
pub fn cache_dir() -> PathBuf {
    if let Some(dir) = env::var_os("CROW_CACHE_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(target_os = "macos")]
    {
        home().join("Library").join("Caches").join("crow")
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(dir) = env::var_os("XDG_CACHE_HOME") {
            return PathBuf::from(dir).join("crow");
        }
        home().join(".cache").join("crow")
    }
}

pub fn home() -> PathBuf {
    env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

/// `~` and `~/…` against `home`; anything else as written.
pub fn expand_home(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with('/') => home.join(&rest[1..]),
        _ => PathBuf::from(path),
    }
}

/// `~/…` for paths in `home`, so config files read naturally and survive a new user name.
pub fn abbreviate_home(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// The file a write to `path` should replace: `path` itself, or the end of its chain of
/// symlinks, which need not exist yet.
fn link_target(path: &Path) -> io::Result<PathBuf> {
    let mut target = path.to_path_buf();
    // macOS gives up after 32 links, so a longer chain is a loop.
    for _ in 0..32 {
        let Ok(next) = fs::read_link(&target) else { return Ok(target) };
        // A relative link starts at its own folder; `join` keeps an absolute one as is.
        target = target.parent().unwrap_or(Path::new("")).join(next);
    }
    Err(io::Error::other("too many levels of symbolic links"))
}

/// The folders outside `dir` that hold the targets of its symlinked files (dotfiles
/// managed with stow, say). A watcher on `dir` does not see edits made there.
pub fn linked_dirs(dir: &Path) -> BTreeSet<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else { return BTreeSet::new() };
    let own = dir.canonicalize().ok();
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_symlink()))
        .map(|entry| entry.path())
        // A linked folder is not a config file.
        .filter(|path| !path.is_dir())
        .filter_map(|path| link_target(&path).ok()?.parent()?.canonicalize().ok())
        .filter(|parent| Some(parent) != own.as_ref())
        .collect()
}

/// Write via a temp file and rename, so a watcher (or a crash) never sees half a file.
/// A symlinked `path` stays a link: its target is the file replaced.
pub fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let target = link_target(path)?;
    let path = target.as_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // Unique per call: two saves of one file from this process must not share a temp.
    let tmp = path.with_file_name(format!(".{file_name}.{}.{}.tmp", std::process::id(), next_temp_id()));
    let result = fs::write(&tmp, text).and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn next_temp_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A TOML error with the line it points at: "line 12: unknown field `sortt`".
/// Error strings keep this prefix so `file_message` can put the path before it.
pub fn parse_error(error: &toml::de::Error, text: &str) -> String {
    match error.span() {
        Some(span) => {
            let head = text.get(..span.start.min(text.len())).unwrap_or(text);
            let line = head.matches('\n').count() + 1;
            format!("line {line}: {}", error.message())
        }
        None => error.message().to_owned(),
    }
}

/// Join an error with its file: "views.toml line 12: …", "sidebar.toml: …".
pub fn file_message(path: &Path, message: String) -> String {
    match message.strip_prefix("line ") {
        Some(rest) => format!("{} line {rest}", path.display()),
        None => format!("{}: {message}", path.display()),
    }
}

/// Set `key` in `table`, keeping the comment and spacing written beside the old
/// value, so an edit from Crow does not eat `# my note`.
pub fn set_value(table: &mut toml_edit::Table, key: &str, mut new: toml_edit::Value) {
    if let Some(old) = table.get(key).and_then(toml_edit::Item::as_value) {
        *new.decor_mut() = old.decor().clone();
    }
    table[key] = toml_edit::Item::Value(new);
}

/// Read `path` as an editable document (`default` if it doesn't exist), let `edit`
/// change it, and write it back with every comment the user wrote still in place.
pub fn edit_toml(
    path: &Path,
    default: &str,
    edit: impl FnOnce(&mut DocumentMut) -> Result<(), String>,
) -> Result<(), String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => default.to_owned(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut doc: DocumentMut = text.parse().map_err(|e| format!("{}: {e}", path.display()))?;
    edit(&mut doc)?;
    write_atomic(path, &doc.to_string()).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_saves_of_one_file_never_share_a_temp_file() {
        let dir = crate::test_support::TempDir::new("crow-atomic-");
        let path = dir.join("recent.json");
        let threads: Vec<_> = (0..8)
            .map(|n| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for round in 0..50 {
                        write_atomic(&path, &format!("{n}-{round}")).expect("every save succeeds");
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert!(std::fs::read_to_string(&path).unwrap().contains('-'));
        let leftovers = std::fs::read_dir(&*dir).unwrap().count();
        assert_eq!(leftovers, 1, "no temp files are left behind");
    }

    #[test]
    fn saves_through_a_symlink_and_keeps_it() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (config, dotfiles) = (dir.path().join("config"), dir.path().join("dotfiles"));
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&dotfiles).unwrap();
        fs::write(dotfiles.join("sidebar.toml"), "old").unwrap();
        // A relative link to a link, as stow and hand-made setups leave them.
        symlink("../dotfiles/sidebar.toml", config.join("hop.toml")).unwrap();
        symlink("hop.toml", config.join("sidebar.toml")).unwrap();

        write_atomic(&config.join("sidebar.toml"), "new").unwrap();

        assert!(config.join("sidebar.toml").is_symlink());
        assert!(config.join("hop.toml").is_symlink());
        assert_eq!(fs::read_to_string(dotfiles.join("sidebar.toml")).unwrap(), "new");
        assert_eq!(fs::read_dir(&dotfiles).unwrap().count(), 1, "no temp files are left behind");
    }

    #[test]
    fn saving_through_a_dangling_symlink_creates_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("views.toml");
        std::os::unix::fs::symlink("missing/views.toml", &path).unwrap();

        write_atomic(&path, "new").unwrap();

        assert!(path.is_symlink());
        assert_eq!(fs::read_to_string(dir.path().join("missing/views.toml")).unwrap(), "new");
    }

    #[test]
    fn a_symlink_loop_is_an_error_and_stays_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.toml");
        std::os::unix::fs::symlink("keys.toml", &path).unwrap();

        assert!(write_atomic(&path, "new").is_err());
        assert!(path.is_symlink());
    }

    #[test]
    fn linked_dirs_are_the_outside_folders_behind_symlinked_files() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (config, dotfiles) = (dir.path().join("config"), dir.path().join("dotfiles"));
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(dotfiles.join("icon-packs")).unwrap();
        fs::write(dotfiles.join("views.toml"), "").unwrap();
        fs::write(config.join("keys.toml"), "").unwrap();
        symlink("../dotfiles/views.toml", config.join("views.toml")).unwrap();
        symlink("keys.toml", config.join("inside.toml")).unwrap();
        symlink("../dotfiles/icon-packs", config.join("icon-packs")).unwrap();
        symlink("../gone/sidebar.toml", config.join("sidebar.toml")).unwrap();

        assert_eq!(linked_dirs(&config), BTreeSet::from([dotfiles.canonicalize().unwrap()]));
    }

    #[test]
    fn home_paths_round_trip() {
        let home = Path::new("/Users/me");
        assert_eq!(expand_home("~", home), PathBuf::from("/Users/me"));
        assert_eq!(expand_home("~/Pictures", home), PathBuf::from("/Users/me/Pictures"));
        assert_eq!(expand_home("~other/x", home), PathBuf::from("~other/x"));
        assert_eq!(abbreviate_home(Path::new("/Users/me/Pictures"), home), "~/Pictures");
        assert_eq!(abbreviate_home(Path::new("/Users/me"), home), "~");
        assert_eq!(abbreviate_home(Path::new("/Applications"), home), "/Applications");
    }

    #[test]
    fn edits_keep_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.toml");
        fs::write(&path, "# mine\ntheme = \"a\" # why\nfont_size = 13.0\n").unwrap();
        edit_toml(&path, "", |doc| {
            doc["theme"] = toml_edit::value("b");
            Ok(())
        })
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# mine\ntheme = \"b\""), "{text}");
        assert!(text.contains("font_size = 13.0"), "{text}");
    }
}
