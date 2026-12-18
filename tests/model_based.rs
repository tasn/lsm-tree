//! Model-based (differential) testing.
//!
//! Random sequences of operations are applied both to a real tree and to a
//! trivially-correct in-memory model (a multi-version `BTreeMap`). After every
//! operation, the tree is checked against the model: point reads, full scans
//! in both directions, range scans and prefix scans, at the current seqno and
//! at every live snapshot.
//!
//! Version edits are persisted in their encoded form, and "reopen" replays
//! them into a fresh tree, so recovery (and the edit codec) is covered too.
//!
//! On failure, proptest shrinks the operation sequence to a minimal repro and
//! records it in `tests/model_based.proptest-regressions`. Repros found this
//! way should also get a dedicated regression test.
//!
//! The number of cases can be tuned with `PROPTEST_CASES`.

use lsm_tree::{
    coding::{Decode, Encode},
    compaction::{CompactionStrategy, Leveled, Major},
    config::{
        BlockSizePolicy, BloomConstructionPolicy, CompressionPolicy, FilterPolicy,
        FilterPolicyEntry, HashRatioPolicy, PinningPolicy, RestartIntervalPolicy,
    },
    AbstractTree, AnyTree, CompressionType, Config, IoSuperVersionSetProvider, KvSeparationOptions,
    RawVersionData, SeqNo, SequenceNumberCounter, UserKey, UserValue, VersionEdit,
    VersionEditPersister,
};
use proptest::prelude::*;
use std::{
    collections::BTreeMap,
    ops::Bound,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Size of the key space; small enough that keys collide often
const KEY_COUNT: u8 = 48;

/// Keys share prefixes of different lengths to exercise prefix truncation in
/// blocks and prefix scans.
const KEY_PREFIXES: [&str; 4] = ["a", "ab", "abc", "b"];

/// Prefixes used for prefix scans (including ones that match nothing)
const SCAN_PREFIXES: [&str; 6] = ["a", "ab", "abc", "b", "abd", "z"];

fn key(id: u8) -> Vec<u8> {
    format!(
        "{}{:02}",
        KEY_PREFIXES[usize::from(id) % KEY_PREFIXES.len()],
        id
    )
    .into_bytes()
}

/// Every value is unique (it encodes its key and seqno), so reading a stale or
/// wrong version can never accidentally compare equal.
fn value(key_id: u8, seqno: SeqNo, len: u16) -> Vec<u8> {
    let mut v = format!("{key_id}@{seqno}:").into_bytes();
    let filler = b'a' + (seqno % 26) as u8;
    while v.len() < usize::from(len) {
        v.push(filler);
    }
    v
}

#[derive(Clone, Debug)]
enum Op {
    Insert {
        key: u8,
        len: u16,
    },
    Remove {
        key: u8,
    },
    /// Weak (single) delete; only applied when its semantics are well-defined
    /// (see `Model::can_weak_delete`), otherwise turned into a normal remove.
    RemoveWeak {
        key: u8,
    },
    /// Seal the active memtable without flushing it
    Rotate,
    /// `flush_active_memtable`: a no-op if the active memtable is empty, even
    /// if there are sealed memtables
    FlushActive,
    /// Rotate, then flush all sealed memtables
    FlushAll,
    CompactLeveled,
    MajorCompact,
    /// Bulk ingestion; keys are sorted and deduplicated before use
    Ingest {
        items: Vec<(u8, Option<u16>)>,
    },
    TakeSnapshot,
    ReleaseSnapshot {
        idx: usize,
    },
    /// Drop super versions no live snapshot can read anymore
    Prune,
    Reopen,
    Clear,
    CheckRange {
        lo: Bound<u8>,
        hi: Bound<u8>,
    },
}

fn value_len() -> impl Strategy<Value = u16> {
    // Mostly small values, some large enough to be KV-separated and to span
    // multiple data blocks.
    prop_oneof![
        8 => 0u16..48,
        2 => 48u16..300,
        1 => 300u16..3_000,
    ]
}

fn bound() -> impl Strategy<Value = Bound<u8>> {
    prop_oneof![
        Just(Bound::Unbounded),
        (0..KEY_COUNT).prop_map(Bound::Included),
        (0..KEY_COUNT).prop_map(Bound::Excluded),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        40 => (0..KEY_COUNT, value_len()).prop_map(|(key, len)| Op::Insert { key, len }),
        10 => (0..KEY_COUNT).prop_map(|key| Op::Remove { key }),
        4 => (0..KEY_COUNT).prop_map(|key| Op::RemoveWeak { key }),
        3 => Just(Op::Rotate),
        4 => Just(Op::FlushActive),
        4 => Just(Op::FlushAll),
        4 => Just(Op::CompactLeveled),
        2 => Just(Op::MajorCompact),
        2 => prop::collection::vec((0..KEY_COUNT, prop::option::of(value_len())), 1..20)
            .prop_map(|items| Op::Ingest { items }),
        3 => Just(Op::TakeSnapshot),
        2 => (0usize..8).prop_map(|idx| Op::ReleaseSnapshot { idx }),
        2 => Just(Op::Prune),
        3 => Just(Op::Reopen),
        1 => Just(Op::Clear),
        4 => (bound(), bound()).prop_map(|(lo, hi)| Op::CheckRange { lo, hi }),
    ]
}

/// Tree configuration knobs. Values are deliberately tiny so that even small
/// workloads produce many blocks, tables, levels and blob files.
#[derive(Clone, Debug)]
struct TreeSetup {
    kv_separation: Option<u32>,
    block_size: u32,
    restart_interval: u8,
    hash_ratio: f32,
    partition_index: bool,
    partition_filter: bool,
    pin_index: bool,
    pin_filter: bool,
    bloom: bool,
    compress: bool,
    table_target_size: u64,
    l0_threshold: u8,
}

fn tree_setup() -> impl Strategy<Value = TreeSetup> {
    (
        prop::option::of(prop_oneof![Just(1u32), Just(32), Just(256)]),
        prop_oneof![Just(64u32), Just(256), Just(4_096)],
        prop_oneof![Just(1u8), Just(4), Just(16)],
        prop_oneof![Just(0.0f32), Just(0.75)],
        any::<[bool; 6]>(),
        prop_oneof![Just(256u64), Just(2_048), Just(64 * 1_024)],
        2u8..5,
    )
        .prop_map(
            |(kv_separation, block_size, restart_interval, hash_ratio, flags, tts, l0)| TreeSetup {
                kv_separation,
                block_size,
                restart_interval,
                hash_ratio,
                partition_index: flags[0],
                partition_filter: flags[1],
                pin_index: flags[2],
                pin_filter: flags[3],
                bloom: flags[4],
                compress: flags[5],
                table_target_size: tts,
                l0_threshold: l0,
            },
        )
}

impl TreeSetup {
    fn compression(&self) -> CompressionType {
        #[cfg(feature = "lz4_flex_0")]
        if self.compress {
            return CompressionType::Lz4;
        }
        CompressionType::None
    }

    fn open(
        &self,
        path: &Path,
        provider: Arc<IoSuperVersionSetProvider>,
    ) -> lsm_tree::Result<AnyTree> {
        let compression = self.compression();

        let filter = if self.bloom {
            FilterPolicy::all(FilterPolicyEntry::Bloom(
                BloomConstructionPolicy::BitsPerKey(10.0),
            ))
        } else {
            FilterPolicy::disabled()
        };

        Config::new(path, provider)
            .data_block_size_policy(BlockSizePolicy::all(self.block_size))
            .data_block_restart_interval_policy(RestartIntervalPolicy::all(self.restart_interval))
            .data_block_hash_ratio_policy(HashRatioPolicy::all(self.hash_ratio))
            .index_block_partitioning_policy(PinningPolicy::all(self.partition_index))
            .filter_block_partitioning_policy(PinningPolicy::all(self.partition_filter))
            .index_block_pinning_policy(PinningPolicy::all(self.pin_index))
            .filter_block_pinning_policy(PinningPolicy::all(self.pin_filter))
            .filter_policy(filter)
            .data_block_compression_policy(CompressionPolicy::all(compression))
            .with_kv_separation(self.kv_separation.map(|threshold| {
                KvSeparationOptions::default()
                    .separation_threshold(threshold)
                    .file_target_size(4_096)
                    .compression(compression)
                    .staleness_threshold(0.1)
                    .age_cutoff(1.0)
            }))
            .open()
    }

    fn leveled(&self) -> Arc<dyn CompactionStrategy> {
        Arc::new(
            Leveled::default()
                .with_l0_threshold(self.l0_threshold)
                .with_table_target_size(self.table_target_size),
        )
    }
}

/// Persists version edits in their encoded form, like an embedder would
#[derive(Default)]
struct EncodedPersister(Vec<Vec<u8>>);

impl VersionEditPersister for EncodedPersister {
    type Error = lsm_tree::Error;

    fn persist(&mut self, edit: &VersionEdit) -> lsm_tree::Result<()> {
        self.0.push(edit.encode_into_vec());
        Ok(())
    }
}

impl EncodedPersister {
    fn replay(&self) -> lsm_tree::Result<RawVersionData> {
        let mut raw = RawVersionData::default();
        for bytes in &self.0 {
            let edit = VersionEdit::decode_from(&mut bytes.as_slice())?;
            raw.apply(&edit);
        }
        Ok(raw)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Put(Vec<u8>),
    Del,
    WeakDel,
}

/// Trivially-correct multi-version model of the tree
#[derive(Default)]
struct Model {
    /// Every version ever written per key, in ascending seqno order
    history: BTreeMap<u8, Vec<(SeqNo, Entry)>>,

    /// Read seqnos of snapshots that are still alive
    snapshots: Vec<SeqNo>,

    /// All writes with seqno < this are flushed and survive a reopen
    durable_watermark: SeqNo,

    /// Whether the active memtable has any writes
    active_dirty: bool,
}

impl Model {
    fn write(&mut self, key: u8, seqno: SeqNo, entry: Entry) {
        self.history.entry(key).or_default().push((seqno, entry));
    }

    /// Weak deletes are only well-defined if they shadow exactly one put
    /// (they cancel out with the next-older version during compaction, which
    /// would resurrect anything older than that, unless it is a tombstone).
    fn can_weak_delete(&self, key: u8) -> bool {
        let Some(versions) = self.history.get(&key) else {
            return false;
        };
        match versions.as_slice() {
            [(_, Entry::Put(_))] | [.., (_, Entry::Del), (_, Entry::Put(_))] => true,
            _ => false,
        }
    }

    /// The expected visible key-value set at a given read seqno (a read at
    /// seqno `s` sees all versions with seqno `< s`).
    fn view(&self, read_seqno: SeqNo) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let mut out = BTreeMap::new();
        for (&k, versions) in &self.history {
            let latest = versions.iter().rev().find(|(seqno, _)| *seqno < read_seqno);
            if let Some((_, Entry::Put(v))) = latest {
                out.insert(key(k), v.clone());
            }
        }
        out
    }

    /// The highest seqno no reader needs anymore: every live snapshot (and
    /// reads at the current seqno) read strictly above it.
    fn gc_watermark(&self, current: SeqNo) -> SeqNo {
        self.snapshots
            .iter()
            .copied()
            .chain(std::iter::once(current))
            .min()
            .unwrap_or(current)
            .saturating_sub(1)
    }

    /// Simulates a restart: unflushed (memtable) writes are lost, and
    /// snapshots do not survive.
    fn reopen(&mut self) {
        let durable = self.durable_watermark;
        for versions in self.history.values_mut() {
            versions.retain(|(seqno, _)| *seqno < durable);
        }
        self.history.retain(|_, v| !v.is_empty());
        self.snapshots.clear();
        self.active_dirty = false;
    }
}

struct Harness {
    setup: TreeSetup,
    path: PathBuf,
    _dir: tempfile::TempDir,
    seqno: SequenceNumberCounter,
    provider: Arc<IoSuperVersionSetProvider>,
    persister: EncodedPersister,
    tree: AnyTree,
    model: Model,
}

type Kv = (Vec<u8>, Vec<u8>);

fn collect(iter: impl Iterator<Item = lsm_tree::IterGuardImpl>) -> Result<Vec<Kv>, TestCaseError> {
    use lsm_tree::Guard;

    iter.map(|guard| {
        let (k, v): (UserKey, UserValue) = guard
            .into_inner()
            .map_err(|e| TestCaseError::fail(format!("iterator error: {e:?}")))?;
        Ok((k.to_vec(), v.to_vec()))
    })
    .collect()
}

fn io<T>(r: lsm_tree::Result<T>) -> Result<T, TestCaseError> {
    r.map_err(|e| TestCaseError::fail(format!("unexpected error: {e:?}")))
}

/// Rotates the active memtable, then flushes and registers all sealed memtables
fn flush_all(
    provider: &IoSuperVersionSetProvider,
    persister: &mut EncodedPersister,
    tree: &AnyTree,
    seqno: &SequenceNumberCounter,
    gc_watermark: SeqNo,
) -> lsm_tree::Result<()> {
    provider.rotate_active_memtable(tree);
    if tree.sealed_memtable_count() > 0 {
        if let Some(result) = tree.flush(gc_watermark)? {
            provider.register_flush(persister, result, seqno.next())?;
        }
    }
    Ok(())
}

impl Harness {
    fn new(setup: TreeSetup) -> Result<Self, TestCaseError> {
        let dir = tempfile::tempdir().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let path = dir.path().join("tree");
        let provider = Arc::new(IoSuperVersionSetProvider::new());
        let tree = io(setup.open(&path, provider.clone()))?;
        Ok(Self {
            setup,
            path,
            _dir: dir,
            seqno: SequenceNumberCounter::default(),
            provider,
            persister: EncodedPersister::default(),
            tree,
            model: Model::default(),
        })
    }

    fn current(&self) -> SeqNo {
        self.seqno.get()
    }

    fn watermark(&self) -> SeqNo {
        self.model.gc_watermark(self.current())
    }

    fn apply(&mut self, op: &Op) -> Result<(), TestCaseError> {
        match op {
            Op::Insert { key: k, len } => {
                let seqno = self.seqno.next();
                let v = value(*k, seqno, *len);
                self.tree.insert(key(*k), v.clone(), seqno);
                self.model.write(*k, seqno, Entry::Put(v));
                self.model.active_dirty = true;
            }
            Op::Remove { key: k } => {
                let seqno = self.seqno.next();
                self.tree.remove(key(*k), seqno);
                self.model.write(*k, seqno, Entry::Del);
                self.model.active_dirty = true;
            }
            Op::RemoveWeak { key: k } => {
                let seqno = self.seqno.next();
                if self.model.can_weak_delete(*k) {
                    self.tree.remove_weak(key(*k), seqno);
                    self.model.write(*k, seqno, Entry::WeakDel);
                } else {
                    self.tree.remove(key(*k), seqno);
                    self.model.write(*k, seqno, Entry::Del);
                }
                self.model.active_dirty = true;
            }
            Op::Rotate => {
                self.provider.rotate_active_memtable(&self.tree);
                self.model.active_dirty = false;
            }
            Op::FlushActive => {
                let durable = self.current();
                let watermark = self.watermark();
                io(self.provider.flush_active_memtable(
                    &mut self.persister,
                    &self.tree,
                    self.seqno.next(),
                    watermark,
                ))?;
                // Only flushes (the active and all sealed memtables) if the
                // active memtable has data
                if self.model.active_dirty {
                    self.model.durable_watermark = durable;
                    self.model.active_dirty = false;
                }
            }
            Op::FlushAll => {
                let durable = self.current();
                let watermark = self.watermark();
                io(flush_all(
                    &self.provider,
                    &mut self.persister,
                    &self.tree,
                    &self.seqno,
                    watermark,
                ))?;
                self.model.durable_watermark = durable;
                self.model.active_dirty = false;
            }
            Op::CompactLeveled => {
                let watermark = self.watermark();
                io(self.provider.compact(
                    &mut self.persister,
                    &self.tree,
                    self.setup.leveled(),
                    self.seqno.next(),
                    watermark,
                ))?;
            }
            Op::MajorCompact => {
                let watermark = self.watermark();
                io(self.provider.compact(
                    &mut self.persister,
                    &self.tree,
                    Arc::new(Major::new(self.setup.table_target_size)),
                    self.seqno.next(),
                    watermark,
                ))?;
            }
            Op::Ingest { items } => {
                // Ingestion requires ascending key (byte) order
                let items: BTreeMap<Vec<u8>, (u8, Option<u16>)> =
                    items.iter().map(|&(k, len)| (key(k), (k, len))).collect();

                let mut ingestion = io(self.tree.ingestion())?;
                let mut pending = Vec::new();
                for (k, len) in items.values() {
                    match len {
                        Some(len) => {
                            // The ingestion seqno is not known yet, so mark
                            // the value as ingested instead
                            let v = value(*k, 0, *len)
                                .into_iter()
                                .chain(*b"ingested")
                                .collect::<Vec<_>>();
                            io(ingestion.write(key(*k), v.clone()))?;
                            pending.push((*k, Entry::Put(v)));
                        }
                        None => {
                            io(ingestion.write_tombstone(key(*k)))?;
                            pending.push((*k, Entry::Del));
                        }
                    }
                }

                let before = self.current();
                let watermark = self.watermark();
                let (provider, tree, seqno) = (&self.provider, &self.tree, &self.seqno);
                let persister = &mut self.persister;
                let result = io(ingestion.finish(
                    || flush_all(provider, persister, tree, seqno, watermark),
                    || seqno.next(),
                ))?;
                if let Some((result, ingestion_seqno)) = result {
                    io(self
                        .provider
                        .register_flush(&mut self.persister, result, ingestion_seqno))?;
                }

                // finish() allocates the ingestion seqno (and others for the
                // flush) in [before, current). Snapshots are only taken
                // between ops, so recording the items at `before` gives the
                // same visibility for every read seqno we will ever use.
                for (k, entry) in pending {
                    self.model.write(k, before, entry);
                }
                self.model.durable_watermark = self.current();
                self.model.active_dirty = false;
            }
            Op::TakeSnapshot => {
                if self.model.snapshots.len() < 4 {
                    self.model.snapshots.push(self.current());
                }
            }
            Op::ReleaseSnapshot { idx } => {
                if !self.model.snapshots.is_empty() {
                    let idx = idx % self.model.snapshots.len();
                    self.model.snapshots.remove(idx);
                }
            }
            Op::Prune => {
                self.provider.prune(self.watermark());
            }
            Op::Reopen => {
                let raw = io(self.persister.replay())?;
                let provider = Arc::new(IoSuperVersionSetProvider::new());
                let tree = io(self.setup.open(&self.path, provider.clone()))?;
                io(provider.hydrate(&tree, &raw))?;
                self.tree = tree;
                self.provider = provider;
                self.model.reopen();
            }
            Op::Clear => {
                let version_seqno = self.seqno.next();
                io(self
                    .provider
                    .clear(&mut self.persister, &self.tree, version_seqno))?;

                // Snapshots taken before the clear still see the old data
                let keys: Vec<u8> = self.model.history.keys().copied().collect();
                for k in keys {
                    self.model.write(k, version_seqno, Entry::Del);
                }
                self.model.durable_watermark = self.current();
                self.model.active_dirty = false;
            }
            Op::CheckRange { lo, hi } => {
                for read_seqno in self.read_seqnos() {
                    self.check_range(read_seqno, *lo, *hi)?;
                }
            }
        }
        Ok(())
    }

    fn read_seqnos(&self) -> Vec<SeqNo> {
        let mut v = vec![self.current()];
        v.extend(self.model.snapshots.iter().copied());
        v
    }

    fn check_range(
        &self,
        read_seqno: SeqNo,
        lo: Bound<u8>,
        hi: Bound<u8>,
    ) -> Result<(), TestCaseError> {
        let lo = lo.map(key);
        let hi = hi.map(key);

        // BTreeMap::range panics on inverted ranges (and on `(Excluded(a),
        // Excluded(a))`); the tree must simply return nothing for them.
        let inverted = match (&lo, &hi) {
            (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
                a > b || (a == b && matches!((&lo, &hi), (Bound::Excluded(_), Bound::Excluded(_))))
            }
            _ => false,
        };

        let expected: Vec<Kv> = if inverted {
            vec![]
        } else {
            self.model
                .view(read_seqno)
                .range((lo.clone(), hi.clone()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };

        let range = (lo, hi);
        let fwd = collect(self.tree.range(range.clone(), read_seqno, None))?;
        prop_assert_eq!(&fwd, &expected, "range {:?} @ {}", range, read_seqno);

        let mut rev = collect(self.tree.range(range.clone(), read_seqno, None).rev())?;
        rev.reverse();
        prop_assert_eq!(
            &rev,
            &expected,
            "reverse range {:?} @ {}",
            range,
            read_seqno
        );

        Ok(())
    }

    fn check(&self) -> Result<(), TestCaseError> {
        for read_seqno in self.read_seqnos() {
            let expected = self.model.view(read_seqno);
            let expected_vec: Vec<Kv> = expected
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();

            // Full scans, both directions
            let fwd = collect(self.tree.iter(read_seqno, None))?;
            prop_assert_eq!(&fwd, &expected_vec, "forward scan @ {}", read_seqno);

            let mut rev = collect(self.tree.iter(read_seqno, None).rev())?;
            rev.reverse();
            prop_assert_eq!(&rev, &expected_vec, "reverse scan @ {}", read_seqno);

            // Point reads for every key
            for id in 0..KEY_COUNT {
                let k = key(id);
                let got = io(self.tree.get(&k, read_seqno))?.map(|v| v.to_vec());
                prop_assert_eq!(
                    got.as_ref(),
                    expected.get(&k),
                    "get({:?}) @ {}",
                    String::from_utf8_lossy(&k),
                    read_seqno
                );
                prop_assert_eq!(
                    io(self.tree.contains_key(&k, read_seqno))?,
                    expected.contains_key(&k),
                    "contains_key({:?}) @ {}",
                    String::from_utf8_lossy(&k),
                    read_seqno
                );
            }

            // Prefix scans, both directions
            for prefix in SCAN_PREFIXES {
                let exp: Vec<Kv> = expected_vec
                    .iter()
                    .filter(|(k, _)| k.starts_with(prefix.as_bytes()))
                    .cloned()
                    .collect();
                let got = collect(self.tree.prefix(prefix, read_seqno, None))?;
                prop_assert_eq!(&got, &exp, "prefix {:?} @ {}", prefix, read_seqno);
                let mut got = collect(self.tree.prefix(prefix, read_seqno, None).rev())?;
                got.reverse();
                prop_assert_eq!(&got, &exp, "reverse prefix {:?} @ {}", prefix, read_seqno);
            }

            // First/last
            let first = collect(self.tree.first_key_value(read_seqno, None).into_iter())?;
            prop_assert_eq!(
                first.first(),
                expected_vec.first(),
                "first @ {}",
                read_seqno
            );
            let last = collect(self.tree.last_key_value(read_seqno, None).into_iter())?;
            prop_assert_eq!(last.first(), expected_vec.last(), "last @ {}", read_seqno);

            prop_assert_eq!(io(self.tree.len(read_seqno, None))?, expected.len());
        }
        Ok(())
    }
}

fn run(setup: TreeSetup, ops: Vec<Op>) -> Result<(), TestCaseError> {
    let mut h = Harness::new(setup)?;
    for (i, op) in ops.iter().enumerate() {
        h.apply(op)?;
        h.check()
            .map_err(|e| TestCaseError::fail(format!("after op #{i} {op:?}: {e}")))?;
    }

    // Finally, everything flushed must survive a clean restart
    h.apply(&Op::FlushAll)?;
    h.apply(&Op::Reopen)?;
    h.check()
        .map_err(|e| TestCaseError::fail(format!("after final reopen: {e}")))?;

    Ok(())
}

fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(48)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        max_shrink_iters: 4_096,
        ..ProptestConfig::default()
    })]

    #[test]
    fn model_based(setup in tree_setup(), ops in prop::collection::vec(op(), 1..150)) {
        run(setup, ops)?;
    }
}
