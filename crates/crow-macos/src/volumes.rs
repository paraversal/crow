//! Mounted volumes for the sidebar's Locations: names, free space, eject, and
//! notifications when a disk is mounted, unmounted or renamed.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceDidMountNotification, NSWorkspaceDidRenameVolumeNotification,
    NSWorkspaceDidUnmountNotification,
};
use objc2_foundation::{
    NSArray, NSFileManager, NSNotification, NSNumber, NSOperationQueue, NSString, NSURLResourceKey,
    NSURLVolumeAvailableCapacityForImportantUsageKey, NSURLVolumeAvailableCapacityKey, NSURLVolumeIsBrowsableKey,
    NSURLVolumeIsEjectableKey, NSURLVolumeIsInternalKey, NSURLVolumeIsReadOnlyKey, NSURLVolumeIsRemovableKey,
    NSURLVolumeLocalizedNameKey, NSURLVolumeTotalCapacityKey, NSVolumeEnumerationOptions,
};

use crate::main_thread;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// Finder's name ("Macintosh HD", "Untitled").
    pub name: String,
    pub path: PathBuf,
    pub total_bytes: u64,
    /// What Finder shows as available: includes space macOS can purge on demand.
    pub free_bytes: u64,
    /// Removable media, disk images and network shares, which get an Eject button.
    pub ejectable: bool,
    /// Mounted read-only (most disk images, the sealed system volume's own mount).
    pub read_only: bool,
}

impl Volume {
    /// Whether the sidebar shows "n GB free": not for a read-only volume (a mounted
    /// disk image has none worth showing, as in Finder).
    pub fn shows_free_space(&self) -> bool {
        self.total_bytes > 0 && !self.read_only
    }
}

/// The volumes Finder lists, root first. Safe on any thread; network volumes can
/// answer slowly, so call it off the main thread.
pub fn volumes() -> Vec<Volume> {
    autoreleasepool(|_| {
        // SAFETY: the keys are immutable framework constants.
        let keys: Vec<&NSURLResourceKey> = unsafe {
            vec![
                NSURLVolumeLocalizedNameKey,
                NSURLVolumeTotalCapacityKey,
                NSURLVolumeAvailableCapacityForImportantUsageKey,
                NSURLVolumeAvailableCapacityKey,
                NSURLVolumeIsEjectableKey,
                NSURLVolumeIsRemovableKey,
                NSURLVolumeIsInternalKey,
                NSURLVolumeIsReadOnlyKey,
                NSURLVolumeIsBrowsableKey,
            ]
        };
        let key_array = NSArray::from_slice(&keys);
        let Some(urls) = NSFileManager::defaultManager().mountedVolumeURLsIncludingResourceValuesForKeys_options(
            Some(&key_array),
            NSVolumeEnumerationOptions::SkipHiddenVolumes,
        ) else {
            return Vec::new();
        };
        let mut out: Vec<Volume> = urls
            .iter()
            .filter_map(|url| {
                let path = PathBuf::from(url.path()?.to_string());
                let values = url.resourceValuesForKeys_error(&key_array).ok()?;
                let get = |key: &NSURLResourceKey| values.objectForKey(key);
                let number = |key: &NSURLResourceKey| {
                    get(key).and_then(|v| v.downcast::<NSNumber>().ok()).map(|n| n.as_i64().max(0) as u64)
                };
                let flag = |key: &NSURLResourceKey| number(key).is_some_and(|n| n != 0);
                // SAFETY: framework constants, as above.
                unsafe {
                    if !flag(NSURLVolumeIsBrowsableKey) {
                        return None;
                    }
                    let name = get(NSURLVolumeLocalizedNameKey)
                        .and_then(|v| v.downcast::<NSString>().ok())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| path.display().to_string());
                    let free = number(NSURLVolumeAvailableCapacityForImportantUsageKey)
                        .filter(|n| *n > 0)
                        .or_else(|| number(NSURLVolumeAvailableCapacityKey))
                        .unwrap_or(0);
                    let ejectable = flag(NSURLVolumeIsEjectableKey)
                        || flag(NSURLVolumeIsRemovableKey)
                        || !flag(NSURLVolumeIsInternalKey) && path != Path::new("/");
                    Some(Volume {
                        name,
                        total_bytes: number(NSURLVolumeTotalCapacityKey).unwrap_or(0),
                        free_bytes: free,
                        ejectable,
                        read_only: flag(NSURLVolumeIsReadOnlyKey),
                        path,
                    })
                }
            })
            .collect();
        out.sort_by_key(|v| (v.path != Path::new("/"), v.name.to_lowercase()));
        out
    })
}

