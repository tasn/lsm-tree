//! On-disk format compatibility.
//!
//! - The encoding of version edits (what embedders persist) is pinned with
//!   golden bytes, so any change to it is deliberate.
//! - Trees written by this format version are committed as fixtures
//!   (`test_fixture/v4_*`, tables + blob files + an encoded edit log) and
//!   must keep recovering with exactly the same contents.
//!
//! If a format change is intended, bump the format version and add new
//! fixtures (`cargo test --test format_compat -- --ignored generate`), but
//! keep the old ones: they are what users have on disk.

use lsm_tree::{
    blob_tree::{FragmentationEntry, FragmentationMap},
    coding::{Decode, Encode},
    compaction::{Leveled, Major},
    config::BlockSizePolicy,
    AbstractTree, AnyTree, BlobFileRef, Checksum, Config, EditRecord, IoSuperVersionSetProvider,
    KvSeparationOptions, RawVersionData, SeqNo, SequenceNumberCounter, TableRef, VersionEdit,
    VersionEditPersister,
};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::Path,
    sync::Arc,
};
use test_log::test;

// ---------------------------------------------------------------------------
// Version edit encoding
// ---------------------------------------------------------------------------

/// An edit containing every record type
fn golden_edit() -> VersionEdit {
    let mut frag_map = FragmentationMap::default();
    frag_map.insert(7, FragmentationEntry::new(3, 1_000, 600));

    VersionEdit::new(vec![
        EditRecord::AddTables {
            level: 1,
            tables: vec![
                TableRef::new(4, Checksum::from_raw(0x0123_4567_89ab_cdef)),
                TableRef::with_global_seqno(5, Checksum::from_raw(u128::MAX), 42),
            ],
        },
        EditRecord::AddBlobFiles {
            blob_files: vec![BlobFileRef::new(7, Checksum::from_raw(99))],
        },
        EditRecord::DropTables(vec![1, 2]),
        EditRecord::MoveTables {
            dst_lvl: 6,
            tables: vec![3],
        },
        EditRecord::DropBlobFiles(vec![6]),
        EditRecord::SetVersionSeqno(1_234_567),
        EditRecord::UpdateFragMap(frag_map),
        EditRecord::SetFlushWatermark(1_234_000),
    ])
}

const GOLDEN_EDIT_HEX: &str = "080001020400efcdab89674523010000000000000000000500ffffffffffffffffffffffffffffffff2a010107006300000000000000000000000000000002020102030601030401060587ad4b0601000000070000000000000003000000e803000000000000580200000000000007d0a84b";

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

#[test]
fn format_version_edit_encoding_is_stable() -> lsm_tree::Result<()> {
    let encoded = golden_edit().encode_into_vec();
    assert_eq!(
        GOLDEN_EDIT_HEX,
        to_hex(&encoded),
        "the version edit encoding changed: this breaks recovery of every persisted edit",
    );

    // Decoding the golden bytes gives back the same edit
    let decoded = VersionEdit::decode_from(&mut from_hex(GOLDEN_EDIT_HEX).as_slice())?;
    assert_eq!(GOLDEN_EDIT_HEX, to_hex(&decoded.encode_into_vec()));

    Ok(())
}

// ---------------------------------------------------------------------------
// Tree fixtures
// ---------------------------------------------------------------------------

const FIXTURE_ROOT: &str = "test_fixture";

fn fixture_name(blob: bool) -> &'static str {
    if blob {
        "v4_blob_tree"
    } else {
        "v4_tree"
    }
}

/// Fixed config, independent of any defaults that may change
fn open_tree(
    path: &Path,
    blob: bool,
    provider: Arc<IoSuperVersionSetProvider>,
) -> lsm_tree::Result<AnyTree> {
    Config::new(path, provider)
        .data_block_size_policy(BlockSizePolicy::all(512))
        .with_kv_separation(blob.then(|| {
            KvSeparationOptions::default()
                .separation_threshold(64)
                .file_target_size(4_096)
        }))
        .open()
}

/// Appends length-prefixed encoded edits
struct LogPersister(Vec<u8>);

impl VersionEditPersister for LogPersister {
    type Error = lsm_tree::Error;

    fn persist(&mut self, edit: &VersionEdit) -> lsm_tree::Result<()> {
        let bytes = edit.encode_into_vec();
        self.0
            .extend_from_slice(&u32::try_from(bytes.len()).expect("small").to_le_bytes());
        self.0.extend_from_slice(&bytes);
        Ok(())
    }
}

fn replay(log: &[u8]) -> lsm_tree::Result<RawVersionData> {
    let mut raw = RawVersionData::default();
    let mut rest = log;
    while !rest.is_empty() {
        let len = u32::from_le_bytes(rest[..4].try_into().expect("4 bytes")) as usize;
        raw.apply(&VersionEdit::decode_from(&mut &rest[4..4 + len])?);
        rest = &rest[4 + len..];
    }
    Ok(raw)
}

