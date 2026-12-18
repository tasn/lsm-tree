//! Real I/O errors while writing tables/blob files: the tables (or blobs)
//! folder is made read-only, so creating files fails with an OS error.
//!
//! Flushes, compactions and ingestions must fail cleanly: nothing visible may
//! change, nothing may be persisted, and once the folder is writable again,
//! everything must work and recover.

#![cfg(unix)]

mod common;

use common::{flush_all, recover, scan, tree_path, Workload};
use lsm_tree::{
    coding::{Decode, Encode},
    compaction::Major,
    AbstractTree, RawVersionData, VersionEdit, VersionEditPersister,
};
use rand::{rngs::StdRng, SeedableRng};
use std::{os::unix::fs::PermissionsExt, path::Path, sync::Arc};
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

impl MemPersister {
    fn replay(&self) -> lsm_tree::Result<RawVersionData> {
        let mut raw = RawVersionData::default();
        for bytes in &self.0 {
            raw.apply(&VersionEdit::decode_from(&mut bytes.as_slice())?);
        }
        Ok(raw)
    }
}

fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// Returns `false` if permissions are not enforced (e.g. running as root)
fn readonly_is_enforced(folder: &Path) -> std::io::Result<bool> {
    let probe = folder.join("probe");
    let enforced = std::fs::write(&probe, b"").is_err();
    let _ = std::fs::remove_file(probe);
    Ok(enforced)
}

fn run(blob: bool, folder_name: &str) -> lsm_tree::Result<()> {
    let dir = tempfile::tempdir()?;
    let folder = tree_path(dir.path()).join(folder_name);
    let mut workload = Workload::new(dir.path(), blob, MemPersister::default())?;
    let mut rng = StdRng::seed_from_u64(7);

    // Build up some tables (and blob files)
    for _ in 0..200 {
        workload.step(&mut rng, |_| Ok(())).1?;
    }
    for i in 0..50 {
        let seqno = workload.seqno.next();
        workload
            .tree
            .insert(format!("big{i:02}"), "z".repeat(300), seqno);
    }
    let expected = {
        let mut v = workload.model.live_view();
        for i in 0..50 {
            v.insert(format!("big{i:02}"), "z".repeat(300));
        }
        v
    };
    let edits_before = workload.persister.0.len();

    set_mode(&folder, 0o555)?;
    if !readonly_is_enforced(&folder)? {
        set_mode(&folder, 0o755)?;
        eprintln!("permissions are not enforced (running as root?), skipping");
        return Ok(());
    }

    let seqno = &workload.seqno;
    let flush = flush_all(
        &workload.provider,
        &mut workload.persister,
        &workload.tree,
        seqno,
    );
    let compact = workload.provider.compact(
        &mut workload.persister,
        &workload.tree,
        Arc::new(Major::new(1_024)),
        seqno.next(),
        seqno.get() - 1,
    );
    let ingest = (|| {
        let mut ingestion = workload.tree.ingestion()?;
        ingestion.write("zz-ingested", "z".repeat(300))?;
        let (provider, tree) = (&workload.provider, &workload.tree);
        let persister = &mut workload.persister;
        if let Some((result, ingestion_seqno)) = ingestion.finish(
            || flush_all(provider, persister, tree, seqno),
            || seqno.next(),
        )? {
            provider.register_flush(persister, result, ingestion_seqno)?;
        }
        Ok::<_, lsm_tree::Error>(())
    })();

    set_mode(&folder, 0o755)?;

    assert!(flush.is_err(), "flush should fail: {flush:?}");
    assert!(ingest.is_err(), "ingestion should fail: {ingest:?}");

    // NOTE: Compaction may legitimately succeed (e.g. the blobs folder is
    // read-only, but no blob needs to be rewritten). Only operations that
    // succeeded may have persisted an edit.
    let new_edits = workload.persister.0.len() - edits_before;
    assert_eq!(
        usize::from(compact.is_ok()),
        new_edits,
        "failed operations must not persist edits (compaction: {compact:?})",
    );

    // Nothing visible changed
    assert_eq!(expected, scan(&workload.tree)?);

    // Works again once the folder is writable
    flush_all(
        &workload.provider,
        &mut workload.persister,
        &workload.tree,
        &workload.seqno,
    )?;
    workload.provider.compact(
        &mut workload.persister,
        &workload.tree,
        Arc::new(Major::new(1_024)),
        workload.seqno.next(),
        workload.seqno.get() - 1,
    )?;
    assert_eq!(expected, scan(&workload.tree)?);

    let raw = workload.persister.replay()?;
    drop(workload);
    let (tree, _provider) = recover(dir.path(), blob, &raw)?;
    assert_eq!(expected, scan(&tree)?);

    Ok(())
}

#[test]
fn io_error_readonly_tables_folder() -> lsm_tree::Result<()> {
    run(false, "tables")
}

#[test]
fn io_error_readonly_tables_folder_blob_tree() -> lsm_tree::Result<()> {
    run(true, "tables")
}

#[test]
fn io_error_readonly_blobs_folder() -> lsm_tree::Result<()> {
    run(true, "blobs")
}