/// Why an eject didn't happen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EjectError {
    /// Something holds the disk open; [`force_eject`] can take it anyway.
    Busy(Busy),
    /// What `diskutil` said.
    Failed(String),
}

/// A disk that refused to unmount.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Busy {
    /// The apps and system services holding files on it, by name. Empty when macOS
    /// won't say (another user's processes are hidden from Crow).
    pub users: Vec<String>,
    /// The whole disk ("disk11"); `None` for a network share.
    disk: Option<String>,
    /// Where the disk was mounted when it refused, so a later force can tell that
    /// the number still names the same disk.
    mounts: Vec<PathBuf>,
}

impl Busy {
    /// A refusal that didn't come from a real disk, for tests of what Crow does with one.
    pub fn scripted(users: Vec<String>) -> Self {
        Self { users, disk: None, mounts: Vec::new() }
    }
}

/// Unmount and eject the volume at `path`. Blocks until done (seconds for a busy
/// disk), so run it off the main thread.
pub fn eject(path: &Path) -> Result<(), EjectError> {
    // Asked first: a refused eject can leave the volume itself unmounted.
    let verb = eject_verb(path);
    let table = mount_table();
    let disk = if verb == "eject" { disk_of(&table, path) } else { None };
    let mounts = mounts_on(&table, disk.as_deref(), path);
    let Err(said) = diskutil(&[verb.as_ref(), path.as_os_str()]) else { return Ok(()) };
    if !says_busy(&said) {
        return Err(EjectError::Failed(said));
    }
    let users = users_of(&mounts);
    Err(EjectError::Busy(Busy { users, disk, mounts }))
}

/// Eject a disk that refused, closing whatever is open on it. Unsaved writes to it
/// can be lost, so only on the user's say-so. Blocks, as [`eject`] does.
pub fn force_eject(path: &Path, busy: &Busy) -> Result<(), String> {
    let Some(disk) = &busy.disk else {
        return diskutil(&["unmount".as_ref(), "force".as_ref(), path.as_os_str()]);
    };
    let now = mounts_on(&mount_table(), Some(disk), path);
    if !now.iter().any(|mount| busy.mounts.contains(mount)) {
        return Err("The disk is no longer there".into());
    }
    diskutil(&["unmountDisk".as_ref(), "force".as_ref(), disk.as_ref()])?;
    diskutil(&["eject".as_ref(), disk.as_ref()])
}

