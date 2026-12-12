use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::*;
use crate::test_support::TempDir;

/// A record as the store holds it: name, code, type and the encoded value.
#[derive(Clone)]
struct Rec {
    name: String,
    code: &'static [u8; 4],
    kind: &'static [u8; 4],
    value: Vec<u8>,
}

fn utf16(s: &str) -> Vec<u8> {
    let units: Vec<u16> = s.encode_utf16().collect();
    let mut out = (units.len() as u32).to_be_bytes().to_vec();
    for unit in units {
        out.extend(unit.to_be_bytes());
    }
    out
}

fn ustr(name: &str, code: &'static [u8; 4], value: &str) -> Rec {
    Rec { name: name.into(), code, kind: b"ustr", value: utf16(value) }
}

/// The pair macOS writes for one trashed item.
fn put_back(name: &str, folder: &str, original: &str) -> Vec<Rec> {
    vec![ustr(name, b"ptbL", folder), ustr(name, b"ptbN", original)]
}

/// Records of the other types a real store holds, to step over.
fn noise(name: &str) -> Vec<Rec> {
    vec![
        Rec { name: name.into(), code: b"Iloc", kind: b"blob", value: [&16u32.to_be_bytes()[..], &[7; 16]].concat() },
        Rec { name: name.into(), code: b"dilc", kind: b"long", value: 3u32.to_be_bytes().to_vec() },
        Rec { name: name.into(), code: b"lg1S", kind: b"comp", value: 9u64.to_be_bytes().to_vec() },
        Rec { name: name.into(), code: b"moDD", kind: b"dutc", value: 1u64.to_be_bytes().to_vec() },
        Rec { name: name.into(), code: b"vSrn", kind: b"bool", value: vec![1] },
        Rec { name: name.into(), code: b"icvt", kind: b"shor", value: 12u32.to_be_bytes().to_vec() },
        Rec { name: name.into(), code: b"vstl", kind: b"type", value: b"Nlsv".to_vec() },
    ]
}

fn encode(rec: &Rec) -> Vec<u8> {
    let mut out = utf16(&rec.name);
    out.extend(rec.code);
    out.extend(rec.kind);
    out.extend(&rec.value);
    out
}

enum Node {
    Leaf(Vec<Rec>),
    /// (child, the record after it), then the rightmost child.
    Internal(Vec<(Node, Rec)>, Box<Node>),
}

/// Writes a store the way the format lays it out: header, blocks of 4 KiB at
/// 4 KiB offsets, the allocator's root block last.
struct Writer {
    blocks: Vec<Vec<u8>>,
}

impl Writer {
    fn add(&mut self, bytes: Vec<u8>) -> u32 {
        self.blocks.push(bytes);
        (self.blocks.len() - 1) as u32
    }

    fn node(&mut self, node: &Node) -> u32 {
        let mut out = Vec::new();
        match node {
            Node::Leaf(records) => {
                out.extend(0u32.to_be_bytes());
                out.extend((records.len() as u32).to_be_bytes());
                for rec in records {
                    out.extend(encode(rec));
                }
            }
            Node::Internal(pairs, rightmost) => {
                let children: Vec<u32> = pairs.iter().map(|(child, _)| self.node(child)).collect();
                let right = self.node(rightmost);
                out.extend(right.to_be_bytes());
                out.extend((pairs.len() as u32).to_be_bytes());
                for ((_, rec), child) in pairs.iter().zip(children) {
                    out.extend(child.to_be_bytes());
                    out.extend(encode(rec));
                }
            }
        }
        self.add(out)
    }

