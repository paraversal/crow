//! Finder tags on disk: the `com.apple.metadata:_kMDItemUserTags` extended
//! attribute (a binary property list of `"Name\n<colour>"` strings) and Finder's
//! legacy label colour in `com.apple.FinderInfo`.
//!
//! Crow writes the attribute itself rather than through `NSURLTagNamesKey`: that
//! key stores every tag with colour 0, and Finder then draws no colour even for
//! "Red" (M12 A0). Writes never follow a symbolic link: the link is the item.
//! Pure Rust and `libc`, so the engine and its tests need no AppKit.

use std::io;
use std::path::Path;
use std::sync::RwLock;

use unicode_normalization::UnicodeNormalization;

/// The extended attribute Finder and Spotlight keep tags in.
pub const TAGS_XATTR: &str = "com.apple.metadata:_kMDItemUserTags";
/// Finder's 32-byte info block; bytes 8–9 are the Finder flags.
pub const FINDER_INFO_XATTR: &str = "com.apple.FinderInfo";
/// The label colour bits in the Finder flags (`(flags & mask) >> 1`).
const COLOR_MASK: u16 = 0x000E;

/// Finder's colours, in its numbering (`NSWorkspace.fileLabels`, the index after
/// the line break in the attribute, the FinderInfo label).
pub const NO_COLOR: u8 = 0;
pub const GRAY: u8 = 1;
pub const GREEN: u8 = 2;
pub const PURPLE: u8 = 3;
pub const BLUE: u8 = 4;
pub const YELLOW: u8 = 5;
pub const RED: u8 = 6;
pub const ORANGE: u8 = 7;

/// The seven colour tags in the order Finder's colour row shows them.
pub const COLOR_ROW: [u8; 7] = [RED, ORANGE, YELLOW, GREEN, BLUE, PURPLE, GRAY];

/// One tag: its name as written and its colour (0 = none, 1–7 as above).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Tag {
    pub name: String,
    pub color: u8,
}

impl Tag {
    pub fn new(name: impl Into<String>, color: u8) -> Self {
        Self { name: name.into(), color: color.min(ORANGE) }
    }
}

/// The comparison form of a tag name: NFD, case-sensitive (Finder's and
/// Spotlight's identity; `crow_core::normalize_tag` is this function).
pub fn normalize(name: &str) -> String {
    if name.is_ascii() { name.to_owned() } else { name.nfd().collect() }
}

pub fn same_name(a: &str, b: &str) -> bool {
    normalize(a) == normalize(b)
}

static LABEL_NAMES: RwLock<Option<[String; 8]>> = RwLock::new(None);

/// The names of the colour tags, index 0 unused. English until the app installs
/// the system's localized names (`NSWorkspace.fileLabels`) with [`set_label_names`].
pub fn label_names() -> [String; 8] {
    if let Some(names) = LABEL_NAMES.read().ok().and_then(|names| names.clone()) {
        return names;
    }
    ["", "Gray", "Green", "Purple", "Blue", "Yellow", "Red", "Orange"].map(str::to_owned)
}

pub fn set_label_names(names: [String; 8]) {
    if let Ok(mut slot) = LABEL_NAMES.write() {
        *slot = Some(names);
    }
}

/// The colour a tag of this name gets when nothing else says: a colour tag's own
/// colour ("Red" is red), else none.
pub fn default_color(name: &str) -> u8 {
    label_names()
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, label)| same_name(label, name))
        .map_or(NO_COLOR, |(i, _)| i as u8)
}

static SEEN_COLORS: std::sync::Mutex<Option<std::collections::HashMap<String, u8>>> = std::sync::Mutex::new(None);

/// The colour a tag of this name gets when Crow adds it: the colour last seen on
/// an item with that tag (Finder's own list of tag colours can't be read), else
/// the colour tag's colour, else none.
pub fn color_for(name: &str) -> u8 {
    let seen = SEEN_COLORS.lock().ok().and_then(|seen| seen.as_ref()?.get(&normalize(name)).copied());
    seen.unwrap_or_else(|| default_color(name))
}

/// Remember the colours of `tags` for [`color_for`]. A tag seen without a colour
/// doesn't forget one seen before.
pub fn remember_colors(tags: &[Tag]) {
    if tags.iter().all(|tag| tag.color == NO_COLOR) {
        return;
    }
    if let Ok(mut seen) = SEEN_COLORS.lock() {
        let seen = seen.get_or_insert_with(std::collections::HashMap::new);
        for tag in tags.iter().filter(|tag| tag.color != NO_COLOR) {
            seen.insert(normalize(&tag.name), tag.color);
        }
    }
}

