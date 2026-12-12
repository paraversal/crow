//! What Get Info edits besides tags: the permission bits, the Locked flag
//! (`UF_IMMUTABLE`) and Finder's "Hide extension" bit in `com.apple.FinderInfo`.
//!
//! Every read and write is of the item itself, never of a link's target. The disk
//! calls block: they run in an operation's job or a background loader.

use std::io;
use std::path::{Path, PathBuf};

/// The Finder flag Get Info's "Hide extension" sets (`NSURLHasHiddenExtensionKey`
/// writes exactly this bit).
const HIDDEN_EXTENSION: u16 = 0x0010;

/// Which of the three permission classes a change is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    Owner,
    Group,
    Everyone,
}

impl Who {
    pub const ALL: [Who; 3] = [Who::Owner, Who::Group, Who::Everyone];

    fn shift(self) -> u32 {
        match self {
            Who::Owner => 6,
            Who::Group => 3,
            Who::Everyone => 0,
        }
    }
}

/// Finder's four choices for one class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    ReadWrite,
    ReadOnly,
    WriteOnly,
    NoAccess,
}

impl Access {
    pub const ALL: [Access; 4] = [Access::ReadWrite, Access::ReadOnly, Access::WriteOnly, Access::NoAccess];

    /// The `rwx` bits this choice stands for. A folder needs search (`x`) with any
    /// access; a file's `x` is not Get Info's to change.
    fn bits(self, folder: bool) -> u32 {
        let bits = match self {
            Access::ReadWrite => 0o6,
            Access::ReadOnly => 0o4,
            Access::WriteOnly => 0o2,
            Access::NoAccess => 0,
        };
        match (folder, self) {
            (true, Access::ReadWrite | Access::ReadOnly | Access::WriteOnly) => bits | 0o1,
            _ => bits,
        }
    }
}

/// The bits of `mode` a choice speaks for.
fn class_mask(folder: bool) -> u32 {
    if folder { 0o7 } else { 0o6 }
}

/// What `mode` gives `who`, in Finder's terms; `None` for a combination none of the
/// four choices makes (Finder says "Custom").
pub fn access(mode: u32, who: Who, folder: bool) -> Option<Access> {
    let bits = (mode >> who.shift()) & class_mask(folder);
    Access::ALL.into_iter().find(|access| access.bits(folder) == bits)
}

/// `mode` with `who`'s access set, every other bit kept.
pub fn with_access(mode: u32, who: Who, access: Access, folder: bool) -> u32 {
    (mode & !(class_mask(folder) << who.shift())) | (access.bits(folder) << who.shift())
}

/// The mode "Apply to Enclosed Items" gives an item inside a folder of mode
/// `folder_mode`: a folder takes its `rwx` bits, a file its `r` and `w` bits.
/// The item's other bits (a file's `x`, setuid, sticky) stay.
pub fn enclosed_mode(folder_mode: u32, mode: u32, folder: bool) -> u32 {
    let mask = if folder { 0o777 } else { 0o666 };
    (mode & !mask) | (folder_mode & mask)
}

/// One change Get Info makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Mode {
        who: Who,
        access: Access,
    },
    Locked(bool),
    HideExtension(bool),
    /// Give everything inside the folder the folder's permissions.
    Enclosed,
}

/// The one attribute a change touches, as it was or as it became.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    /// The permission bits, including setuid, setgid and sticky.
    Mode(u32),
    Locked(bool),
    HiddenExtension(bool),
}

/// An item's editable attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attributes {
    pub mode: u32,
    pub locked: bool,
    /// The FinderInfo bit. Launch Services also hides some extensions (apps)
    /// whatever the bit says.
    pub hidden_extension: bool,
    pub folder: bool,
    pub symlink: bool,
    /// The user running Crow owns the item, so it may change these.
    pub owned: bool,
}

