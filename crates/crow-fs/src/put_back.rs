//! Where trashed items came from: Finder's Put Back records in a Trash
//! folder's `.DS_Store`.
//!
//! For every item moved to the Trash (by Finder, and by `NSFileManager
//! trashItemAtURL:`, which Crow uses), macOS writes two records under the
//! item's name in the Trash's `.DS_Store`: `ptbL`, the original folder relative
//! to the volume root with a trailing slash (`Users/me/Projects/`), and `ptbN`,
//! the original name (the item may have been renamed in the Trash to avoid a
//! clash). Reading them needs Full Disk Access, like listing the Trash (M12 B0).
//!
//! `.DS_Store` is a private format: a buddy-allocated file holding one B-tree
//! of records (name, four-letter code, typed value). This is a read-only walk
//! for the two Put Back codes and nothing else. It never panics on a damaged
//! file: anything it cannot follow is skipped, and the records found so far stay.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

/// The file name macOS keeps the records in, inside each Trash folder.
pub const STORE_NAME: &str = ".DS_Store";

/// Deepest B-tree Crow follows; real stores are one or two levels.
const MAX_DEPTH: usize = 16;
/// Most nodes visited in one store, so a cycle in a damaged file ends.
const MAX_NODES: usize = 100_000;

/// The original locations of the items in one Trash folder, by their name in
/// the Trash.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Origins {
    by_name: HashMap<String, PathBuf>,
}

impl Origins {
    /// Read `<trash>/.DS_Store`. `root` is the volume the Trash belongs to
    /// (`/` for the home Trash), which the recorded folders are relative to. A
    /// missing store means no records; a store that can't be opened
    /// (permissions) is an error, so "unknown" never reads as "none".
    pub fn read(trash: &Path, root: &Path) -> io::Result<Self> {
        match fs::read(trash.join(STORE_NAME)) {
            Ok(bytes) => Ok(Self::parse(&bytes, root)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// The origins recorded in a store's bytes. Items with only one of the two
    /// records are left out.
    pub fn parse(bytes: &[u8], root: &Path) -> Self {
        let mut folders: HashMap<String, String> = HashMap::new();
        let mut names: HashMap<String, String> = HashMap::new();
        for record in records(bytes) {
            match &record.code {
                b"ptbL" => folders.insert(key(&record.name), record.value),
                b"ptbN" => names.insert(key(&record.name), record.value),
                _ => None,
            };
        }
        let by_name = folders
            .into_iter()
            .filter_map(|(name, folder)| {
                let original = names.get(&name)?;
                Some((name, original_path(root, &folder, original)?))
            })
            .collect();
        Self { by_name }
    }

    /// Where the item called `name` in the Trash came from, folder and name.
    pub fn get(&self, name: &str) -> Option<&Path> {
        self.by_name.get(&key(name)).map(PathBuf::as_path)
    }

    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }
}

/// Names compare in NFD: the store and the listing may spell an accented name
/// differently.
fn key(name: &str) -> String {
    if name.is_ascii() { name.to_owned() } else { name.nfd().collect() }
}

/// `root` + the recorded folder + the recorded name. A record that would leave
/// the volume (`..`, an absolute part) or names no file is refused.
fn original_path(root: &Path, folder: &str, name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return None;
    }
    let mut path = root.to_path_buf();
    for part in folder.split('/').filter(|part| !part.is_empty() && *part != ".") {
        if part == ".." {
            return None;
        }
        path.push(part);
    }
    path.push(name);
    Some(path)
}

/// One record of the kinds this reader keeps: a string value.
#[derive(Debug, PartialEq, Eq)]
struct Record {
    name: String,
    code: [u8; 4],
    value: String,
}

/// Every string (`ustr`) record in the store, in tree order. Other value types
/// are stepped over.
fn records(bytes: &[u8]) -> Vec<Record> {
    let mut out = Vec::new();
    let Some(store) = Store::open(bytes) else { return out };
    let Some(header) = store.directory("DSDB").and_then(|block| store.block(block)) else { return out };
    let mut header = Reader::new(header);
    let Some(root) = header.u32() else { return out };
    let mut visited = 0;
    store.walk(root, 0, &mut visited, &mut out);
    out
}

/// The allocator's view of the file: block addresses and named directories.
struct Store<'a> {
    /// The file after its 4-byte prefix; every offset counts from here.
    data: &'a [u8],
    addresses: Vec<u32>,
    directories: Vec<(String, u32)>,
}

