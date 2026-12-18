//! Corruption tests: single bit flips and truncations of every table and
//! blob file, and of encoded version edits.
//!
//! Recovering, scanning and reading a corrupted tree may fail, but must never
//! panic, and must never silently return wrong data.

mod common;

use common::{flush_all, recover, tree_path, View};
use lsm_tree::{
    coding::{Decode, Encode},
    compaction::Major,
    AbstractTree, AnyTree, IoSuperVersionSetProvider, RawVersionData, SeqNo, SequenceNumberCounter,
    VersionEdit, VersionEditPersister,
};
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::Arc,
};
use test_log::test;

#[derive(Default)]
struct MemPersister(Vec<Vec<u8>>);

impl VersionEditPersister for MemPersister {
    type Error = lsm_tree::Error;

    fn persist(&mut self, edit: &VersionEdit) -> lsm_tree::Result<()> {
        self.0.push(edit.encode_into_vec());
        Ok(())
    }
}

fn replay(edits: &[Vec<u8>]) -> lsm_tree::Result<RawVersionData> {
    let mut raw = RawVersionData::default();
    for bytes in edits {
        raw.apply(&VersionEdit::decode_from(&mut bytes.as_slice())?);
    }
    Ok(raw)
}

/// Builds a tree with a few tables (and blob files) on disk
fn build(dir: &Path, blob: bool) -> lsm_tree::Result<(View, Vec<Vec<u8>>)> {
    let provider = Arc::new(IoSuperVersionSetProvider::new());
    let tree = common::open_tree(dir, blob, provider.clone())?;
    let seqno = SequenceNumberCounter::default();
    let mut persister = MemPersister::default();
    let mut expected = View::new();

    for batch in 0..3 {
        for i in 0..40 {
            let key = format!("k{:03}", (i * 7 + batch * 13) % 100);
            let value = if i % 4 == 0 {
                format!("{key}@{batch}:{}", "v".repeat(150))
            } else {
                format!("{key}@{batch}")
            };
            tree.insert(key.as_str(), value.as_str(), seqno.next());
            expected.insert(key, value);
        }
        let removed = format!("k{:03}", batch * 13 % 100);
        tree.remove(removed.as_str(), seqno.next());
        expected.remove(&removed);

        flush_all(&provider, &mut persister, &tree, &seqno)?;
    }
    provider.compact(
        &mut persister,
        &tree,
        Arc::new(Major::new(512)),
        seqno.next(),
        seqno.get() - 1,
    )?;
    provider.prune(seqno.get() - 1);

    assert_eq!(expected, common::scan(&tree)?);
    Ok((expected, persister.0))
}

fn data_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = vec![];
    for folder in ["tables", "blobs"] {
        let folder = tree_path(dir).join(folder);
        for entry in std::fs::read_dir(folder)? {
            files.push(entry?.path());
        }
    }
    files.sort();
    Ok(files)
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

/// Offsets to flip a bit at: every byte of the header and of the trailer
/// (where metadata, index and filter pointers live), plus a spread in between
fn flip_offsets(bytes: &[u8]) -> Vec<usize> {
    let len = bytes.len();
    let mut offsets: Vec<usize> = (0..len.min(32)).collect();
    offsets.extend(len.saturating_sub(160)..len);
    offsets.extend((0..64).map(|i| i * len / 64));
    offsets.sort_unstable();
    offsets.dedup();

    // KNOWN ISSUE (sfa 1.0.0): the archive's table of contents reader
    // preallocates `Vec::with_capacity(entry_count)` before verifying the ToC
    // checksum, so a corrupted entry count can request tens of GiB and abort
    // the process. Skip that field until it is fixed upstream.
    if let Some(pos) = bytes.windows(4).rposition(|w| w == b"TOC!") {
        let count = (pos + 4)..(pos + 8);
        offsets.retain(|o| !count.contains(o));
    }

    offsets
}

fn truncate_lengths(len: usize) -> Vec<usize> {
    let mut lengths = vec![0, 1, len / 4, len / 2, len * 3 / 4];
    lengths.extend((1..80).step_by(3).map(|k| len.saturating_sub(k)));
    lengths.retain(|&l| l < len);
    lengths.sort_unstable();
    lengths.dedup();
    lengths
}

