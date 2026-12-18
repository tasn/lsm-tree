//! Snapshot isolation under concurrency.
//!
//! Writer threads commit batches that set *every* key to the same value (or
//! delete every key) at a single seqno. A maintenance thread keeps flushing,
//! compacting and pruning old versions. Reader threads take snapshots and
//! check that:
//!
//! - a snapshot is atomic: all keys have the same batch value, or none exist
//!   (point reads, forward and reverse scans must agree)
//! - a snapshot is repeatable: reading it again later (after flushes and
//!   compactions ran) gives the same result
//!
//! The embedder protocol is followed: rotations are serialized with writes,
//! and snapshots are registered before maintenance computes its GC watermark.
//!
//! Writers are paced so that maintenance and reads interleave with them, and
//! the test runs until at least `CONCURRENCY_ROUNDS` maintenance rounds
//! (default 30) and 10x as many snapshot reads happened.

use lsm_tree::{
    compaction::{Leveled, Major},
    config::BlockSizePolicy,
    AbstractTree, AnyTree, Config, KvSeparationOptions, MemorySuperVersionSetProvider, SeqNo,
    SequenceNumberCounter,
};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use test_log::test;

const KEY_COUNT: usize = 32;
const WRITERS: usize = 2;
const READERS: usize = 3;

fn key(i: usize) -> String {
    format!("key{i:03}")
}

