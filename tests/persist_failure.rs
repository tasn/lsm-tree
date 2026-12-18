//! Fault injection: version edit persistence failing.
//!
//! The K-th call to the persister fails, for every K of a random workload:
//!
//! - **Clean failure** (nothing was written): the operation must return an
//!   error, the live tree must look as if the operation never happened, and
//!   the tree must keep working. At the end, everything is flushed, and
//!   recovering from the persisted edits must give the same contents.
//!
//! - **Ambiguous failure** (the edit was written, but an error is returned,
//!   e.g. fsync failed afterwards): the embedder gives up and shuts down
//!   cleanly (destructors and error paths run, unlike a crash). Recovery must
//!   then produce one of the states the operation allows, and nothing the
//!   persisted edits reference may have been deleted.
//!
//! `PERSIST_FAILURE_SEEDS` sets the number of seeds per tree type.

mod common;

use common::{flush_all, recover, scan, StepKind, View, Workload};
use lsm_tree::{
    coding::{Decode, Encode},
    compaction::Major,
    AbstractTree, RawVersionData, SequenceNumberCounter, VersionEdit, VersionEditPersister,
};
use rand::{rngs::StdRng, SeedableRng};
use std::{path::Path, sync::Arc};
use test_log::test;

const OP_COUNT: usize = 60;

#[derive(Default)]
struct FaultyPersister {
    edits: Vec<Vec<u8>>,
    count: usize,
    fail_at: Option<usize>,
    ambiguous: bool,
}

impl VersionEditPersister for FaultyPersister {
    type Error = lsm_tree::Error;

    fn persist(&mut self, edit: &VersionEdit) -> lsm_tree::Result<()> {
        self.count += 1;
        if self.fail_at == Some(self.count) {
            if self.ambiguous {
                self.edits.push(edit.encode_into_vec());
            }
            return Err(std::io::Error::other("injected persist failure").into());
        }
        self.edits.push(edit.encode_into_vec());
        Ok(())
    }
}

impl FaultyPersister {
    fn replay(&self) -> lsm_tree::Result<RawVersionData> {
        let mut raw = RawVersionData::default();
        for bytes in &self.edits {
            raw.apply(&VersionEdit::decode_from(&mut bytes.as_slice())?);
        }
        Ok(raw)
    }
}

