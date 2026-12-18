//! Corruption of v3 on-disk fields that are not covered by a block or blob
//! checksum must result in an error when migrating, never in wrong data (or a
//! panic).
//!
//! The fixture is a v3 blob tree with LZ4 compressed blobs, written by
//! lsm-tree 3.x: keys `corruption-key-{0..20}` with values `value-{i}-` x 100.

use lsm_tree::{
    AbstractTree, AnyTree, Cache, Config, DescriptorTable, KvSeparationOptions,
    MemorySuperVersionSetProvider, SeqNo,
};
use std::{path::Path, sync::Arc};
use test_log::test;

const FIXTURE: &str = "test_fixture/v3_blob_tree_lz4";
const KEYS: usize = 20;

fn key(i: usize) -> String {
    format!("corruption-key-{i:04}")
}

fn value(i: usize) -> Vec<u8> {
    format!("value-{i}-").repeat(100).into_bytes()
}

fn load(path: &Path) -> lsm_tree::Result<AnyTree> {
    let cache = Arc::new(Cache::with_capacity_bytes(1_000_000));
    let descriptor_table = Arc::new(DescriptorTable::new(10));
    let version = lsm_tree::legacy::v3::load_manifest(path, &cache, &descriptor_table, None)?;
    let provider = Arc::new(MemorySuperVersionSetProvider::with_initial_version(version));

    Config::new(path, provider)
        .with_kv_separation(Some(KvSeparationOptions::default().separation_threshold(1)))
        .open()
}

fn copy_fixture() -> std::io::Result<tempfile::TempDir> {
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

    let dir = tempfile::tempdir()?;
    copy_dir(Path::new(FIXTURE), dir.path())?;
    Ok(dir)
}

fn flip_bit(path: &Path, offset: usize, bit: u8) -> std::io::Result<()> {
    let mut bytes = std::fs::read(path)?;
    bytes[offset] ^= 1 << bit;
    std::fs::write(path, bytes)
}

/// Every read returns either the right data or an error
fn check_no_wrong_data(path: &Path, what: &str) {
    let Ok(tree) = load(path) else {
        return;
    };

    for i in 0..KEYS {
        match tree.get(key(i), SeqNo::MAX) {
            Ok(Some(v)) => assert_eq!(&*v, &*value(i), "{what}: wrong value for {}", key(i)),
            Ok(None) => panic!("{what}: {} disappeared", key(i)),
            Err(_) => {}
        }
    }

    for item in tree.iter(SeqNo::MAX, None) {
        use lsm_tree::Guard;

        if let Ok((k, v)) = item.into_inner() {
            let i: usize = std::str::from_utf8(&k)
                .expect("utf8")
                .trim_start_matches("corruption-key-")
                .parse()
                .expect("number");
            assert_eq!(&*v, &*value(i), "{what}: wrong value in scan");
        }
    }
}

#[test]
#[cfg(feature = "lz4_flex_0")]
fn legacy_v3_untouched_fixture_loads() -> lsm_tree::Result<()> {
    let dir = copy_fixture()?;
    let tree = load(dir.path())?;
    assert_eq!(2, tree.blob_file_count());
    for i in 0..KEYS {
        assert_eq!(Some(value(i).into()), tree.get(key(i), SeqNo::MAX)?);
    }
    Ok(())
}

/// v3 blob headers store the uncompressed value length, which is not covered
/// by the blob checksum
#[test]
#[cfg(feature = "lz4_flex_0")]
fn legacy_v3_corruption_blob_value_length() -> lsm_tree::Result<()> {
    let mut checked = 0;

    for blob_file in ["0", "1"] {
        let bytes = std::fs::read(Path::new(FIXTURE).join("blobs").join(blob_file))?;

        for i in 0..KEYS {
            // [..., real_val_len: u32, on_disk_val_len: u32, key, value]
            let key = key(i);
            let Some(key_pos) = bytes.windows(key.len()).position(|w| w == key.as_bytes()) else {
                continue;
            };

            for offset in key_pos - 8..key_pos {
                for bit in [0, 1, 4, 7] {
                    let dir = copy_fixture()?;
                    flip_bit(&dir.path().join("blobs").join(blob_file), offset, bit)?;
                    check_no_wrong_data(
                        dir.path(),
                        &format!("blobs/{blob_file} @ {offset} bit {bit}"),
                    );
                    checked += 1;
                }
            }
        }
    }

    assert_eq!(KEYS * 8 * 4, checked, "every blob header should be found");

    Ok(())
}

/// The v3 version file is covered by a checksum in "current"
#[test]
fn legacy_v3_corruption_version_file() -> lsm_tree::Result<()> {
    let current = std::fs::read(Path::new(FIXTURE).join("current"))?;
    let version_id = u64::from_le_bytes(current[..8].try_into().expect("8 bytes"));
    let version_file = format!("v{version_id}");
    let len = std::fs::read(Path::new(FIXTURE).join(&version_file))?.len();

    for offset in 0..len {
        let dir = copy_fixture()?;
        flip_bit(&dir.path().join(&version_file), offset, (offset % 8) as u8)?;

        let cache = Arc::new(Cache::with_capacity_bytes(1_000_000));
        let descriptor_table = Arc::new(DescriptorTable::new(10));
        assert!(
            lsm_tree::legacy::v3::load_manifest(dir.path(), &cache, &descriptor_table, None)
                .is_err(),
            "corrupted {version_file} @ {offset} was accepted",
        );
    }

    // Corrupting the stored checksum (or its type) is detected as well
    for offset in 8..current.len() {
        let dir = copy_fixture()?;
        flip_bit(&dir.path().join("current"), offset, 3)?;

        let cache = Arc::new(Cache::with_capacity_bytes(1_000_000));
        let descriptor_table = Arc::new(DescriptorTable::new(10));
        assert!(
            lsm_tree::legacy::v3::load_manifest(dir.path(), &cache, &descriptor_table, None)
                .is_err(),
            "corrupted current @ {offset} was accepted",
        );
    }

    Ok(())
}