    fn store(root: &Node) -> Vec<u8> {
        let mut writer = Writer { blocks: Vec::new() };
        let header = writer.add(Vec::new());
        let root = writer.node(root);
        let mut info = root.to_be_bytes().to_vec();
        info.extend([0; 16]);
        info.extend(4096u32.to_be_bytes());
        writer.blocks[header as usize] = info;

        const SIZE: usize = 4096;
        let mut data = vec![0u8; SIZE * (writer.blocks.len() + 2)];
        let mut addresses = Vec::new();
        for (i, block) in writer.blocks.iter().enumerate() {
            assert!(block.len() <= SIZE, "test block too big");
            let offset = SIZE * (i + 1);
            data[offset..offset + block.len()].copy_from_slice(block);
            addresses.push(offset as u32 | 12);
        }
        let mut alloc = (addresses.len() as u32).to_be_bytes().to_vec();
        alloc.extend(0u32.to_be_bytes());
        for i in 0..256 {
            alloc.extend(addresses.get(i).copied().unwrap_or(0).to_be_bytes());
        }
        alloc.extend(1u32.to_be_bytes());
        alloc.push(4);
        alloc.extend(b"DSDB");
        alloc.extend(header.to_be_bytes());
        alloc.extend([0; 32 * 4]); // 32 empty free lists
        let alloc_offset = SIZE * (writer.blocks.len() + 1);
        data[alloc_offset..alloc_offset + alloc.len()].copy_from_slice(&alloc);

        data[0..4].copy_from_slice(b"Bud1");
        for (at, value) in [(4, alloc_offset), (8, 2048), (12, alloc_offset)] {
            data[at..at + 4].copy_from_slice(&(value as u32).to_be_bytes());
        }
        [&1u32.to_be_bytes()[..], &data].concat()
    }
}

fn root() -> PathBuf {
    PathBuf::from("/")
}

#[test]
fn finds_the_original_folder_and_name_of_each_item() {
    let mut records = noise("a.txt");
    records.extend(put_back("a.txt", "Users/me/Projects/", "a.txt"));
    records.extend(put_back("Photos", "Users/me/", "Photos"));
    records.extend(noise("zzz"));
    let origins = Origins::parse(&Writer::store(&Node::Leaf(records)), &root());

    assert_eq!(origins.len(), 2);
    assert_eq!(origins.get("a.txt"), Some(Path::new("/Users/me/Projects/a.txt")));
    assert_eq!(origins.get("Photos"), Some(Path::new("/Users/me/Photos")));
    assert_eq!(origins.get("zzz"), None);
}

#[test]
fn an_item_renamed_in_the_trash_goes_back_under_its_own_name() {
    let store = Writer::store(&Node::Leaf(put_back("a 2.txt", "Users/me/", "a.txt")));
    let origins = Origins::parse(&store, &root());
    assert_eq!(origins.get("a 2.txt"), Some(Path::new("/Users/me/a.txt")));
    assert_eq!(origins.get("a.txt"), None);
}

#[test]
fn reads_records_in_every_node_of_a_deeper_tree() {
    let leaf = |names: &[&str]| Node::Leaf(names.iter().flat_map(|n| put_back(n, &format!("f/{n}/"), n)).collect());
    // Separator records in internal nodes are records too.
    let tree = Node::Internal(
        vec![
            (leaf(&["a", "b"]), ustr("c", b"ptbL", "f/c/")),
            (
                Node::Internal(vec![(leaf(&["d"]), ustr("c", b"ptbN", "c"))], Box::new(leaf(&["e"]))),
                ustr("f", b"ptbL", "f/f/"),
            ),
        ],
        Box::new(Node::Leaf([vec![ustr("f", b"ptbN", "f")], put_back("g", "f/g/", "g")].concat())),
    );
    let origins = Origins::parse(&Writer::store(&tree), &root());
    for name in ["a", "b", "c", "d", "e", "f", "g"] {
        assert_eq!(origins.get(name), Some(PathBuf::from(format!("/f/{name}/{name}")).as_path()), "{name}");
    }
}

#[test]
fn needs_both_records() {
    let store = Writer::store(&Node::Leaf(vec![ustr("a", b"ptbL", "x/"), ustr("b", b"ptbN", "b")]));
    assert!(Origins::parse(&store, &root()).is_empty());
}

#[test]
fn names_match_in_either_unicode_form() {
    let nfd = "Cafe\u{301}.txt";
    let store = Writer::store(&Node::Leaf(put_back(nfd, "Users/me/", nfd)));
    let origins = Origins::parse(&store, &root());
    assert_eq!(origins.get("Caf\u{e9}.txt"), Some(PathBuf::from(format!("/Users/me/{nfd}")).as_path()));
}

