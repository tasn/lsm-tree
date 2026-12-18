// Found by model-based testing (tests/model_based.rs)
//
// A weak tombstone that cancels its value during compaction must not drop
// older versions of the key, such as a strong tombstone. Otherwise, if the
// value shadowed by that strong tombstone lives in a table outside of the
// compaction, it is resurrected.

use lsm_tree::{
    compaction::Leveled,
    config::{BlockSizePolicy, RestartIntervalPolicy},
    AbstractTree, AnyTree, Config, MemorySuperVersionSetProvider, SequenceNumberCounter,
};
use std::sync::Arc;
use test_log::test;

fn ingest(
    tree: &AnyTree,
    provider: &MemorySuperVersionSetProvider,
    seqno: &SequenceNumberCounter,
    items: &[(&str, Option<&[u8]>)],
) -> lsm_tree::Result<()> {
    let mut ingestion = tree.ingestion()?;
    for (k, v) in items {
        match v {
            Some(v) => ingestion.write(*k, *v)?,
            None => ingestion.write_tombstone(*k)?,
        }
    }
    if let Some((result, ingestion_seqno)) = ingestion.finish(
        || {
            provider
                .flush_active_memtable(tree, seqno.next(), 0)
                .map(|_| ())
        },
        || seqno.next(),
    )? {
        provider.register_flush(result, ingestion_seqno);
    }
    Ok(())
}

#[test]
fn compaction_weak_tombstone_does_not_resurrect() -> lsm_tree::Result<()> {
    let folder = tempfile::tempdir()?;
    let seqno = SequenceNumberCounter::default();
    let provider = Arc::new(MemorySuperVersionSetProvider::default());

    // Tiny blocks and tables, so the old value ends up outside of the final compaction
    let tree = Config::new(&folder, provider.clone())
        .data_block_size_policy(BlockSizePolicy::all(64))
        .data_block_restart_interval_policy(RestartIntervalPolicy::all(1))
        .open()?;
    let strategy = Arc::new(
        Leveled::default()
            .with_l0_threshold(2)
            .with_table_target_size(256),
    );

    ingest(
        &tree,
        &provider,
        &seqno,
        &[
            ("a00", Some(&[b'a'; 61])),
            ("abc22", Some(&[b'a'; 40])),
            ("b19", Some(b"19@0:aaaingested")),
            ("b31", Some(b"31@0:ingested")),
        ],
    )?;

    tree.insert("ab01", [b'b'; 75], seqno.next());
    provider.flush_active_memtable(&tree, seqno.next(), seqno.get())?;
    provider.compact(&tree, strategy.clone(), seqno.next(), seqno.get())?;

    // b19: old value -> strong tombstone -> new value -> weak tombstone
    ingest(&tree, &provider, &seqno, &[("b19", None)])?;
    tree.insert("b19", "19@new", seqno.next());
    tree.remove_weak("b19", seqno.next());
    ingest(&tree, &provider, &seqno, &[("a20", None)])?;

    assert_eq!(None, tree.get("b19", seqno.get())?);

    for _ in 0..4 {
        provider.compact(&tree, strategy.clone(), seqno.next(), seqno.get())?;
        assert_eq!(None, tree.get("b19", seqno.get())?);
    }

    Ok(())
}
