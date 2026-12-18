// v1 trees are not supported anymore: the legacy (v3) manifest loader must
// refuse them instead of returning an (empty) version.

use lsm_tree::{Cache, DescriptorTable};
use std::{path::Path, sync::Arc};
use test_log::test;

fn copy_dir_all(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    std::fs::create_dir_all(&dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            copy_dir_all(entry.path(), dst.as_ref().join(entry.file_name()))?;
        } else {
            std::fs::copy(entry.path(), dst.as_ref().join(entry.file_name()))?;
        }
    }
    Ok(())
}

fn assert_v1_refused(fixture: &str) -> lsm_tree::Result<()> {
    // Work on a copy, so the committed fixture is never mutated
    let dir = tempfile::tempdir()?;
    copy_dir_all(fixture, &dir)?;

    let cache = Arc::new(Cache::with_capacity_bytes(1_000));
    let descriptor_table = Arc::new(DescriptorTable::new(10));

    let result = lsm_tree::legacy::v3::load_manifest(&dir, &cache, &descriptor_table, None);
    assert!(result.is_err(), "v1 tree must not be loadable as v3");

    Ok(())
}

#[test]
fn tree_load_v1() -> lsm_tree::Result<()> {
    assert_v1_refused("test_fixture/v1_tree")
}

#[test]
fn tree_load_v1_corrupt() -> lsm_tree::Result<()> {
    assert_v1_refused("test_fixture/v1_tree_corrupt")
}