/// The item's tags: the attribute's, then the FinderInfo label colour as its
/// colour tag when the attribute doesn't already carry that colour (Finder draws
/// both). A missing attribute is no tags.
pub fn read(path: &Path) -> io::Result<Vec<Tag>> {
    let mut tags = match get_xattr(path, TAGS_XATTR)? {
        Some(bytes) => decode(&bytes).ok_or_else(|| invalid("the tag list can't be read"))?,
        None => Vec::new(),
    };
    let label = get_xattr(path, FINDER_INFO_XATTR)?.map_or(NO_COLOR, |info| label_of(&info));
    if label != NO_COLOR && !tags.iter().any(|tag| tag.color == label) {
        let name = label_names()[usize::from(label)].clone();
        if !tags.iter().any(|tag| same_name(&tag.name, &name)) {
            tags.push(Tag::new(name, label));
        }
    }
    remember_colors(&tags);
    Ok(tags)
}

/// Write `tags` as the item's whole tag set, and set the FinderInfo label to the
/// last coloured tag's colour (none when no tag has one), as Finder keeps them.
/// An empty set removes the attribute.
pub fn write(path: &Path, tags: &[Tag]) -> io::Result<()> {
    if tags.is_empty() {
        remove_xattr(path, TAGS_XATTR)?;
    } else {
        set_xattr(path, TAGS_XATTR, &encode(tags))?;
    }
    let label = tags.iter().rev().find(|tag| tag.color != NO_COLOR).map_or(NO_COLOR, |tag| tag.color);
    let info = get_xattr(path, FINDER_INFO_XATTR)?;
    match info {
        Some(mut info) if info.len() >= 10 => {
            if label_of(&info) != label {
                let flags = u16::from_be_bytes([info[8], info[9]]) & !COLOR_MASK | (u16::from(label) << 1);
                info[8..10].copy_from_slice(&flags.to_be_bytes());
                set_xattr(path, FINDER_INFO_XATTR, &info)?;
            }
        }
        _ if label != NO_COLOR => {
            let mut info = vec![0u8; 32];
            info[8..10].copy_from_slice(&(u16::from(label) << 1).to_be_bytes());
            set_xattr(path, FINDER_INFO_XATTR, &info)?;
        }
        _ => {}
    }
    Ok(())
}

fn label_of(info: &[u8]) -> u8 {
    if info.len() < 10 {
        return NO_COLOR;
    }
    ((u16::from_be_bytes([info[8], info[9]]) & COLOR_MASK) >> 1) as u8
}

/// The item's 32 bytes of FinderInfo, if it has any.
pub(crate) fn finder_info(path: &Path) -> io::Result<Option<[u8; 32]>> {
    Ok(get_xattr(path, FINDER_INFO_XATTR)?.map(|bytes| {
        let mut info = [0; 32];
        let len = bytes.len().min(32);
        info[..len].copy_from_slice(&bytes[..len]);
        info
    }))
}

/// Write the item's FinderInfo; macOS drops one that is all zeros.
pub(crate) fn set_finder_info(path: &Path, info: [u8; 32]) -> io::Result<()> {
    if info == [0; 32] { remove_xattr(path, FINDER_INFO_XATTR) } else { set_xattr(path, FINDER_INFO_XATTR, &info) }
}

/// `before` with `remove` taken out and `add` appended, compared by [`normalize`].
/// Existing tags keep their spelling, colour and order; an added tag already
/// there is left as it is.
pub fn apply(before: &[Tag], add: &[Tag], remove: &[String]) -> Vec<Tag> {
    let mut after: Vec<Tag> =
        before.iter().filter(|tag| !remove.iter().any(|gone| same_name(gone, &tag.name))).cloned().collect();
    for tag in add {
        if !after.iter().any(|kept| same_name(&kept.name, &tag.name)) {
            after.push(tag.clone());
        }
    }
    after
}