fn diskutil(args: &[&std::ffi::OsStr]) -> Result<(), String> {
    let output = Command::new("/usr/sbin/diskutil").args(args).output().map_err(|e| format!("diskutil: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let said = if said.trim().is_empty() { String::from_utf8_lossy(&output.stdout) } else { said };
    Err(said.trim().to_owned())
}

fn says_busy(said: &str) -> bool {
    ["could not be unmounted", "Unmount failed", "Resource busy", "in use"].iter().any(|s| said.contains(s))
}

/// Every mount as (what is mounted, where).
fn mount_table() -> Vec<(String, PathBuf)> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: a null buffer asks only for the count.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    let Ok(count) = usize::try_from(count) else { return Vec::new() };
    // SAFETY: `statfs` is plain data, for which all zeroes is a value.
    let mut table: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; count + 8];
    let bytes = std::mem::size_of_val(table.as_slice()) as libc::c_int;
    // SAFETY: the buffer is `bytes` long.
    let filled = unsafe { libc::getfsstat(table.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
    table.truncate(usize::try_from(filled).unwrap_or(0));
    table
        .iter()
        .map(|info| {
            // SAFETY: the kernel NUL-terminates both names.
            let (from, on) =
                unsafe { (CStr::from_ptr(info.f_mntfromname.as_ptr()), CStr::from_ptr(info.f_mntonname.as_ptr())) };
            (from.to_string_lossy().into_owned(), PathBuf::from(OsStr::from_bytes(on.to_bytes())))
        })
        .collect()
}

/// The whole disk behind a mount source: "disk11" for "/dev/disk11s2" and for a
/// snapshot of it, "name@/dev/disk11s2".
fn whole_disk(from: &str) -> Option<&str> {
    let device = from.rsplit('@').next()?.strip_prefix("/dev/")?;
    let digits = device.strip_prefix("disk")?;
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    (end > 0).then(|| &device[..4 + end])
}

fn disk_of(table: &[(String, PathBuf)], path: &Path) -> Option<String> {
    let (from, _) = table.iter().find(|(_, on)| on == path)?;
    whole_disk(from).map(str::to_owned)
}

/// Everything mounted from `disk`, hidden snapshots included; without a disk, `path`.
fn mounts_on(table: &[(String, PathBuf)], disk: Option<&str>, path: &Path) -> Vec<PathBuf> {
    match disk {
        Some(disk) => {
            table.iter().filter(|(from, _)| whole_disk(from) == Some(disk)).map(|(_, on)| on.clone()).collect()
        }
        None => vec![path.to_path_buf()],
    }
}

/// Who has files open on these mounts, as far as `lsof` will tell this user.
fn users_of(mounts: &[PathBuf]) -> Vec<String> {
    if mounts.is_empty() {
        return Vec::new();
    }
    // `lsof` exits 1 when any mount has nothing open, so only its output counts.
    let Ok(output) = Command::new("/usr/sbin/lsof").args(["+c", "0", "-F", "c", "+f", "--"]).args(mounts).output()
    else {
        return Vec::new();
    };
    user_names(&String::from_utf8_lossy(&output.stdout))
}

/// `lsof -F c` output as names to show, each once. Spotlight's helpers go by its name.
fn user_names(output: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for command in output.lines().filter_map(|line| line.strip_prefix('c')) {
        let spotlight = ["mds", "mdworker", "mdwrite", "mdbulkimport"].iter().any(|p| command.starts_with(p));
        let name = if spotlight { "Spotlight" } else { command };
        if !names.iter().any(|known| known == name) {
            names.push(name.to_owned());
        }
    }
    names
}

/// `diskutil eject` needs a disk; a network share has none ("Failed to find disk"),
/// so anything the kernel doesn't call local is only unmounted.
fn eject_verb(path: &Path) -> &'static str {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return "eject" };
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: a NUL-terminated path and room for one `statfs`.
    if unsafe { libc::statfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
        return "eject";
    }
    // SAFETY: statfs succeeded, so it filled the struct.
    let flags = unsafe { info.assume_init() }.f_flags;
    if flags & libc::MNT_LOCAL as u32 == 0 { "unmount" } else { "eject" }
}

/// Observers of mount notifications; dropping it stops them.
pub struct MountWatcher {
    tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}

impl Drop for MountWatcher {
    fn drop(&mut self) {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        for token in &self.tokens {
            // SAFETY: each token came from this center's addObserver.
            unsafe { center.removeObserver(token.as_ref() as &AnyObject) };
        }
    }
}

/// Call `changed` on the main thread whenever a volume is mounted, unmounted or
/// renamed. `None` off the main thread.
pub fn watch_mounts(changed: impl Fn() + 'static) -> Option<MountWatcher> {
    main_thread()?;
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    let block = RcBlock::new(move |_: NonNull<NSNotification>| changed());
    // SAFETY: framework constants; the block runs on the main queue, where `changed` was made.
    let tokens = unsafe {
        [NSWorkspaceDidMountNotification, NSWorkspaceDidUnmountNotification, NSWorkspaceDidRenameVolumeNotification]
            .into_iter()
            .map(|name| {
                center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    None,
                    Some(&NSOperationQueue::mainQueue()),
                    &block,
                )
            })
            .collect()
    };
    Some(MountWatcher { tokens })
}

