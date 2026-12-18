//! Shared random workload + model for the crash and fault injection tests.

#![allow(dead_code)]

use lsm_tree::{
    compaction::{Leveled, Major},
    config::BlockSizePolicy,
    AbstractTree, AnyTree, Config, IoSuperVersionSetProvider, KvSeparationOptions, RawVersionData,
    SeqNo, SequenceNumberCounter, VersionEditPersister,
};
use rand::{rngs::StdRng, Rng};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

pub const KEY_COUNT: u32 = 24;

/// Visible key-value pairs
pub type View = BTreeMap<String, String>;

pub fn tree_path(dir: &Path) -> PathBuf {
    dir.join("tree")
}

pub fn open_tree(
    dir: &Path,
    blob: bool,
    provider: Arc<IoSuperVersionSetProvider>,
) -> lsm_tree::Result<AnyTree> {
    Config::new(tree_path(dir), provider)
        .data_block_size_policy(BlockSizePolicy::all(256))
        .with_kv_separation(blob.then(|| {
            KvSeparationOptions::default()
                .separation_threshold(64)
                .file_target_size(2_048)
                .staleness_threshold(0.1)
                .age_cutoff(1.0)
        }))
        .open()
}

/// Opens a fresh tree and hydrates it from replayed version edits
pub fn recover(
    dir: &Path,
    blob: bool,
    raw: &RawVersionData,
) -> lsm_tree::Result<(AnyTree, Arc<IoSuperVersionSetProvider>)> {
    let provider = Arc::new(IoSuperVersionSetProvider::new());
    let tree = open_tree(dir, blob, provider.clone())?;
    provider.hydrate(&tree, raw)?;
    Ok((tree, provider))
}

pub fn scan(tree: &AnyTree) -> lsm_tree::Result<View> {
    use lsm_tree::Guard;

    tree.iter(SeqNo::MAX, None)
        .map(|guard| {
            let (k, v) = guard.into_inner()?;
            Ok((
                String::from_utf8(k.to_vec()).expect("utf8"),
                String::from_utf8(v.to_vec()).expect("utf8"),
            ))
        })
        .collect()
}

/// Rotates the active memtable, then flushes and registers all sealed memtables
pub fn flush_all<P: VersionEditPersister<Error = lsm_tree::Error>>(
    provider: &IoSuperVersionSetProvider,
    persister: &mut P,
    tree: &AnyTree,
    seqno: &SequenceNumberCounter,
) -> lsm_tree::Result<()> {
    provider.rotate_active_memtable(tree);
    if tree.sealed_memtable_count() > 0 {
        let gc_watermark = seqno.get().saturating_sub(1);
        if let Some(result) = tree.flush(gc_watermark)? {
            provider.register_flush(persister, result, seqno.next())?;
        }
    }
    Ok(())
}

#[derive(Clone, Default)]
pub struct Model {
    /// Every version per key, in ascending seqno order (`None` = tombstone)
    history: BTreeMap<String, Vec<(SeqNo, Option<String>)>>,

    /// All writes with seqno < this survive a crash
    durable: SeqNo,

    /// Whether the active memtable has any writes
    active_dirty: bool,
}

impl Model {
    fn write(&mut self, key: String, seqno: SeqNo, value: Option<String>) {
        self.history.entry(key).or_default().push((seqno, value));
    }

    fn view_below(&self, seqno: SeqNo) -> View {
        self.history
            .iter()
            .filter_map(|(k, versions)| {
                let latest = versions.iter().rev().find(|(s, _)| *s < seqno)?;
                latest.1.clone().map(|v| (k.clone(), v))
            })
            .collect()
    }

    /// What recovery must return, if nothing else happens
    pub fn durable_view(&self) -> View {
        self.view_below(self.durable)
    }

    /// What the live tree must return
    pub fn live_view(&self) -> View {
        self.view_below(SeqNo::MAX)
    }
}

/// Whether the last step persisted (or tried to persist) version edits
#[derive(Debug, PartialEq, Eq)]
pub enum StepKind {
    MemtableOnly,
    Persisting,
}

/// A random workload against a tree, mirrored in a [`Model`]
///
/// The model is only updated once an operation succeeded, so after a failed
/// operation the live tree must still match it.
pub struct Workload<P> {
    pub tree: AnyTree,
    pub provider: Arc<IoSuperVersionSetProvider>,
    pub persister: P,
    pub seqno: SequenceNumberCounter,
    pub model: Model,
}

impl<P: VersionEditPersister<Error = lsm_tree::Error>> Workload<P> {
    pub fn new(dir: &Path, blob: bool, persister: P) -> lsm_tree::Result<Self> {
        let provider = Arc::new(IoSuperVersionSetProvider::new());
        let tree = open_tree(dir, blob, provider.clone())?;
        Ok(Self {
            tree,
            provider,
            persister,
            seqno: SequenceNumberCounter::default(),
            model: Model::default(),
        })
    }

    fn gc_watermark(&self) -> SeqNo {
        self.seqno.get().saturating_sub(1)
    }