/// Two tag sets are the same set: same names (normalized) and colours, any order.
pub fn same_set(a: &[Tag], b: &[Tag]) -> bool {
    let key = |tags: &[Tag]| {
        let mut keys: Vec<(String, u8)> = tags.iter().map(|tag| (normalize(&tag.name), tag.color)).collect();
        keys.sort();
        keys.dedup();
        keys
    };
    key(a) == key(b)
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

// --- Binary property list: an array of strings, the only shape Finder writes here.

/// `bplist00` with one array of `"Name\n<colour>"` strings.
pub fn encode(tags: &[Tag]) -> Vec<u8> {
    let strings: Vec<String> = tags.iter().map(|tag| format!("{}\n{}", tag.name, tag.color)).collect();
    let count = strings.len() + 1;
    let ref_size: usize = if count < 0x100 { 1 } else { 2 };
    let mut out = b"bplist00".to_vec();
    let mut offsets = Vec::with_capacity(count);
    offsets.push(out.len());
    push_marker(&mut out, 0xA0, strings.len());
    for index in 1..count {
        push_be(&mut out, index as u64, ref_size);
    }
    for string in &strings {
        offsets.push(out.len());
        if string.is_ascii() {
            push_marker(&mut out, 0x50, string.len());
            out.extend_from_slice(string.as_bytes());
        } else {
            let units: Vec<u16> = string.encode_utf16().collect();
            push_marker(&mut out, 0x60, units.len());
            for unit in units {
                out.extend_from_slice(&unit.to_be_bytes());
            }
        }
    }
    let table = out.len();
    let offset_size = int_size(table as u64);
    for offset in &offsets {
        push_be(&mut out, *offset as u64, offset_size);
    }
    out.extend_from_slice(&[0; 6]);
    out.push(offset_size as u8);
    out.push(ref_size as u8);
    out.extend_from_slice(&(count as u64).to_be_bytes());
    out.extend_from_slice(&0u64.to_be_bytes());
    out.extend_from_slice(&(table as u64).to_be_bytes());
    out
}

fn int_size(value: u64) -> usize {
    match value {
        0..=0xFF => 1,
        0x100..=0xFFFF => 2,
        0x1_0000..=0xFFFF_FFFF => 4,
        _ => 8,
    }
}

fn push_be(out: &mut Vec<u8>, value: u64, size: usize) {
    out.extend_from_slice(&value.to_be_bytes()[8 - size..]);
}

/// An object marker with its length, the length spilling into an int object
/// when it doesn't fit the low nibble.
fn push_marker(out: &mut Vec<u8>, kind: u8, len: usize) {
    if len < 15 {
        out.push(kind | len as u8);
    } else {
        out.push(kind | 0x0F);
        let size = int_size(len as u64);
        out.push(0x10 | size.trailing_zeros() as u8);
        push_be(out, len as u64, size);
    }
}

/// The tags in a `bplist00` array of strings; `None` for anything else.
pub fn decode(bytes: &[u8]) -> Option<Vec<Tag>> {
    if bytes.len() < 8 + 32 || !bytes.starts_with(b"bplist00") {
        return None;
    }
    let trailer = &bytes[bytes.len() - 32..];
    let offset_size = usize::from(trailer[6]);
    let ref_size = usize::from(trailer[7]);
    let count = usize::try_from(be(&trailer[8..16])?).ok()?;
    let top = usize::try_from(be(&trailer[16..24])?).ok()?;
    let table = usize::try_from(be(&trailer[24..32])?).ok()?;
    if offset_size == 0 || ref_size == 0 || top >= count {
        return None;
    }
    let offset = |index: usize| -> Option<usize> {
        let at = table.checked_add(index.checked_mul(offset_size)?)?;
        usize::try_from(be(bytes.get(at..at + offset_size)?)?).ok()
    };
    let at = offset(top)?;
    let (kind, len, mut cursor) = marker(bytes, at)?;
    if kind != 0xA0 {
        return None;
    }
    let mut tags = Vec::with_capacity(len.min(256));
    for _ in 0..len {
        let index = usize::try_from(be(bytes.get(cursor..cursor + ref_size)?)?).ok()?;
        cursor += ref_size;
        if index >= count {
            return None;
        }
        let at = offset(index)?;
        let (kind, len, start) = marker(bytes, at)?;
        let text = match kind {
            0x50 => String::from_utf8(bytes.get(start..start.checked_add(len)?)?.to_vec()).ok()?,
            0x60 => {
                let raw = bytes.get(start..start.checked_add(len.checked_mul(2)?)?)?;
                let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|pair| u16::from_be_bytes(*pair)).collect();
                String::from_utf16(&units).ok()?
            }
            _ => return None,
        };
        tags.push(parse_entry(&text));
    }
    Some(tags)
}