/// Recovers and reads everything; errors are fine, wrong data is not
fn check_tree(dir: &Path, blob: bool, raw: &RawVersionData, expected: &View) -> Result<(), String> {
    let (tree, _provider): (AnyTree, _) = match recover(dir, blob, raw) {
        Ok(t) => t,
        Err(_) => return Ok(()),
    };

    match common::scan(&tree) {
        Ok(view) if view != *expected => return Err("scan returned wrong data".into()),
        _ => {}
    }

    for i in 0..100 {
        let key = format!("k{i:03}");
        match tree.get(&key, SeqNo::MAX) {
            Ok(got) => {
                let got = got.map(|v| String::from_utf8_lossy(&v).to_string());
                if got.as_ref() != expected.get(&key) {
                    return Err(format!("get({key}) returned wrong data: {got:?}"));
                }
            }
            Err(_) => {}
        }
    }

    // Reverse scans take different code paths (e.g. index seeks)
    let rev: lsm_tree::Result<Vec<_>> = tree
        .iter(SeqNo::MAX, None)
        .rev()
        .map(|g| {
            use lsm_tree::Guard;
            g.key()
        })
        .collect();
    if let Ok(rev) = rev {
        let expected_keys: Vec<_> = expected
            .keys()
            .rev()
            .map(|k| k.as_bytes().to_vec())
            .collect();
        let rev: Vec<_> = rev.iter().map(|k| k.to_vec()).collect();
        if rev != expected_keys {
            return Err("reverse scan returned wrong keys".into());
        }
    }

    Ok(())
}

fn corruption(blob: bool) -> lsm_tree::Result<()> {
    let pristine = tempfile::tempdir()?;
    let (expected, edits) = build(pristine.path(), blob)?;
    let raw = replay(&edits)?;

    let files = data_files(pristine.path())?;
    assert!(
        files.len() >= 2,
        "should have created some files: {files:?}"
    );

    let mut failures = vec![];
    let mut cases = 0;

    for file in &files {
        let relative = file
            .strip_prefix(pristine.path())
            .expect("prefix")
            .to_owned();
        let original = std::fs::read(file)?;

        let mut variants: Vec<(String, Vec<u8>)> = vec![];
        for offset in flip_offsets(&original) {
            for bit in [0u8, 7] {
                let mut bytes = original.clone();
                bytes[offset] ^= 1 << bit;
                variants.push((format!("flip bit {bit} at {offset}"), bytes));
            }
        }
        for len in truncate_lengths(original.len()) {
            variants.push((format!("truncate to {len}"), original[..len].to_vec()));
        }
        variants.push(("delete".into(), vec![]));

        for (what, bytes) in variants {
            cases += 1;
            let dir = tempfile::tempdir()?;
            copy_dir(pristine.path(), dir.path())?;
            let target = dir.path().join(&relative);
            if what == "delete" {
                std::fs::remove_file(&target)?;
            } else {
                std::fs::write(&target, &bytes)?;
            }

            let what = format!("{} ({} bytes): {what}", relative.display(), original.len());
            match catch_unwind(AssertUnwindSafe(|| {
                check_tree(dir.path(), blob, &raw, &expected)
            })) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => failures.push(format!("{what}: {e}")),
                Err(_) => failures.push(format!("{what}: panicked")),
            }
        }
    }

    assert!(
        failures.is_empty(),
        "{} of {cases} corruptions misbehaved:\n{}",
        failures.len(),
        failures.join("\n"),
    );

    Ok(())
}

#[test]
fn corruption_standard_tree() -> lsm_tree::Result<()> {
    corruption(false)
}

#[test]
fn corruption_blob_tree() -> lsm_tree::Result<()> {
    corruption(true)
}

/// Decoding corrupted version edits must fail (or succeed), never panic
#[test]
fn corruption_version_edit_decoding() -> lsm_tree::Result<()> {
    let pristine = tempfile::tempdir()?;
    let (_, edits) = build(pristine.path(), true)?;

    let mut failures = vec![];
    for (idx, edit) in edits.iter().enumerate() {
        let mut variants = vec![];
        for offset in 0..edit.len() {
            for bit in 0..8 {
                let mut bytes = edit.clone();
                bytes[offset] ^= 1 << bit;
                variants.push((format!("flip bit {bit} at {offset}"), bytes));
            }
        }
        for len in 0..edit.len() {
            variants.push((format!("truncate to {len}"), edit[..len].to_vec()));
        }

        for (what, bytes) in variants {
            let result =
                catch_unwind(|| VersionEdit::decode_from(&mut bytes.as_slice()).map(|_| ()));
            if result.is_err() {
                failures.push(format!(
                    "edit #{idx} ({} bytes): {what}: panicked",
                    edit.len()
                ));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "{} corruptions panicked:\n{}",
        failures.len(),
        failures.join("\n"),
    );
    Ok(())
}