/// The deterministic contents of the fixtures
fn fixture_writes() -> Vec<Vec<(String, Option<String>)>> {
    (0..4)
        .map(|batch| {
            (0..60)
                .filter(|i| (i + batch) % 3 != 0)
                .map(|i| {
                    let key = format!("key{i:03}");
                    if (i + batch) % 11 == 0 {
                        (key, None)
                    } else {
                        let len = if i % 4 == 0 { 300 } else { 10 };
                        (key, Some(format!("{batch}-{i}-{}", "v".repeat(len))))
                    }
                })
                .collect()
        })
        .collect()
}

fn expected_contents() -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for batch in fixture_writes() {
        for (k, v) in batch {
            match v {
                Some(v) => map.insert(k, v),
                None => map.remove(&k),
            };
        }
    }
    map
}

fn scan(tree: &AnyTree) -> lsm_tree::Result<BTreeMap<String, String>> {
    use lsm_tree::Guard;

    tree.iter(SeqNo::MAX, None)
        .map(|g| {
            let (k, v) = g.into_inner()?;
            Ok((
                String::from_utf8(k.to_vec()).expect("utf8"),
                String::from_utf8(v.to_vec()).expect("utf8"),
            ))
        })
        .collect()
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &dst.join(entry.file_name()))?;
        } else {
            std::fs::copy(entry.path(), dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}

fn generate(blob: bool) -> lsm_tree::Result<()> {
    let root = Path::new(FIXTURE_ROOT).join(fixture_name(blob));
    if root.try_exists()? {
        std::fs::remove_dir_all(&root)?;
    }

    let provider = Arc::new(IoSuperVersionSetProvider::new());
    let tree = open_tree(&root.join("tree"), blob, provider.clone())?;
    let seqno = SequenceNumberCounter::default();
    let mut persister = LogPersister(vec![]);

    for (idx, batch) in fixture_writes().into_iter().enumerate() {
        for (k, v) in batch {
            match v {
                Some(v) => tree.insert(k, v, seqno.next()),
                None => tree.remove(k, seqno.next()),
            };
        }
        provider.flush_active_memtable(&mut persister, &tree, seqno.next(), 0)?;

        // Spread the data over several levels
        if idx == 1 {
            provider.compact(
                &mut persister,
                &tree,
                Arc::new(Leveled::default().with_l0_threshold(2)),
                seqno.next(),
                0,
            )?;
        }
    }
    provider.prune(0);
    assert_eq!(expected_contents(), scan(&tree)?);

    let mut log = std::fs::File::create(root.join("edits.log"))?;
    log.write_all(&persister.0)?;
    log.sync_all()?;
    Ok(())
}

/// Regenerates the fixtures; only run this when adding a new format version
#[test]
#[ignore = "regenerates the committed fixtures"]
fn generate_v4_fixtures() -> lsm_tree::Result<()> {
    generate(false)?;
    generate(true)
}

fn load_fixture(blob: bool) -> lsm_tree::Result<()> {
    // Work on a copy, so the committed fixture is never mutated
    let dir = tempfile::tempdir()?;
    copy_dir(
        &Path::new(FIXTURE_ROOT).join(fixture_name(blob)),
        dir.path(),
    )?;

    let mut log = vec![];
    std::fs::File::open(dir.path().join("edits.log"))?.read_to_end(&mut log)?;
    let raw = replay(&log)?;

    let provider = Arc::new(IoSuperVersionSetProvider::new());
    let tree = open_tree(&dir.path().join("tree"), blob, provider.clone())?;
    provider.hydrate(&tree, &raw)?;

    assert!(tree.table_count() > 1, "fixture should have several tables");
    if blob {
        assert!(tree.blob_file_count() > 0, "fixture should have blob files");
    }

    let expected = expected_contents();
    assert_eq!(expected, scan(&tree)?);
    for i in 0..60 {
        let key = format!("key{i:03}");
        let got = tree
            .get(&key, SeqNo::MAX)?
            .map(|v| String::from_utf8(v.to_vec()).expect("utf8"));
        assert_eq!(expected.get(&key), got.as_ref(), "{key}");
    }

    // The recovered tree is fully usable
    let seqno = SequenceNumberCounter::new(1_000_000);
    let mut persister = LogPersister(log);
    tree.insert("key000", "new", seqno.next());
    provider.flush_active_memtable(&mut persister, &tree, seqno.next(), 0)?;
    provider.compact(
        &mut persister,
        &tree,
        Arc::new(Major::default()),
        seqno.next(),
        0,
    )?;
    let mut expected = expected;
    expected.insert("key000".into(), "new".into());
    assert_eq!(expected, scan(&tree)?);

    Ok(())
}

#[test]
fn format_load_v4_tree_fixture() -> lsm_tree::Result<()> {
    load_fixture(false)
}

#[test]
fn format_load_v4_blob_tree_fixture() -> lsm_tree::Result<()> {
    load_fixture(true)
}