pub fn attributes(path: &Path) -> io::Result<Attributes> {
    use std::os::unix::fs::MetadataExt;
    let meta = path.symlink_metadata()?;
    Ok(Attributes {
        mode: meta.mode() & 0o7777,
        locked: platform::flags(&meta) & platform::UF_IMMUTABLE != 0,
        // Reading it needs read permission, which changing the mode does not.
        hidden_extension: hidden_extension(path).unwrap_or(false),
        folder: meta.is_dir(),
        symlink: meta.file_type().is_symlink(),
        // SAFETY: no preconditions.
        owned: meta.uid() == unsafe { libc::geteuid() },
    })
}

/// Whether the item itself is locked (Finder's Locked).
pub fn is_locked(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| platform::flags(&meta) & platform::UF_IMMUTABLE != 0)
}

/// The lock that stops a change to `path`: its own, else its folder's.
pub fn locked_by(path: &Path) -> Option<PathBuf> {
    [Some(path), path.parent()].into_iter().flatten().find(|p| is_locked(p)).map(Path::to_path_buf)
}

/// Every locked item at or under `paths`, a folder before what is in it. Links
/// are not followed. Walks the trees: call it off the main thread.
pub fn locked_within(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending: Vec<PathBuf> = paths.iter().rev().cloned().collect();
    while let Some(path) = pending.pop() {
        let Ok(meta) = path.symlink_metadata() else { continue };
        if meta.is_dir()
            && let Ok(entries) = std::fs::read_dir(&path)
        {
            let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            children.sort_unstable_by(|a, b| b.cmp(a));
            pending.extend(children);
        }
        if platform::flags(&meta) & platform::UF_IMMUTABLE != 0 {
            found.push(path);
        }
    }
    found
}

/// Where Finder keeps one file's "Open with" choice.
const OPEN_WITH_XATTR: &str = "com.apple.LaunchServices.OpenWith";

pub fn read_open_with(path: &Path) -> io::Result<Option<Vec<u8>>> {
    crate::tags::get_xattr(path, OPEN_WITH_XATTR)
}

pub fn write_open_with(path: &Path, value: Option<&[u8]>) -> io::Result<()> {
    match value {
        Some(value) => crate::tags::set_xattr(path, OPEN_WITH_XATTR, value),
        None => crate::tags::remove_xattr(path, OPEN_WITH_XATTR),
    }
}

/// The current value of the attribute `like` is about.
pub fn read(path: &Path, like: Value) -> io::Result<Value> {
    use std::os::unix::fs::MetadataExt;
    Ok(match like {
        Value::Mode(_) => Value::Mode(path.symlink_metadata()?.mode() & 0o7777),
        Value::Locked(_) => Value::Locked(platform::flags(&path.symlink_metadata()?) & platform::UF_IMMUTABLE != 0),
        Value::HiddenExtension(_) => Value::HiddenExtension(hidden_extension(path)?),
    })
}

pub fn write(path: &Path, value: Value) -> io::Result<()> {
    match value {
        Value::Mode(mode) => platform::set_mode(path, mode),
        Value::Locked(locked) => platform::set_locked(path, locked),
        Value::HiddenExtension(hidden) => set_hidden_extension(path, hidden),
    }
}

fn hidden_extension(path: &Path) -> io::Result<bool> {
    let info = crate::tags::finder_info(path)?;
    Ok(info.is_some_and(|info| u16::from_be_bytes([info[8], info[9]]) & HIDDEN_EXTENSION != 0))
}