/// `"Work\n4"` → Work, blue. A missing or odd colour is none.
fn parse_entry(text: &str) -> Tag {
    match text.rsplit_once('\n') {
        Some((name, color)) => Tag::new(name, color.trim().parse::<u8>().ok().filter(|c| *c <= ORANGE).unwrap_or(0)),
        None => Tag::new(text, NO_COLOR),
    }
}

fn be(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    Some(bytes.iter().fold(0u64, |value, byte| (value << 8) | u64::from(*byte)))
}

/// An object's kind (high nibble), length and where its payload starts.
fn marker(bytes: &[u8], at: usize) -> Option<(u8, usize, usize)> {
    let byte = *bytes.get(at)?;
    let kind = byte & 0xF0;
    let low = usize::from(byte & 0x0F);
    if low < 15 {
        return Some((kind, low, at + 1));
    }
    let int = *bytes.get(at + 1)?;
    if int & 0xF0 != 0x10 {
        return None;
    }
    let size = 1usize << (int & 0x0F);
    let len = usize::try_from(be(bytes.get(at + 2..at + 2 + size)?)?).ok()?;
    Some((kind, len, at + 2 + size))
}

// --- Extended attributes, never following a symbolic link.

#[cfg(target_os = "macos")]
fn c_strings(path: &Path, name: &str) -> io::Result<(std::ffi::CString, std::ffi::CString)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| invalid("a path with a NUL byte"))?;
    let name = std::ffi::CString::new(name).map_err(|_| invalid("an attribute name with a NUL byte"))?;
    Ok((path, name))
}

