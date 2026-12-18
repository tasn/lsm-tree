// Found by fjall's model-based test (with background flushes and compactions)
//
// A key that was deleted and written again (V0, T, V) and is then weakly
// removed (W) must stay deleted.
//
// GC used to drop the strong tombstone T as soon as a newer value V shadowed
// it. But V can still be cancelled out by a weak tombstone (W only cancels a
// single value), and then V0, in a table that was not part of that flush or
// compaction, was resurrected.

use lsm_tree::{AbstractTree, AnyTree, Config, KvSeparationOptions, SeqNo};
use test_log::test;

fn open(path: &std::path::Path, blob: bool) -> lsm_tree::Result<AnyTree> {
    Config::new(
        path,
        lsm_tree::SequenceNumberCounter::default(),
        lsm_tree::SequenceNumberCounter::default(),
    )
    .with_kv_separation(blob.then(|| KvSeparationOptions::default().separation_threshold(1)))
    .open()
}

/// The weak tombstone is written after V and T were flushed together
#[test]
fn weak_tombstone_written_after_gc_does_not_resurrect() -> lsm_tree::Result<()> {
    for blob in [false, true] {
        let folder = tempfile::tempdir()?;
        let tree = open(folder.path(), blob)?;

        tree.insert("a", "old", 1);
        tree.flush_active_memtable(0)?;

        tree.remove("a", 2);
        tree.insert("a", "new", 3);
        tree.flush_active_memtable(10)?;

        tree.remove_weak("a", 4);
        tree.flush_active_memtable(10)?;
        assert_eq!(None, tree.get("a", SeqNo::MAX)?, "blob={blob}");

        // W cancels V; T must still shadow V0
        tree.major_compact(u64::MAX, 10)?;
        assert_eq!(None, tree.get("a", SeqNo::MAX)?, "blob={blob}");
        assert_eq!(0, tree.iter(SeqNo::MAX, None).count(), "blob={blob}");
    }

    Ok(())
}

/// The weak tombstone is flushed together with V and T, but cannot cancel V
/// yet because V is not below the GC watermark (T is)
#[test]
fn weak_tombstone_above_watermark_does_not_resurrect() -> lsm_tree::Result<()> {
    for blob in [false, true] {
        let folder = tempfile::tempdir()?;
        let tree = open(folder.path(), blob)?;

        tree.insert("a", "old", 1);
        tree.flush_active_memtable(0)?;

        tree.remove("a", 2);
        tree.insert("a", "new", 3);
        tree.remove_weak("a", 4);
        tree.flush_active_memtable(3)?;
        assert_eq!(None, tree.get("a", SeqNo::MAX)?, "blob={blob}");

        tree.major_compact(u64::MAX, 10)?;
        assert_eq!(None, tree.get("a", SeqNo::MAX)?, "blob={blob}");
        assert_eq!(0, tree.iter(SeqNo::MAX, None).count(), "blob={blob}");
    }

    Ok(())
}
