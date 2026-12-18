// A crash between writing a table (or blob file) and persisting the version
// edit that registers it leaves an orphaned file behind. Recovery only knows
// the IDs of registered files, so it used to hand out the orphan's ID again,
// and every following flush failed with `AlreadyExists`.

use lsm_tree::{
    AbstractTree, Config, KvSeparationOptions, MemorySuperVersionSetProvider, SeqNo,
    SequenceNumberCounter,
};
use std::sync::Arc;
use test_log::test;

#[test]
fn recover_does_not_reuse_orphaned_file_ids() -> lsm_tree::Result<()> {
    for kv_separation in [
        None,
        Some(KvSeparationOptions::default().separation_threshold(1)),
    ] {
        let folder = tempfile::tempdir()?;
        let seqno = SequenceNumberCounter::default();

        // Files left behind by a crash: never registered in any version
        std::fs::create_dir_all(folder.path().join("tables"))?;
        std::fs::create_dir_all(folder.path().join("blobs"))?;
        for id in 0..3 {
            std::fs::write(
                folder.path().join("tables").join(id.to_string()),
                b"garbage",
            )?;
            std::fs::write(folder.path().join("blobs").join(id.to_string()), b"garbage")?;
        }
        // Unrelated files are ignored
        std::fs::write(folder.path().join("tables").join(".DS_Store"), b"")?;

        let provider = Arc::new(MemorySuperVersionSetProvider::default());
        let tree = Config::new(&folder, provider.clone())
            .with_kv_separation(kv_separation.clone())
            .open()?;

        for i in 0..3u8 {
            tree.insert([i], "value", seqno.next());
            provider.flush_active_memtable(&tree, seqno.next(), 0)?;
        }

        for i in 0..3u8 {
            assert_eq!(
                Some(b"value".as_slice()),
                tree.get([i], SeqNo::MAX)?.as_deref()
            );
        }
    }

    Ok(())
}