/// The "Reduce motion" accessibility setting.
pub fn reduce_motion() -> bool {
    main_thread().is_some() && NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

/// The "Reduce transparency" accessibility setting.
pub fn reduce_transparency() -> bool {
    main_thread().is_some() && NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceTransparency()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_startup_disk_is_listed_first() {
        let all = volumes();
        let root = all.first().expect("at least the startup disk");
        assert_eq!(root.path, Path::new("/"));
        assert!(!root.ejectable);
        assert!(root.total_bytes >= root.free_bytes && root.total_bytes > 0, "{root:?}");
        assert!(root.shows_free_space(), "the startup disk always shows its space: {root:?}");
    }

    #[test]
    fn a_snapshot_counts_as_its_disk_and_a_similar_number_does_not() {
        let table: Vec<(String, PathBuf)> = [
            ("/dev/disk11s2", "/Volumes/Backup"),
            ("com.apple.TimeMachine.2026@/dev/disk11s2", "/Volumes/.timemachine/x"),
            ("/dev/disk1s1", "/other"),
            ("//user@host/share", "/Volumes/share"),
        ]
        .map(|(from, on)| (from.to_owned(), PathBuf::from(on)))
        .into();
        let disk = disk_of(&table, Path::new("/Volumes/Backup"));
        assert_eq!(disk.as_deref(), Some("disk11"));
        let mounts = mounts_on(&table, disk.as_deref(), Path::new("/Volumes/Backup"));
        assert_eq!(mounts, [PathBuf::from("/Volumes/Backup"), PathBuf::from("/Volumes/.timemachine/x")]);
        assert_eq!(disk_of(&table, Path::new("/Volumes/share")), None);
    }

    #[test]
    fn holders_are_named_once_and_spotlight_by_its_name() {
        let output = "p1\ncmdwrite\np2\ncmds_stores\np3\ncPreview\np4\ncPreview\n";
        assert_eq!(user_names(output), ["Spotlight", "Preview"]);
        assert!(says_busy("Unmount of disk11 failed: at least one volume could not be unmounted"));
        assert!(!says_busy("Failed to find disk"));
    }

    #[test]
    fn a_local_disk_is_ejected_and_a_missing_path_keeps_the_old_command() {
        assert_eq!(eject_verb(Path::new("/")), "eject");
        assert_eq!(eject_verb(Path::new("/nonexistent-volume")), "eject");
        // `/dev` is devfs, which is local too; a share can only be seen with a server (hand check).
        assert_eq!(eject_verb(Path::new("/dev")), "eject");
    }

    #[test]
    fn read_only_volumes_show_no_free_space() {
        let volume = |path: &str, read_only: bool, total_bytes: u64| Volume {
            name: "V".into(),
            path: PathBuf::from(path),
            total_bytes,
            free_bytes: 1,
            ejectable: true,
            read_only,
        };
        assert!(volume("/Volumes/Data", false, 10).shows_free_space());
        assert!(!volume("/Volumes/Image", true, 10).shows_free_space(), "a read-only disk image");
        assert!(!volume("/Volumes/Empty", false, 0).shows_free_space(), "no capacity, nothing to show");
    }
}
