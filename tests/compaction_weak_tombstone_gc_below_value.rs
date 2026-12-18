// Found by fjall's model-based test (with background flushes and compactions)
//
// A key that was deleted and written again (V0, T, V) and is then weakly
// removed (W) must stay deleted.
//
// GC used to drop the strong tombstone T as soon as a newer value V shadowed
// it. But V can still be cancelled out by a weak tombstone (W only cancels a
// single value), and then V0, in a table that was not part of that flush or
// compaction, was resurrected.

use lsm_tree::{
    compaction::Major, AbstractTree, AnyTree, Config, KvSeparationOptions,
    MemorySuperVersionSetProvider, SeqNo, SequenceNumberCounter,
};
use std::sync::Arc;
use test_log::test;

fn open(
    path: &std::path::Path,
    blob: bool,
) -> lsm_tree::Result<(AnyTree, Arc<MemorySuperVersionSetProvider>)> {
    let provider = Arc::new(MemorySuperVersionSetProvider::default());
    let tree = Config::new(path, provider.clone())
        .with_kv_separation(blob.then(|| KvSeparationOptions::default().separation_threshold(1)))
        .open()?;
    Ok((tree, provider))
}

fn assert_deleted(tree: &AnyTree, blob: bool) -> lsm_tree::Result<()> {
    assert_eq!(None, tree.get("a", SeqNo::MAX)?, "blob={blob}");
    assert_eq!(0, tree.iter(SeqNo::MAX, None).count(), "blob={blob}");
    Ok(())
}

/// The weak tombstone is written after V and T were flushed together
#[test]
fn weak_tombstone_written_after_gc_does_not_resurrect() -> lsm_tree::Result<()> {
    for blob in [false, true] {
        let folder = tempfile::tempdir()?;
        let (tree, provider) = open(folder.path(), blob)?;
        let seqno = SequenceNumberCounter::default();

        tree.insert("a", "old", seqno.next());
        provider.flush_active_memtable(&tree, seqno.next(), 0)?;

        tree.remove("a", seqno.next());
        tree.insert("a", "new", seqno.next());
        provider.flush_active_memtable(&tree, seqno.next(), seqno.get() - 1)?;

        tree.remove_weak("a", seqno.next());
        provider.flush_active_memtable(&tree, seqno.next(), seqno.get() - 1)?;
        assert_deleted(&tree, blob)?;

        // W cancels V; T must still shadow V0
        provider.compact(
            &tree,
            Arc::new(Major::default()),
            seqno.next(),
            seqno.get() - 1,
        )?;
        assert_deleted(&tree, blob)?;
    }

    Ok(())
}

/// The weak tombstone is flushed together with V and T, but cannot cancel V
/// yet because it is above the GC watermark (V and T are not)
#[test]
fn weak_tombstone_above_watermark_does_not_resurrect() -> lsm_tree::Result<()> {
    for blob in [false, true] {
        let folder = tempfile::tempdir()?;
        let (tree, provider) = open(folder.path(), blob)?;
        let seqno = SequenceNumberCounter::default();

        tree.insert("a", "old", seqno.next());
        provider.flush_active_memtable(&tree, seqno.next(), 0)?;

        tree.remove("a", seqno.next());
        let v = seqno.next();
        tree.insert("a", "new", v);
        tree.remove_weak("a", seqno.next());
        provider.flush_active_memtable(&tree, seqno.next(), v)?;
        assert_deleted(&tree, blob)?;

        provider.compact(
            &tree,
            Arc::new(Major::default()),
            seqno.next(),
            seqno.get() - 1,
        )?;
        assert_deleted(&tree, blob)?;
    }

    Ok(())
}