impl<'a> Store<'a> {
    fn open(bytes: &'a [u8]) -> Option<Self> {
        // 00 00 00 01, "Bud1", root block offset, size, the offset again.
        let mut head = Reader::new(bytes);
        if head.u32()? != 1 || head.take(4)? != b"Bud1" {
            return None;
        }
        let offset = head.u32()? as usize;
        let size = head.u32()? as usize;
        if head.u32()? as usize != offset {
            return None;
        }
        let data = &bytes[4..];
        let mut root = Reader::new(data.get(offset..offset.checked_add(size)?)?);
        let count = root.u32()? as usize;
        root.u32()?;
        // The address table is padded to a multiple of 256 entries.
        let slots = count.div_ceil(256).max(1) * 256;
        let mut addresses = Vec::with_capacity(count.min(4096));
        for i in 0..slots {
            let address = root.u32()?;
            if i < count {
                addresses.push(address);
            }
        }
        let mut directories = Vec::new();
        for _ in 0..root.u32()? {
            let len = root.u8()? as usize;
            let name = String::from_utf8_lossy(root.take(len)?).into_owned();
            directories.push((name, root.u32()?));
        }
        Some(Self { data, addresses, directories })
    }

    fn directory(&self, name: &str) -> Option<u32> {
        self.directories.iter().find(|(n, _)| n == name).map(|(_, block)| *block)
    }

    /// A block's bytes: the low five bits of its address are log2(size), the
    /// rest its offset.
    fn block(&self, number: u32) -> Option<&'a [u8]> {
        let address = *self.addresses.get(number as usize)?;
        let offset = (address & !0x1f) as usize;
        let size = 1usize.checked_shl(address & 0x1f)?;
        self.data.get(offset..offset.checked_add(size)?)
    }

    /// A node: `P`, a count, then either records (leaf, `P` = 0) or pairs of
    /// (child block, record) with `P` the rightmost child.
    fn walk(&self, number: u32, depth: usize, visited: &mut usize, out: &mut Vec<Record>) {
        *visited += 1;
        if depth > MAX_DEPTH || *visited > MAX_NODES {
            return;
        }
        let Some(block) = self.block(number) else { return };
        let mut node = Reader::new(block);
        let (Some(rightmost), Some(count)) = (node.u32(), node.u32()) else { return };
        for _ in 0..count {
            if rightmost != 0 {
                let Some(child) = node.u32() else { return };
                self.walk(child, depth + 1, visited, out);
            }
            match read_record(&mut node) {
                Some(Some(record)) => out.push(record),
                Some(None) => {}
                // A value this reader can't size: the rest of the node can't be read.
                None => return,
            }
        }
        if rightmost != 0 {
            self.walk(rightmost, depth + 1, visited, out);
        }
    }
}

/// One record: name length (UTF-16 units), name, code, type, value. `Some(None)`
/// is a record that isn't a string; `None` means the node can't be read further.
fn read_record(node: &mut Reader) -> Option<Option<Record>> {
    let name = node.utf16()?;
    let code: [u8; 4] = node.take(4)?.try_into().ok()?;
    let kind = node.take(4)?;
    let value = match kind {
        b"ustr" => Some(node.utf16()?),
        b"long" | b"shor" | b"type" => node.take(4).map(|_| None)?,
        b"bool" => node.take(1).map(|_| None)?,
        b"comp" | b"dutc" => node.take(8).map(|_| None)?,
        b"blob" => {
            let len = node.u32()? as usize;
            node.take(len).map(|_| None)?
        }
        _ => return None,
    };
    Some(value.map(|value| Record { name, code, value }))
}

/// Big-endian reads that stop at the end instead of panicking.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let slice = self.bytes.get(self.at..self.at.checked_add(len)?)?;
        self.at += len;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// A UTF-16BE string led by its length in code units.
    fn utf16(&mut self) -> Option<String> {
        let units = self.u32()? as usize;
        let bytes = self.take(units.checked_mul(2)?)?;
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|&b| u16::from_be_bytes(b)).collect();
        Some(String::from_utf16_lossy(&units))
    }
}

#[cfg(test)]
#[path = "put_back_tests.rs"]
mod tests;