#[test]
fn a_volume_trash_is_relative_to_its_volume() {
    let store = Writer::store(&Node::Leaf(put_back("a", "Shoots/2026/", "a")));
    let origins = Origins::parse(&store, Path::new("/Volumes/Disk"));
    assert_eq!(origins.get("a"), Some(Path::new("/Volumes/Disk/Shoots/2026/a")));
}

#[test]
fn refuses_a_record_that_leaves_the_volume_or_names_no_file() {
    let mut records = put_back("up", "Users/../../etc/", "up");
    records.extend(put_back("slash", "Users/", "a/b"));
    records.extend(put_back("dots", "Users/", ".."));
    records.extend(put_back("empty", "Users/", ""));
    records.extend(put_back("ok", "", "ok"));
    let origins = Origins::parse(&Writer::store(&Node::Leaf(records)), &root());
    assert_eq!(origins.len(), 1);
    assert_eq!(origins.get("ok"), Some(Path::new("/ok")));
}

#[test]
fn damaged_stores_never_panic() {
    let mut records = noise("a");
    records.extend(put_back("a", "x/", "a"));
    let store = Writer::store(&Node::Internal(
        vec![(Node::Leaf(put_back("b", "y/", "b")), ustr("c", b"ptbN", "c"))],
        Box::new(Node::Leaf(records)),
    ));
    for len in 0..store.len() {
        let _ = Origins::parse(&store[..len], &root());
    }
    let mut rng = 0x2545_f491_4f6c_dd1du64;
    for _ in 0..2000 {
        let mut bytes = store.clone();
        for _ in 0..8 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let at = (rng as usize) % bytes.len();
            bytes[at] = (rng >> 32) as u8;
        }
        let _ = Origins::parse(&bytes, &root());
    }
    assert!(Origins::parse(b"", &root()).is_empty());
    assert!(Origins::parse(&[0xff; 64], &root()).is_empty());
}

#[test]
fn an_unknown_value_type_ends_its_node_but_keeps_what_came_before() {
    let mut records = put_back("a", "x/", "a");
    records.push(Rec { name: "b".into(), code: b"ptbL", kind: b"????", value: vec![0; 4] });
    records.extend(put_back("c", "x/", "c"));
    let origins = Origins::parse(&Writer::store(&Node::Leaf(records)), &root());
    assert_eq!(origins.get("a"), Some(Path::new("/x/a")));
    assert_eq!(origins.get("c"), None);
}

#[test]
fn a_node_that_points_at_itself_ends() {
    let mut store = Writer::store(&Node::Internal(
        vec![(Node::Leaf(put_back("a", "x/", "a")), ustr("b", b"ptbL", "x/"))],
        Box::new(Node::Leaf(Vec::new())),
    ));
    // The internal node is block 3 (header 0, children 1 and 2); make its
    // rightmost child itself.
    let node = 4 + 4096 * 4;
    store[node..node + 4].copy_from_slice(&3u32.to_be_bytes());
    let origins = Origins::parse(&store, &root());
    assert_eq!(origins.get("a"), Some(Path::new("/x/a")));
}

#[test]
fn reading_a_trash_folder() {
    let dir = TempDir::new("crow-put-back-");
    assert!(Origins::read(&dir, &root()).expect("no store is no records").is_empty());

    std::fs::write(dir.join(STORE_NAME), Writer::store(&Node::Leaf(put_back("a", "x/", "a")))).unwrap();
    assert_eq!(Origins::read(&dir, &root()).unwrap().get("a"), Some(Path::new("/x/a")));

    std::fs::set_permissions(dir.join(STORE_NAME), std::fs::Permissions::from_mode(0o000)).unwrap();
    let denied = Origins::read(&dir, &root());
    std::fs::set_permissions(dir.join(STORE_NAME), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(denied.map_err(|e| e.kind()), Err(std::io::ErrorKind::PermissionDenied), "unknown is not none");
}