    /// Runs one random operation.
    ///
    /// Before an operation that persists edits, `allow` is called with every
    /// state recovery may produce if the process dies during the operation.
    pub fn step(
        &mut self,
        rng: &mut StdRng,
        mut allow: impl FnMut(&[View]) -> lsm_tree::Result<()>,
    ) -> (StepKind, lsm_tree::Result<()>) {
        let pre = self.model.durable_view();

        match rng.random_range(0..100) {
            // Writes only touch the memtable, nothing is persisted
            0..=54 => {
                let key = format!("k{:02}", rng.random_range(0..KEY_COUNT));
                let seqno = self.seqno.next();
                if rng.random_bool(0.8) {
                    let len = if rng.random_bool(0.3) { 200 } else { 10 };
                    let mut value = format!("{key}@{seqno}:");
                    while value.len() < len {
                        value.push('x');
                    }
                    self.tree.insert(key.as_str(), value.as_str(), seqno);
                    self.model.write(key, seqno, Some(value));
                } else {
                    self.tree.remove(key.as_str(), seqno);
                    self.model.write(key, seqno, None);
                }
                self.model.active_dirty = true;
                (StepKind::MemtableOnly, Ok(()))
            }
            55..=57 => {
                self.provider.rotate_active_memtable(&self.tree);
                self.model.active_dirty = false;
                (StepKind::MemtableOnly, Ok(()))
            }
            n => (
                StepKind::Persisting,
                self.persisting_step(n, rng, pre, &mut allow),
            ),
        }
    }

    fn persisting_step(
        &mut self,
        n: u32,
        rng: &mut StdRng,
        pre: View,
        allow: &mut impl FnMut(&[View]) -> lsm_tree::Result<()>,
    ) -> lsm_tree::Result<()> {
        match n {
            58..=69 => {
                let mut post = self.model.clone();
                post.durable = self.seqno.get();
                post.active_dirty = false;
                allow(&[pre, post.durable_view()])?;

                flush_all(&self.provider, &mut self.persister, &self.tree, &self.seqno)?;
                self.model = post;
            }
            70..=76 => {
                // Only flushes anything if the active memtable has data
                let mut post = self.model.clone();
                if post.active_dirty {
                    post.durable = self.seqno.get();
                    post.active_dirty = false;
                }
                allow(&[pre, post.durable_view()])?;

                let watermark = self.gc_watermark();
                self.provider.flush_active_memtable(
                    &mut self.persister,
                    &self.tree,
                    self.seqno.next(),
                    watermark,
                )?;
                self.model = post;
            }
            77..=90 => {
                allow(&[pre])?;
                let strategy: Arc<dyn lsm_tree::compaction::CompactionStrategy> = if n <= 86 {
                    Arc::new(
                        Leveled::default()
                            .with_l0_threshold(2)
                            .with_table_target_size(1_024),
                    )
                } else {
                    Arc::new(Major::new(1_024))
                };
                let watermark = self.gc_watermark();
                self.provider.compact(
                    &mut self.persister,
                    &self.tree,
                    strategy,
                    self.seqno.next(),
                    watermark,
                )?;
                self.provider.prune(self.gc_watermark());
            }
            91..=97 => {
                let items: BTreeMap<String, Option<String>> = (0..rng.random_range(1..8))
                    .map(|_| {
                        let key = format!("k{:02}", rng.random_range(0..KEY_COUNT));
                        let value = rng
                            .random_bool(0.8)
                            .then(|| format!("{key}@ingest{}", self.seqno.get()));
                        (key, value)
                    })
                    .collect();

                // Ingestion first flushes the memtables (one edit), then
                // registers the ingested tables (another edit)
                let before = self.seqno.get();
                let mut flushed = self.model.clone();
                flushed.durable = before;
                flushed.active_dirty = false;
                let mut post = flushed.clone();
                for (k, v) in &items {
                    post.write(k.clone(), before, v.clone());
                }
                post.durable = before + 1;
                allow(&[pre, flushed.durable_view(), post.durable_view()])?;

                let mut ingestion = self.tree.ingestion()?;
                for (k, v) in &items {
                    match v {
                        Some(v) => ingestion.write(k.as_str(), v.as_str())?,
                        None => ingestion.write_tombstone(k.as_str())?,
                    }
                }
                let (provider, tree, seqno) = (&self.provider, &self.tree, &self.seqno);
                let persister = &mut self.persister;
                if let Some((result, ingestion_seqno)) = ingestion.finish(
                    || flush_all(provider, persister, tree, seqno),
                    || seqno.next(),
                )? {
                    self.provider
                        .register_flush(&mut self.persister, result, ingestion_seqno)?;
                }

                post.durable = self.seqno.get();
                self.model = post;
            }
            _ => {
                let mut post = self.model.clone();
                let version_seqno = self.seqno.next();
                let keys: Vec<String> = post.history.keys().cloned().collect();
                for k in keys {
                    post.write(k, version_seqno, None);
                }
                post.durable = self.seqno.get();
                post.active_dirty = false;
                allow(&[pre, post.durable_view()])?;

                self.provider
                    .clear(&mut self.persister, &self.tree, version_seqno)?;
                self.model = post;
            }
        }

        Ok(())
    }
}