/// Set or clear the bit, keeping the rest of FinderInfo (the label colour).
fn set_hidden_extension(path: &Path, hidden: bool) -> io::Result<()> {
    let before = crate::tags::finder_info(path)?;
    let mut info = before.unwrap_or([0; 32]);
    let flags = u16::from_be_bytes([info[8], info[9]]);
    let flags = if hidden { flags | HIDDEN_EXTENSION } else { flags & !HIDDEN_EXTENSION };
    info[8..10].copy_from_slice(&flags.to_be_bytes());
    crate::tags::set_finder_info(path, info)
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub const UF_IMMUTABLE: u32 = libc::UF_IMMUTABLE;

    pub fn flags(meta: &std::fs::Metadata) -> u32 {
        use std::os::macos::fs::MetadataExt;
        meta.st_flags()
    }

    fn c_path(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes()).map_err(io::Error::from)
    }

    fn check(result: libc::c_int) -> io::Result<()> {
        if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
        let path = c_path(path)?;
        // SAFETY: a valid C string.
        check(unsafe { libc::lchmod(path.as_ptr(), (mode & 0o7777) as libc::mode_t) })
    }

    pub fn set_locked(path: &Path, locked: bool) -> io::Result<()> {
        let flags = flags(&path.symlink_metadata()?);
        let flags = if locked { flags | UF_IMMUTABLE } else { flags & !UF_IMMUTABLE };
        let path = c_path(path)?;
        // SAFETY: a valid C string.
        check(unsafe { libc::lchflags(path.as_ptr(), flags) })
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use std::io;
    use std::path::Path;

    pub const UF_IMMUTABLE: u32 = 0x2;

    pub fn flags(_: &std::fs::Metadata) -> u32 {
        0
    }

    pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }

    pub fn set_locked(_: &Path, _: bool) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "locking needs macOS"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_reads_and_writes_finders_bits() {
        let file = |mode| Who::ALL.map(|who| access(mode, who, false));
        assert_eq!(file(0o640), [Some(Access::ReadWrite), Some(Access::ReadOnly), Some(Access::NoAccess)]);
        // A file's execute bit is not part of the choice.
        assert_eq!(file(0o751), [Some(Access::ReadWrite), Some(Access::ReadOnly), Some(Access::NoAccess)]);
        let folder = |mode| Who::ALL.map(|who| access(mode, who, true));
        assert_eq!(folder(0o753), [Some(Access::ReadWrite), Some(Access::ReadOnly), Some(Access::WriteOnly)]);
        assert_eq!(folder(0o760), [Some(Access::ReadWrite), None, Some(Access::NoAccess)], "rw- is Custom");

        assert_eq!(with_access(0o755, Who::Owner, Access::ReadOnly, false), 0o555, "x kept");
        assert_eq!(with_access(0o644, Who::Everyone, Access::NoAccess, false), 0o640);
        assert_eq!(with_access(0o1755, Who::Group, Access::ReadWrite, true), 0o1775, "sticky kept");
        assert_eq!(with_access(0o755, Who::Everyone, Access::WriteOnly, true), 0o753);
        assert_eq!(with_access(0o755, Who::Everyone, Access::NoAccess, true), 0o750);
    }

    #[test]
    fn enclosed_items_take_the_folders_bits() {
        assert_eq!(enclosed_mode(0o750, 0o644, false), 0o640, "a file gains no execute");
        assert_eq!(enclosed_mode(0o750, 0o755, false), 0o751, "and keeps what it had");
        assert_eq!(enclosed_mode(0o750, 0o1777, true), 0o1750);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn each_attribute_is_written_on_the_item_itself() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_support::TempDir::new("crow-attributes-");
        let file = dir.join("a.txt");
        std::fs::write(&file, "a").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        crate::tags::write(&file, &[crate::tags::Tag::new("Red", crate::tags::RED)]).unwrap();
        write(&file, Value::HiddenExtension(true)).unwrap();
        let info = crate::tags::finder_info(&file).unwrap().unwrap();
        assert_eq!(u16::from_be_bytes([info[8], info[9]]), 0x001c, "the Red label stays");
        write(&file, Value::HiddenExtension(false)).unwrap();

        let link = dir.join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        write(&link, Value::Mode(0o700)).unwrap();
        write(&link, Value::HiddenExtension(true)).unwrap();
        let target = attributes(&file).unwrap();
        assert_eq!((target.mode, target.hidden_extension), (0o644, false), "the target is untouched");
        let link = attributes(&link).unwrap();
        assert_eq!((link.mode, link.hidden_extension, link.symlink), (0o700, true, true));

        write(&file, Value::Locked(true)).unwrap();
        let locked = attributes(&file).unwrap();
        let refused = write(&file, Value::Mode(0o600)).unwrap_err();
        write(&file, Value::Locked(false)).unwrap();
        assert!(locked.locked && locked.owned);
        assert_eq!(refused.raw_os_error(), Some(libc::EPERM));
    }
}
