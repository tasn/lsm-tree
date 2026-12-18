// Found by model-based testing (tests/model_based.rs)
//
// A weak tombstone that met its value during compaction used to drain *all*
// older versions of the key in that compaction, including a strong tombstone.
// If the value shadowed by that strong tombstone lived in a table outside of
// the compaction, it was resurrected.

use lsm_tree::{
    compaction::Leveled,
    config::{BlockSizePolicy, RestartIntervalPolicy},
    AbstractTree, AnyTree, Config, SequenceNumberCounter,
};
use std::sync::Arc;
use test_log::test;

fn ingest(tree: &AnyTree, items: &[(&str, Option<&[u8]>)]) -> lsm_tree::Result<()> {
    let mut ingestion = tree.ingestion()?;
    for (k, v) in items {
        match v {
            Some(v) => ingestion.write(*k, *v)?,
            None => ingestion.write_tombstone(*k)?,
        }
    }
    ingestion.finish()
}

#[test]
fn compaction_weak_tombstone_does_not_resurrect() -> lsm_tree::Result<()> {
    let folder = tempfile::tempdir()?;
    let seqno = SequenceNumberCounter::default();

    // Tiny blocks/tables so the table layout puts the old value outside of
    // the final compaction
    let tree = Config::new(&folder, seqno.clone(), SequenceNumberCounter::default())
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
        &[
            ("a00", Some(&[b'a'; 61])),
            ("abc22", Some(&[b'a'; 40])),
            ("b19", Some(b"19@0:aaaingested")),
            ("b31", Some(b"31@0:ingested")),
        ],
    )?;

    let s = seqno.next();
    tree.insert("ab01", [b'b'; 75], s);
    tree.flush_active_memtable(seqno.get())?;
    tree.compact(strategy.clone(), seqno.get())?;

    // b19: old value -> strong tombstone -> new value -> weak tombstone
    ingest(&tree, &[("b19", None)])?;
    let s = seqno.next();
    tree.insert("b19", "19@new", s);
    tree.remove_weak("b19", seqno.next());
    ingest(&tree, &[("a20", None)])?;

    assert_eq!(None, tree.get("b19", seqno.get())?);

    tree.compact(strategy, seqno.get())?;

    assert_eq!(None, tree.get("b19", seqno.get())?);

    Ok(())
}