#[cfg(target_os = "macos")]
pub(crate) fn get_xattr(path: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    let (c_path, c_name) = c_strings(path, name)?;
    loop {
        // SAFETY: valid C strings; a null buffer asks for the size.
        let size = unsafe {
            libc::getxattr(c_path.as_ptr(), c_name.as_ptr(), std::ptr::null_mut(), 0, 0, libc::XATTR_NOFOLLOW)
        };
        if size < 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::ENOATTR) { Ok(None) } else { Err(error) };
        }
        let mut buffer = vec![0u8; size as usize];
        // SAFETY: the buffer holds `size` bytes.
        let read = unsafe {
            libc::getxattr(
                c_path.as_ptr(),
                c_name.as_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if read < 0 {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ENOATTR) => return Ok(None),
                // Grew between the two calls: ask again.
                Some(libc::ERANGE) => continue,
                _ => return Err(error),
            }
        }
        buffer.truncate(read as usize);
        return Ok(Some(buffer));
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn set_xattr(path: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    let (c_path, c_name) = c_strings(path, name)?;
    // SAFETY: valid C strings and a buffer of `value.len()` bytes.
    let result = unsafe {
        libc::setxattr(c_path.as_ptr(), c_name.as_ptr(), value.as_ptr().cast(), value.len(), 0, libc::XATTR_NOFOLLOW)
    };
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(target_os = "macos")]
pub(crate) fn remove_xattr(path: &Path, name: &str) -> io::Result<()> {
    let (c_path, c_name) = c_strings(path, name)?;
    // SAFETY: valid C strings.
    let result = unsafe { libc::removexattr(c_path.as_ptr(), c_name.as_ptr(), libc::XATTR_NOFOLLOW) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOATTR) { Ok(()) } else { Err(error) }
    } else {
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn get_xattr(_: &Path, _: &str) -> io::Result<Option<Vec<u8>>> {
    Ok(None)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn set_xattr(_: &Path, _: &str, _: &[u8]) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "Finder tags need macOS"))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn remove_xattr(_: &Path, _: &str) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(list: &[(&str, u8)]) -> Vec<Tag> {
        list.iter().map(|(name, color)| Tag::new(*name, *color)).collect()
    }

    #[test]
    fn encode_and_decode_round_trip() {
        let list = tags(&[("Red", RED), ("Work", NO_COLOR), ("Café", BLUE), ("日本", GREEN)]);
        assert_eq!(decode(&encode(&list)), Some(list));
        assert_eq!(decode(&encode(&[])), Some(Vec::new()));
    }

    #[test]
    fn long_strings_and_many_tags_round_trip() {
        let list: Vec<Tag> = (0..300).map(|i| Tag::new(format!("tag number {i} with a long name"), 0)).collect();
        assert_eq!(decode(&encode(&list)), Some(list));
    }

    #[test]
    fn decodes_what_python_plistlib_writes() {
        // plistlib.dumps(['Red\n6', 'Work\n0'], fmt=FMT_BINARY), as Finder writes it.
        let bytes = [
            0x62, 0x70, 0x6c, 0x69, 0x73, 0x74, 0x30, 0x30, 0xa2, 0x01, 0x02, 0x55, 0x52, 0x65, 0x64, 0x0a, 0x36, 0x56,
            0x57, 0x6f, 0x72, 0x6b, 0x0a, 0x30, 0x08, 0x0b, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x18,
        ];
        assert_eq!(decode(&bytes), Some(tags(&[("Red", RED), ("Work", NO_COLOR)])));
    }

    #[test]
    fn garbage_is_not_a_tag_list() {
        assert_eq!(decode(b"not a plist at all, but long enough to have a trailer"), None);
        let mut bytes = encode(&tags(&[("a", 0)]));
        let last = bytes.len() - 1;
        bytes[last] = 0xFF;
        assert_eq!(decode(&bytes), None);
    }

    #[test]
    fn apply_keeps_order_spelling_and_colour() {
        let before = tags(&[("Work", BLUE), ("Red", RED)]);
        assert_eq!(
            apply(&before, &tags(&[("work", 0), ("Work", 0), ("Home", 0)]), &[]),
            tags(&[("Work", BLUE), ("Red", RED), ("work", 0), ("Home", 0)]),
            "case-sensitive like Finder; an existing tag keeps its colour"
        );
        assert_eq!(apply(&before, &[], &["Red".into()]), tags(&[("Work", BLUE)]));
        let nfc = "Caf\u{e9}";
        let nfd = "Cafe\u{301}";
        assert_eq!(apply(&tags(&[(nfc, 0)]), &tags(&[(nfd, 0)]), &[]), tags(&[(nfc, 0)]), "NFC and NFD are one tag");
        assert_eq!(apply(&tags(&[(nfc, 0)]), &[], &[nfd.into()]), Vec::new());
    }

    #[test]
    fn colour_tags_have_their_colour() {
        assert_eq!(default_color("Red"), RED);
        assert_eq!(default_color("Gray"), GRAY);
        assert_eq!(default_color("Work"), NO_COLOR);
    }

    #[test]
    fn a_seen_colour_is_remembered_for_the_name() {
        assert_eq!(color_for("SeenColourTestTag"), NO_COLOR);
        remember_colors(&tags(&[("SeenColourTestTag", BLUE)]));
        remember_colors(&tags(&[("SeenColourTestTag", NO_COLOR)]));
        assert_eq!(color_for("SeenColourTestTag"), BLUE);
        assert_eq!(color_for("Red"), RED);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn write_and_read_on_disk_with_the_finder_label() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "a").unwrap();
        assert_eq!(read(&file).unwrap(), Vec::new());
        write(&file, &tags(&[("Work", BLUE), ("Red", RED), ("plain", 0)])).unwrap();
        assert_eq!(read(&file).unwrap(), tags(&[("Work", BLUE), ("Red", RED), ("plain", 0)]));
        let info = get_xattr(&file, FINDER_INFO_XATTR).unwrap().unwrap();
        assert_eq!(label_of(&info), RED, "the label is the last coloured tag's colour");
        write(&file, &tags(&[("plain", 0)])).unwrap();
        // macOS removes a FinderInfo that is all zeros.
        let info = get_xattr(&file, FINDER_INFO_XATTR).unwrap();
        assert_eq!(info.map_or(NO_COLOR, |info| label_of(&info)), NO_COLOR);
        write(&file, &[]).unwrap();
        assert_eq!(get_xattr(&file, TAGS_XATTR).unwrap(), None);
        assert_eq!(read(&file).unwrap(), Vec::new());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_legacy_label_reads_as_its_colour_tag() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("g.txt");
        std::fs::write(&file, "g").unwrap();
        let mut info = vec![0u8; 32];
        info[9] = GREEN << 1;
        set_xattr(&file, FINDER_INFO_XATTR, &info).unwrap();
        assert_eq!(read(&file).unwrap(), tags(&[("Green", GREEN)]));
        set_xattr(&file, TAGS_XATTR, &encode(&tags(&[("Work", GREEN)]))).unwrap();
        assert_eq!(read(&file).unwrap(), tags(&[("Work", GREEN)]), "the colour is already carried");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_symlink_is_tagged_itself() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("t.txt");
        std::fs::write(&target, "t").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        write(&link, &tags(&[("Work", 0)])).unwrap();
        assert_eq!(read(&link).unwrap(), tags(&[("Work", 0)]));
        assert_eq!(read(&target).unwrap(), Vec::new());
    }
}