fn seeds() -> u64 {
    std::env::var("PERSIST_FAILURE_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4)
}

/// Runs the workload without failures, returning how many edits it persists
fn dry_run(seed: u64, blob: bool) -> lsm_tree::Result<usize> {
    let dir = tempfile::tempdir()?;
    let mut workload = Workload::new(dir.path(), blob, FaultyPersister::default())?;
    let mut rng = StdRng::seed_from_u64(seed);
    for _ in 0..OP_COUNT {
        workload.step(&mut rng, |_| Ok(())).1?;
    }
    Ok(workload.persister.count)
}

/// Flushes and compacts everything, then recovers from the persisted edits
fn flush_and_recover(
    dir: &Path,
    blob: bool,
    mut workload: Workload<FaultyPersister>,
    what: &str,
) -> lsm_tree::Result<()> {
    let expected = workload.model.live_view();
    let seqno = &workload.seqno;

    flush_all(
        &workload.provider,
        &mut workload.persister,
        &workload.tree,
        seqno,
    )
    .unwrap_or_else(|e| panic!("{what}: final flush failed: {e:?}"));
    workload
        .provider
        .compact(
            &mut workload.persister,
            &workload.tree,
            Arc::new(Major::new(1_024)),
            seqno.next(),
            seqno.get() - 1,
        )
        .unwrap_or_else(|e| panic!("{what}: final compaction failed: {e:?}"));
    assert_eq!(expected, scan(&workload.tree)?, "{what}: after final flush");

    let raw = workload.persister.replay()?;
    drop(workload);

    let (tree, _provider) =
        recover(dir, blob, &raw).unwrap_or_else(|e| panic!("{what}: recovery failed: {e:?}"));
    assert_eq!(expected, scan(&tree)?, "{what}: after recovery");

    Ok(())
}

fn clean_failures(blob: bool) -> lsm_tree::Result<()> {
    for seed in 0..seeds() {
        for fail_at in 1..=dry_run(seed, blob)? {
            let what = format!("seed {seed}, clean failure of edit #{fail_at}");
            let dir = tempfile::tempdir()?;
            let persister = FaultyPersister {
                fail_at: Some(fail_at),
                ..Default::default()
            };
            let mut workload = Workload::new(dir.path(), blob, persister)?;
            let mut rng = StdRng::seed_from_u64(seed);
            let mut failed = false;

            for op in 0..OP_COUNT {
                let (kind, result) = workload.step(&mut rng, |_| Ok(()));
                if let Err(e) = result {
                    assert!(
                        !failed
                            && kind == StepKind::Persisting
                            && workload.persister.count == fail_at,
                        "{what}: unexpected error in op #{op}: {e:?}",
                    );
                    failed = true;
                }

                // A failed operation must not have changed anything visible
                assert_eq!(
                    workload.model.live_view(),
                    scan(&workload.tree)?,
                    "{what}: live contents after op #{op}",
                );
            }
            assert!(failed, "{what}: injected failure was never hit");

            flush_and_recover(dir.path(), blob, workload, &what)?;
        }
    }
    Ok(())
}

fn ambiguous_failures(blob: bool) -> lsm_tree::Result<()> {
    for seed in 0..seeds() {
        for fail_at in 1..=dry_run(seed, blob)? {
            let what = format!("seed {seed}, ambiguous failure of edit #{fail_at}");
            let dir = tempfile::tempdir()?;
            let persister = FaultyPersister {
                fail_at: Some(fail_at),
                ambiguous: true,
                ..Default::default()
            };
            let mut workload = Workload::new(dir.path(), blob, persister)?;
            let mut rng = StdRng::seed_from_u64(seed);
            let mut allowed: Vec<View> = vec![];

            let mut failed = false;
            for _ in 0..OP_COUNT {
                let (_, result) = workload.step(&mut rng, |states| {
                    allowed = states.to_vec();
                    Ok(())
                });
                if result.is_err() {
                    failed = true;
                    break;
                }
            }
            assert!(failed, "{what}: injected failure was never hit");

            // The embedder gives up and shuts down cleanly
            let raw = workload.persister.replay()?;
            drop(workload);

            let (tree, provider) = recover(dir.path(), blob, &raw)
                .unwrap_or_else(|e| panic!("{what}: recovery failed: {e:?}"));
            let recovered = scan(&tree).unwrap_or_else(|e| panic!("{what}: scan failed: {e:?}"));
            assert!(
                allowed.contains(&recovered),
                "{what}: recovered state is not allowed\nrecovered: {recovered:#?}\nallowed: {allowed:#?}",
            );

            // And the recovered tree keeps working
            let seqno = SequenceNumberCounter::new(1 << 40);
            let mut persister = FaultyPersister::default();
            tree.insert("after", "failure", seqno.next());
            flush_all(&provider, &mut persister, &tree, &seqno)
                .unwrap_or_else(|e| panic!("{what}: flush after recovery failed: {e:?}"));
            provider
                .compact(
                    &mut persister,
                    &tree,
                    Arc::new(Major::new(1_024)),
                    seqno.next(),
                    seqno.get() - 1,
                )
                .unwrap_or_else(|e| panic!("{what}: compaction after recovery failed: {e:?}"));
        }
    }
    Ok(())
}

#[test]
fn persist_failure_clean_standard_tree() -> lsm_tree::Result<()> {
    clean_failures(false)
}

#[test]
fn persist_failure_clean_blob_tree() -> lsm_tree::Result<()> {
    clean_failures(true)
}

#[test]
fn persist_failure_ambiguous_standard_tree() -> lsm_tree::Result<()> {
    ambiguous_failures(false)
}

#[test]
fn persist_failure_ambiguous_blob_tree() -> lsm_tree::Result<()> {
    ambiguous_failures(true)
}
