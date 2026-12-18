//! Corruption of on-disk fields that are not covered by a block or blob checksum
//! must result in an error, never in wrong data (or a panic).

use lsm_tree::{AbstractTree, AnyTree, Config, KvSeparationOptions, SeqNo, SequenceNumberCounter};
use std::path::Path;
use test_log::test;

const KEYS: usize = 20;

fn key(i: usize) -> String {
    format!("corruption-key-{i:04}")
}

fn value(i: usize) -> Vec<u8> {
    format!("value-{i}-").repeat(100).into_bytes()
}

fn open(path: &Path, blob: bool) -> lsm_tree::Result<AnyTree> {
    let mut opts = KvSeparationOptions::default().separation_threshold(1);

    #[cfg(feature = "lz4")]
    {
        opts = opts.compression(lsm_tree::CompressionType::Lz4);
    }

    Config::new(
        path,
        SequenceNumberCounter::default(),
        SequenceNumberCounter::default(),
    )
    .with_kv_separation(blob.then_some(opts))
    .open()
}

/// Writes KEYS keys in two flushes, so there are several tables and versions
fn create(path: &Path, blob: bool) -> lsm_tree::Result<()> {
    let tree = open(path, blob)?;
    for i in 0..KEYS {
        tree.insert(key(i), value(i), i as SeqNo);
        if i == KEYS / 2 {
            tree.flush_active_memtable(0)?;
        }
    }
    tree.flush_active_memtable(0)?;
    Ok(())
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

fn flip_bit(path: &Path, offset: usize, bit: u8) -> std::io::Result<()> {
    let mut bytes = std::fs::read(path)?;
    bytes[offset] ^= 1 << bit;
    std::fs::write(path, bytes)
}

/// Every read returns either the right data or an error
fn check_no_wrong_data(path: &Path, blob: bool, what: &str) {
    let tree = match open(path, blob) {
        Ok(tree) => tree,
        Err(_) => return,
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

fn find(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    haystack
        .windows(needle.len())
        .enumerate()
        .filter(|(_, w)| *w == needle)
        .map(|(i, _)| i)
        .collect()
}

/// The blob header stores the uncompressed value length, which is not covered
/// by the blob checksum
#[test]
fn corruption_blob_value_length() -> lsm_tree::Result<()> {
    let source = tempfile::tempdir()?;
    create(source.path(), true)?;

    let blob_files = std::fs::read_dir(source.path().join("blobs"))?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<Result<Vec<_>, _>>()?;
    assert!(!blob_files.is_empty());

    let mut checked = 0;

    for blob_file in blob_files {
        let bytes = std::fs::read(source.path().join("blobs").join(&blob_file))?;

        for i in 0..KEYS {
            // [..., real_val_len: u32, on_disk_val_len: u32, key, value]
            for key_pos in find(&bytes, key(i).as_bytes()) {
                let Some(len_pos) = key_pos.checked_sub(8) else {
                    continue;
                };

                for offset in len_pos..len_pos + 8 {
                    for bit in [0, 1, 4, 7] {
                        let dir = tempfile::tempdir()?;
                        copy_dir(source.path(), dir.path())?;
                        flip_bit(&dir.path().join("blobs").join(&blob_file), offset, bit)?;
                        check_no_wrong_data(
                            dir.path(),
                            true,
                            &format!("blobs/{blob_file:?} @ {offset} bit {bit}"),
                        );
                        checked += 1;
                    }
                }
            }
        }
    }

    assert!(checked >= KEYS * 8 * 4, "too few blob headers found");

    Ok(())
}

/// The version file is covered by a checksum in "current"
#[test]
fn corruption_version_file() -> lsm_tree::Result<()> {
    for blob in [false, true] {
        let source = tempfile::tempdir()?;
        create(source.path(), blob)?;

        let current = std::fs::read(source.path().join("current"))?;
        let version_id = u64::from_le_bytes(current[..8].try_into().expect("8 bytes"));
        let version_file = format!("v{version_id}");
        let len = std::fs::read(source.path().join(&version_file))?.len();

        for offset in 0..len {
            let dir = tempfile::tempdir()?;
            copy_dir(source.path(), dir.path())?;
            flip_bit(&dir.path().join(&version_file), offset, (offset % 8) as u8)?;

            assert!(
                open(dir.path(), blob).is_err(),
                "corrupted {version_file} @ {offset} was accepted",
            );
        }

        // Corrupting the stored checksum (or its type) is detected as well
        for offset in 8..current.len() {
            let dir = tempfile::tempdir()?;
            copy_dir(source.path(), dir.path())?;
            flip_bit(&dir.path().join("current"), offset, 3)?;

            assert!(
                open(dir.path(), blob).is_err(),
                "corrupted current @ {offset} was accepted",
            );
        }

        // Sanity check: the untouched tree opens fine
        let dir = tempfile::tempdir()?;
        copy_dir(source.path(), dir.path())?;
        check_no_wrong_data(dir.path(), blob, "untouched");
        assert!(open(dir.path(), blob).is_ok());
    }

    Ok(())
}
