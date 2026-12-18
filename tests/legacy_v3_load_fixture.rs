//! Migration of v3 trees, written by the actual v3 code (lsm-tree 3.x),
//! through the legacy manifest loader.
//!
//! The fixtures span several levels, contain tombstones and (for the blob
//! tree) several blob files, and still have the old manifest versions lying
//! around (v3 cleans them up lazily).

use lsm_tree::{
    compaction::Major, AbstractTree, AnyTree, Cache, Config, DescriptorTable, KvSeparationOptions,
    MemorySuperVersionSetProvider, SeqNo, SequenceNumberCounter,
};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use test_log::test;

/// The writes the fixtures were generated with (one flush per batch, plus a
/// leveled compaction after the second one)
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

fn load(fixture: &str, blob: bool) -> lsm_tree::Result<()> {
    // Work on a copy, so the committed fixture is never mutated
    let dir = tempfile::tempdir()?;
    copy_dir(&Path::new("test_fixture").join(fixture), dir.path())?;

    let cache = Arc::new(Cache::with_capacity_bytes(1_000_000));
    let descriptor_table = Arc::new(DescriptorTable::new(10));
    let version = lsm_tree::legacy::v3::load_manifest(&dir, &cache, &descriptor_table, None)?;
    let provider = Arc::new(MemorySuperVersionSetProvider::with_initial_version(version));

    let tree = Config::new(dir.path(), provider.clone())
        .with_kv_separation(blob.then(|| KvSeparationOptions::default().separation_threshold(64)))
        .open()?;

    assert_eq!(3, tree.table_count());
    if blob {
        assert!(tree.blob_file_count() > 1, "fixture should have blob files");
    }

    let expected = expected_contents();
    assert_eq!(expected, scan(&tree)?);
    assert_eq!(
        expected
            .iter()
            .rev()
            .map(|(k, _)| k.clone())
            .collect::<Vec<_>>(),
        tree.iter(SeqNo::MAX, None)
            .rev()
            .map(|g| {
                use lsm_tree::Guard;
                String::from_utf8(g.key().expect("key").to_vec()).expect("utf8")
            })
            .collect::<Vec<_>>(),
    );
    for i in 0..60 {
        let key = format!("key{i:03}");
        let got = tree
            .get(&key, SeqNo::MAX)?
            .map(|v| String::from_utf8(v.to_vec()).expect("utf8"));
        assert_eq!(expected.get(&key), got.as_ref(), "{key}");
    }

    // The migrated tree is fully usable: new tables (and blob files) are
    // written in the v4 format next to the v3 ones, and compaction rewrites
    // everything
    let seqno = SequenceNumberCounter::new(1_000);
    let mut expected = expected;
    for i in (0..60).step_by(5) {
        let key = format!("key{i:03}");
        let value = format!("new-{i}-{}", "n".repeat(if i % 2 == 0 { 200 } else { 5 }));
        tree.insert(key.as_str(), value.as_str(), seqno.next());
        expected.insert(key, value);
    }
    tree.remove("key001", seqno.next());
    expected.remove("key001");
    provider.flush_active_memtable(&tree, seqno.next(), 0)?;
    assert_eq!(expected, scan(&tree)?);

    for _ in 0..3 {
        provider.compact(
            &tree,
            Arc::new(Major::default()),
            seqno.next(),
            seqno.get() - 1,
        )?;
        assert_eq!(expected, scan(&tree)?);
    }

    Ok(())
}

#[test]
fn legacy_v3_load_tree_fixture() -> lsm_tree::Result<()> {
    load("v3_tree", false)
}

#[test]
fn legacy_v3_load_blob_tree_fixture_with_levels() -> lsm_tree::Result<()> {
    load("v3_blob_tree_levels", true)
}