fn min_rounds() -> u64 {
    std::env::var("CONCURRENCY_ROUNDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30)
}

const BATCHES_PER_WRITER: u64 = 2_000;

/// Live snapshots (seqno -> count)
#[derive(Default)]
struct SnapshotTracker(Mutex<BTreeMap<SeqNo, usize>>);

struct Shared {
    tree: AnyTree,
    provider: Arc<MemorySuperVersionSetProvider>,
    seqno: SequenceNumberCounter,
    visible: SequenceNumberCounter,
    /// Serializes write batches with memtable rotations
    write_lock: Mutex<()>,
    snapshots: SnapshotTracker,
    done: AtomicBool,
    rounds: AtomicU64,
    reads: AtomicU64,
}

impl Shared {
    fn open_snapshot(&self) -> SeqNo {
        let mut snapshots = self.snapshots.0.lock().unwrap();
        let seqno = self.visible.get();
        *snapshots.entry(seqno).or_default() += 1;
        seqno
    }

    fn close_snapshot(&self, seqno: SeqNo) {
        let mut snapshots = self.snapshots.0.lock().unwrap();
        let count = snapshots.get_mut(&seqno).expect("snapshot should be open");
        *count -= 1;
        if *count == 0 {
            snapshots.remove(&seqno);
        }
    }

    /// Highest seqno that no open (or future) snapshot reads
    fn gc_watermark(&self) -> SeqNo {
        let snapshots = self.snapshots.0.lock().unwrap();
        let oldest = snapshots.keys().next().copied().unwrap_or(SeqNo::MAX);
        oldest.min(self.visible.get()).saturating_sub(1)
    }

    fn write_batch(&self, batch_id: u64, big: bool) {
        let _lock = self.write_lock.lock().unwrap();
        let seqno = self.seqno.next();
        if batch_id % 7 == 0 {
            for i in 0..KEY_COUNT {
                self.tree.remove(key(i), seqno);
            }
        } else {
            let value = if big {
                format!("{batch_id}:{}", "x".repeat(200))
            } else {
                batch_id.to_string()
            };
            for i in 0..KEY_COUNT {
                self.tree.insert(key(i), value.as_str(), seqno);
            }
        }
        self.visible.fetch_max(seqno + 1);
    }

    fn maintenance_round(&self, round: u64) -> lsm_tree::Result<()> {
        {
            let _lock = self.write_lock.lock().unwrap();
            self.provider.rotate_active_memtable(&self.tree);
        }
        if let Some(result) = self.tree.flush(self.gc_watermark())? {
            self.provider.register_flush(result, self.seqno.next());
        }

        let strategy: Arc<dyn lsm_tree::compaction::CompactionStrategy> = if round % 5 == 4 {
            Arc::new(Major::new(4_096))
        } else {
            Arc::new(
                Leveled::default()
                    .with_l0_threshold(2)
                    .with_table_target_size(4_096),
            )
        };
        self.provider
            .compact(&self.tree, strategy, self.seqno.next(), self.gc_watermark())?;
        self.provider.prune(self.gc_watermark());
        Ok(())
    }
}

/// Reads a snapshot; returns the batch value all keys agree on (or `None`
/// if no key exists), panicking if the snapshot is torn
fn read_snapshot(tree: &AnyTree, seqno: SeqNo) -> lsm_tree::Result<Option<String>> {
    use lsm_tree::Guard;

    let mut gets = vec![];
    for i in 0..KEY_COUNT {
        gets.push(
            tree.get(key(i), seqno)?
                .map(|v| String::from_utf8(v.to_vec()).expect("utf8")),
        );
    }
    let first = gets[0].clone();
    assert!(
        gets.iter().all(|v| *v == first),
        "torn snapshot @ {seqno} (point reads): {gets:?}",
    );

    let scan: Vec<(String, String)> = tree
        .iter(seqno, None)
        .map(|g| {
            let (k, v) = g.into_inner()?;
            Ok((
                String::from_utf8(k.to_vec()).expect("utf8"),
                String::from_utf8(v.to_vec()).expect("utf8"),
            ))
        })
        .collect::<lsm_tree::Result<_>>()?;
    let expected: Vec<(String, String)> = match &first {
        Some(v) => (0..KEY_COUNT).map(|i| (key(i), v.clone())).collect(),
        None => vec![],
    };
    assert_eq!(
        expected, scan,
        "torn snapshot @ {seqno} (scan vs point reads)"
    );

    let rev_count = tree.iter(seqno, None).rev().count();
    assert_eq!(
        expected.len(),
        rev_count,
        "torn snapshot @ {seqno} (reverse scan)"
    );

    Ok(first)
}

fn run(blob: bool) -> lsm_tree::Result<()> {
    let dir = tempfile::tempdir()?;
    let provider = Arc::new(MemorySuperVersionSetProvider::default());
    let tree = Config::new(&dir, provider.clone())
        .data_block_size_policy(BlockSizePolicy::all(512))
        .with_kv_separation(blob.then(|| {
            KvSeparationOptions::default()
                .separation_threshold(64)
                .file_target_size(8_192)
                .staleness_threshold(0.1)
                .age_cutoff(1.0)
        }))
        .open()?;

    let shared = Arc::new(Shared {
        tree,
        provider,
        seqno: SequenceNumberCounter::default(),
        visible: SequenceNumberCounter::default(),
        write_lock: Mutex::default(),
        snapshots: SnapshotTracker::default(),
        done: AtomicBool::new(false),
        rounds: AtomicU64::new(0),
        reads: AtomicU64::new(0),
    });

    std::thread::scope(|s| -> lsm_tree::Result<()> {
        let writers: Vec<_> = (0..WRITERS)
            .map(|w| {
                let shared = &shared;
                s.spawn(move || {
                    for b in 0..BATCHES_PER_WRITER {
                        let batch_id = b * WRITERS as u64 + w as u64;
                        shared.write_batch(batch_id, blob && b % 2 == 0);

                        // Pace writers, so maintenance and reads interleave
                        if b % 8 == 0 {
                            std::thread::sleep(std::time::Duration::from_micros(500));
                        }
                    }
                })
            })
            .collect();

        let maintenance = {
            let shared = &shared;
            s.spawn(move || -> lsm_tree::Result<u64> {
                let mut rounds = 0;
                while !shared.done.load(Ordering::Acquire) {
                    shared.maintenance_round(rounds)?;
                    rounds += 1;
                    shared.rounds.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
                Ok(rounds)
            })
        };

        let readers: Vec<_> = (0..READERS)
            .map(|_| {
                let shared = &shared;
                s.spawn(move || -> lsm_tree::Result<u64> {
                    let mut reads = 0;
                    let mut held: Vec<(SeqNo, Option<String>)> = vec![];
                    while !shared.done.load(Ordering::Acquire) {
                        let seqno = shared.open_snapshot();
                        let value = read_snapshot(&shared.tree, seqno)?;
                        held.push((seqno, value));
                        reads += 1;
                        shared.reads.fetch_add(1, Ordering::Relaxed);

                        // Hold a few snapshots for a while, then check they
                        // still read the same (repeatable reads)
                        if held.len() > 4 {
                            let (seqno, value) = held.remove(0);
                            assert_eq!(
                                value,
                                read_snapshot(&shared.tree, seqno)?,
                                "snapshot @ {seqno} is not repeatable",
                            );
                            shared.close_snapshot(seqno);
                        }
                    }
                    for (seqno, value) in held {
                        assert_eq!(value, read_snapshot(&shared.tree, seqno)?);
                        shared.close_snapshot(seqno);
                    }
                    Ok(reads)
                })
            })
            .collect();

        for w in writers {
            w.join().expect("writer panicked");
        }

        // Keep maintenance and readers going until they did enough work (or
        // one of them stopped early, i.e. failed)
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while (shared.rounds.load(Ordering::Relaxed) < min_rounds()
            || shared.reads.load(Ordering::Relaxed) < 10 * min_rounds())
            && std::time::Instant::now() < deadline
            && !maintenance.is_finished()
            && !readers.iter().any(|r| r.is_finished())
        {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        shared.done.store(true, Ordering::Release);

        let rounds = maintenance.join().expect("maintenance panicked")?;
        let reads: u64 = readers
            .into_iter()
            .map(|r| r.join().expect("reader panicked"))
            .sum::<lsm_tree::Result<u64>>()?;
        assert!(
            rounds >= min_rounds() && reads >= 10 * min_rounds(),
            "should have done enough work: {rounds} rounds, {reads} reads",
        );
        log::info!("{rounds} maintenance rounds, {reads} snapshot reads");
        Ok(())
    })?;

    // Final state must be consistent as well (writers interleave, so which
    // batch committed last is not known)
    read_snapshot(&shared.tree, SeqNo::MAX)?;
    assert!(shared.snapshots.0.lock().unwrap().is_empty());

    Ok(())
}

#[test]
fn concurrency_snapshot_isolation() -> lsm_tree::Result<()> {
    run(false)
}

#[test]
fn concurrency_snapshot_isolation_blob_tree() -> lsm_tree::Result<()> {
    run(true)
}
