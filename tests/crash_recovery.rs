//! Crash consistency testing.
//!
//! A child process (this test binary, re-executed) runs a random workload
//! against a tree whose version edits are persisted to a log file. At the
//! K-th edit, the persister aborts the process, either right before the edit
//! becomes durable or right after. That is a real crash: no destructors and
//! no error-path cleanup run.
//!
//! Before every operation that may persist an edit, the child records every
//! state that recovery may legally produce if it crashes during that
//! operation. The parent then:
//!
//! 1. Truncates all table/blob files not referenced by the persisted edits,
//!    as if the crash happened halfway through writing them.
//! 2. Recovers the tree from the edit log and checks its contents against
//!    the allowed states.
//! 3. Checks the recovered tree is still usable: it writes, flushes and
//!    compacts more data (new files must not collide with the leftovers),
//!    then recovers again.
//!
//! Every crash point of every seed is tested. `CRASH_SEEDS` sets the number
//! of seeds per tree type.
//!
//! NOTE: Crashes are simulated in-process, so unsynced data is never lost
//! (it is still in the page cache). Simulating power loss needs a filesystem
//! that drops unsynced writes (e.g. LazyFS or dm-flakey).

use lsm_tree::{
    coding::{Decode, Encode},
    compaction::{Leveled, Major},
    config::BlockSizePolicy,
    AbstractTree, AnyTree, Config, IoSuperVersionSetProvider, KvSeparationOptions,
    RawVersionData, SeqNo, SequenceNumberCounter, VersionEdit, VersionEditPersister,
};
use rand::{rngs::StdRng, Rng, SeedableRng};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

const ENV_DIR: &str = "LSM_CRASH_CHILD_DIR";
const ENV_SEED: &str = "LSM_CRASH_CHILD_SEED";
const ENV_BLOB: &str = "LSM_CRASH_CHILD_BLOB";
const ENV_CRASH_AT: &str = "LSM_CRASH_CHILD_CRASH_AT";
const ENV_CRASH_AFTER: &str = "LSM_CRASH_CHILD_CRASH_AFTER";

const OP_COUNT: usize = 40;
const KEY_COUNT: u32 = 24;

type View = BTreeMap<String, String>;

fn tree_path(dir: &Path) -> PathBuf {
    dir.join("tree")
}

fn edit_log_path(dir: &Path) -> PathBuf {
    dir.join("edits.log")
}

fn open_tree(dir: &Path, blob: bool, provider: Arc<IoSuperVersionSetProvider>) -> lsm_tree::Result<AnyTree> {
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

fn leveled() -> Arc<Leveled> {
    Arc::new(
        Leveled::default()
            .with_l0_threshold(2)
            .with_table_target_size(1_024),
    )
}

// ---------------------------------------------------------------------------
// Edit log
// ---------------------------------------------------------------------------

/// Appends length-prefixed, encoded version edits to a file, and fsyncs
struct LogPersister {
    file: File,
    count: usize,
    crash_at: Option<usize>,
    crash_after: bool,
}

impl LogPersister {
    fn open(path: &Path, crash_at: Option<usize>, crash_after: bool) -> std::io::Result<Self> {
        Ok(Self {
            file: OpenOptions::new().create(true).append(true).open(path)?,
            count: 0,
            crash_at,
            crash_after,
        })
    }
}

impl VersionEditPersister for LogPersister {
    type Error = lsm_tree::Error;

    fn persist(&mut self, edit: &VersionEdit) -> lsm_tree::Result<()> {
        self.count += 1;
        let crash_here = self.crash_at == Some(self.count);

        if crash_here && !self.crash_after {
            std::process::abort();
        }

        let bytes = edit.encode_into_vec();
        let len = u32::try_from(bytes.len()).expect("edit too large");
        self.file.write_all(&len.to_le_bytes())?;
        self.file.write_all(&bytes)?;
        self.file.sync_all()?;

        if crash_here {
            std::process::abort();
        }

        Ok(())
    }
}

fn read_edit_log(path: &Path) -> lsm_tree::Result<RawVersionData> {
    let mut bytes = vec![];
    if path.try_exists()? {
        File::open(path)?.read_to_end(&mut bytes)?;
    }

    let mut raw = RawVersionData::default();
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        let len = u32::from_le_bytes(rest[..4].try_into().expect("4 bytes")) as usize;
        let mut record = &rest[4..4 + len];
        raw.apply(&VersionEdit::decode_from(&mut record)?);
        rest = &rest[4 + len..];
    }
    Ok(raw)
}

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Model {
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

    /// What recovery must return, if nothing else happens
    fn durable_view(&self) -> View {
        self.history
            .iter()
            .filter_map(|(k, versions)| {
                let latest = versions.iter().rev().find(|(s, _)| *s < self.durable)?;
                latest.1.clone().map(|v| (k.clone(), v))
            })
            .collect()
    }
}

fn encode_states(states: &[View]) -> String {
    let mut out = String::new();
    for state in states {
        for (k, v) in state {
            out.push_str(&format!("{k}\t{v}\n"));
        }
        out.push_str("---\n");
    }
    out
}

fn decode_states(s: &str) -> Vec<View> {
    s.split_terminator("---\n")
        .map(|state| {
            state
                .lines()
                .map(|line| {
                    let (k, v) = line.split_once('\t').expect("malformed state");
                    (k.to_owned(), v.to_owned())
                })
                .collect()
        })
        .collect()
}

/// Atomically records the allowed recovery states for the next operation
fn write_allowed_states(dir: &Path, states: &[View]) -> std::io::Result<()> {
    let tmp = dir.join("allowed.tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(encode_states(states).as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, dir.join("allowed"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Child: runs the workload
// ---------------------------------------------------------------------------

struct Child {
    dir: PathBuf,
    tree: AnyTree,
    provider: Arc<IoSuperVersionSetProvider>,
    persister: LogPersister,
    seqno: SequenceNumberCounter,
    model: Model,
}

fn flush_all(
    provider: &IoSuperVersionSetProvider,
    persister: &mut LogPersister,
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

impl Child {
    fn gc_watermark(&self) -> SeqNo {
        self.seqno.get().saturating_sub(1)
    }

    fn allow(&self, states: &[View]) -> lsm_tree::Result<()> {
        Ok(write_allowed_states(&self.dir, states)?)
    }

    fn step(&mut self, rng: &mut StdRng) -> lsm_tree::Result<()> {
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
            }
            55..=57 => {
                self.provider.rotate_active_memtable(&self.tree);
                self.model.active_dirty = false;
            }
            58..=69 => {
                let mut post = self.model.clone();
                post.durable = self.seqno.get();
                post.active_dirty = false;
                self.allow(&[pre, post.durable_view()])?;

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
                self.allow(&[pre, post.durable_view()])?;

                let watermark = self.gc_watermark();
                self.provider.flush_active_memtable(
                    &mut self.persister,
                    &self.tree,
                    self.seqno.next(),
                    watermark,
                )?;
                self.model = post;
            }
            77..=86 => {
                self.allow(&[pre])?;
                let watermark = self.gc_watermark();
                self.provider.compact(
                    &mut self.persister,
                    &self.tree,
                    leveled(),
                    self.seqno.next(),
                    watermark,
                )?;
                self.provider.prune(self.gc_watermark());
            }
            87..=90 => {
                self.allow(&[pre])?;
                let watermark = self.gc_watermark();
                self.provider.compact(
                    &mut self.persister,
                    &self.tree,
                    Arc::new(Major::new(1_024)),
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
                self.allow(&[pre, flushed.durable_view(), post.durable_view()])?;

                let mut ingestion = self.tree.ingestion()?;
                for (k, v) in &items {
                    match v {
                        Some(v) => ingestion.write(k.as_str(), v.as_str())?,
                        None => ingestion.write_tombstone(k.as_str())?,
                    }
                }
                let (provider, tree, seqno) = (&self.provider, &self.tree, &self.seqno);
                let persister = &mut self.persister;
                if let Some((result, ingestion_seqno)) = ingestion
                    .finish(|| flush_all(provider, persister, tree, seqno), || seqno.next())?
                {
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
                self.allow(&[pre, post.durable_view()])?;

                self.provider
                    .clear(&mut self.persister, &self.tree, version_seqno)?;
                self.model = post;
            }
        }

        Ok(())
    }
}

fn run_child(dir: &Path) -> lsm_tree::Result<()> {
    let env = |k: &str| std::env::var(k).expect("missing child env var");
    let seed: u64 = env(ENV_SEED).parse().expect("seed");
    let blob = env(ENV_BLOB) == "1";
    let crash_at: Option<usize> = std::env::var(ENV_CRASH_AT).ok().map(|s| s.parse().expect("crash_at"));
    let crash_after = std::env::var(ENV_CRASH_AFTER).is_ok();

    let provider = Arc::new(IoSuperVersionSetProvider::new());
    let tree = open_tree(dir, blob, provider.clone())?;
    let persister = LogPersister::open(&edit_log_path(dir), crash_at, crash_after)?;

    let mut child = Child {
        dir: dir.to_owned(),
        tree,
        provider,
        persister,
        seqno: SequenceNumberCounter::default(),
        model: Model::default(),
    };

    let mut rng = StdRng::seed_from_u64(seed);
    for _ in 0..OP_COUNT {
        child.step(&mut rng)?;
    }

    // Completed without crashing
    child.allow(&[child.model.durable_view()])?;
    std::fs::write(dir.join("persist_count"), child.persister.count.to_string())?;

    Ok(())
}

/// Entry point of the child process; does nothing in a normal test run
#[test]
fn crash_child() -> lsm_tree::Result<()> {
    let Ok(dir) = std::env::var(ENV_DIR) else {
        return Ok(());
    };
    run_child(Path::new(&dir))
}

// ---------------------------------------------------------------------------
// Parent: crashes children and verifies recovery
// ---------------------------------------------------------------------------

fn spawn_child(dir: &Path, seed: u64, blob: bool, crash: Option<(usize, bool)>) -> std::process::ExitStatus {
    let mut cmd = Command::new(std::env::current_exe().expect("current exe"));
    cmd.args(["--exact", "crash_child", "--nocapture", "--test-threads", "1"])
        .env(ENV_DIR, dir)
        .env(ENV_SEED, seed.to_string())
        .env(ENV_BLOB, if blob { "1" } else { "0" })
        .env_remove(ENV_CRASH_AT)
        .env_remove(ENV_CRASH_AFTER)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some((at, after)) = crash {
        cmd.env(ENV_CRASH_AT, at.to_string());
        if after {
            cmd.env(ENV_CRASH_AFTER, "1");
        }
    }
    cmd.status().expect("failed to spawn child")
}

fn scan(tree: &AnyTree) -> lsm_tree::Result<View> {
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

/// Truncates every file that the persisted version does not reference, as if
/// the crash happened halfway through writing it
fn truncate_unreferenced(dir: &Path, raw: &RawVersionData) -> std::io::Result<()> {
    let tables: BTreeSet<String> = raw.tables().map(|t| t.id().to_string()).collect();
    let blobs: BTreeSet<String> = raw.blob_files().iter().map(|b| b.id().to_string()).collect();

    for (folder, referenced) in [("tables", &tables), ("blobs", &blobs)] {
        let folder = tree_path(dir).join(folder);
        if !folder.try_exists()? {
            continue;
        }
        for entry in std::fs::read_dir(folder)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if !referenced.contains(&name) {
                let len = entry.metadata()?.len();
                OpenOptions::new().write(true).open(entry.path())?.set_len(len / 2)?;
            }
        }
    }
    Ok(())
}

fn recover(dir: &Path, blob: bool, raw: &RawVersionData) -> lsm_tree::Result<(AnyTree, Arc<IoSuperVersionSetProvider>)> {
    let provider = Arc::new(IoSuperVersionSetProvider::new());
    let tree = open_tree(dir, blob, provider.clone())?;
    provider.hydrate(&tree, raw)?;
    Ok((tree, provider))
}

fn verify_crash(dir: &Path, blob: bool, what: &str) -> lsm_tree::Result<()> {
    let allowed = decode_states(&std::fs::read_to_string(dir.join("allowed"))?);
    let raw = read_edit_log(&edit_log_path(dir))?;

    truncate_unreferenced(dir, &raw)?;

    let (tree, provider) = recover(dir, blob, &raw)
        .unwrap_or_else(|e| panic!("{what}: recovery failed: {e:?}"));
    let recovered = scan(&tree).unwrap_or_else(|e| panic!("{what}: scan failed: {e:?}"));
    assert!(
        allowed.contains(&recovered),
        "{what}: recovered state is not allowed\nrecovered: {recovered:#?}\nallowed: {allowed:#?}",
    );

    // The recovered tree must keep working: new tables and blob files must
    // not collide with leftovers of the crash
    let seqno = SequenceNumberCounter::new(1 << 40);
    let mut persister = LogPersister::open(&edit_log_path(dir), None, false)?;
    let mut expected = recovered;
    for i in 0..20 {
        let key = format!("k{:02}", i % KEY_COUNT);
        let value = format!("{key}@after-crash-{i}:{}", "y".repeat(if i % 3 == 0 { 200 } else { 5 }));
        tree.insert(key.as_str(), value.as_str(), seqno.next());
        expected.insert(key, value);
        if i % 7 == 6 {
            flush_all(&provider, &mut persister, &tree, &seqno)
                .unwrap_or_else(|e| panic!("{what}: flush after recovery failed: {e:?}"));
        }
    }
    flush_all(&provider, &mut persister, &tree, &seqno)
        .unwrap_or_else(|e| panic!("{what}: flush after recovery failed: {e:?}"));
    provider
        .compact(&mut persister, &tree, Arc::new(Major::new(1_024)), seqno.next(), seqno.get() - 1)
        .unwrap_or_else(|e| panic!("{what}: compaction after recovery failed: {e:?}"));
    assert_eq!(expected, scan(&tree)?, "{what}: after writing to the recovered tree");

    drop(tree);
    drop(provider);
    let raw = read_edit_log(&edit_log_path(dir))?;
    let (tree, _provider) = recover(dir, blob, &raw)
        .unwrap_or_else(|e| panic!("{what}: second recovery failed: {e:?}"));
    assert_eq!(expected, scan(&tree)?, "{what}: after second recovery");

    Ok(())
}

fn seeds() -> u64 {
    std::env::var("CRASH_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4)
}

fn crash_at_every_point(blob: bool) -> lsm_tree::Result<()> {
    for seed in 0..seeds() {
        // Dry run, to learn how many edits the workload persists
        let dir = tempfile::tempdir()?;
        let status = spawn_child(dir.path(), seed, blob, None);
        assert!(status.success(), "seed {seed}: child failed without crash: {status}");
        verify_crash(dir.path(), blob, &format!("seed {seed}, no crash"))?;
        let count: usize = std::fs::read_to_string(dir.path().join("persist_count"))?
            .parse()
            .expect("count");
        assert!(count > 0, "workload should persist something");

        for crash_at in 1..=count {
            for crash_after in [false, true] {
                let what = format!(
                    "seed {seed}, crash {} persisting edit #{crash_at}",
                    if crash_after { "after" } else { "before" },
                );
                let dir = tempfile::tempdir()?;
                let status = spawn_child(dir.path(), seed, blob, Some((crash_at, crash_after)));
                assert!(!status.success(), "{what}: child should have crashed");
                verify_crash(dir.path(), blob, &what)?;
            }
        }
    }
    Ok(())
}

#[test]
fn crash_recovery_standard_tree() -> lsm_tree::Result<()> {
    crash_at_every_point(false)
}

#[test]
fn crash_recovery_blob_tree() -> lsm_tree::Result<()> {
    crash_at_every_point(true)
}
