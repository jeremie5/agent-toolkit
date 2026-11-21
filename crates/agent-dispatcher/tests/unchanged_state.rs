#![cfg(target_os = "linux")]
use agent_dispatcher::{
    model::{Config, Registry, Resources},
    store::{self, Store},
};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::Path,
};

fn registry(disk: &Path) -> Registry {
    Registry {
        version: 1,
        namespace: "0123456789abcdef0123456789abcdef".into(),
        next_id: 1,
        config: Config {
            budget: Resources {
                cpu_millis: 1000,
                memory_bytes: 128 << 20,
                tasks: 32,
                disk_bytes: 32 << 20,
            },
            interactive_memory_reserve_bytes: 64 << 20,
            disk_free_floor_bytes: 64 << 20,
            disk_path: disk.into(),
            max_parallel: 2,
            bypass_limit: 2,
            poll_seconds: 1,
            stop_grace_seconds: 1,
            execution_enabled: false,
        },
        jobs: vec![],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    inode: u64,
    mtime: i64,
    mtime_nsec: i64,
}

fn identity(path: &Path) -> FileIdentity {
    let metadata = fs::metadata(path).unwrap();
    FileIdentity {
        inode: metadata.ino(),
        mtime: metadata.mtime(),
        mtime_nsec: metadata.mtime_nsec(),
    }
}

#[test]
fn unchanged_saves_preserve_inode_and_mtime_on_same_and_reopened_stores() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let registry_path = path.join("registry.json");
    let store = Store::init(path.clone(), registry(temp.path())).unwrap();

    // Initialization upgrades the legacy input version while writing the first
    // durable snapshot. Re-saving the in-memory version 1 must remain a no-op.
    let initial_bytes = fs::read(&registry_path).unwrap();
    assert_eq!(store::read_registry(&path).unwrap().version, 2);
    let initial_identity = identity(&registry_path);

    for _ in 0..3 {
        store.save().unwrap();
        assert_eq!(identity(&registry_path), initial_identity);
        assert_eq!(fs::read(&registry_path).unwrap(), initial_bytes);
    }

    drop(store);
    let reopened = Store::open(path.clone()).unwrap();
    assert_eq!(reopened.registry.version, 2);
    reopened.save().unwrap();
    assert_eq!(identity(&registry_path), initial_identity);
    assert_eq!(fs::read(&registry_path).unwrap(), initial_bytes);
}

#[test]
fn cached_unchanged_save_still_refuses_a_corrupt_durable_prior() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let file = path.join("registry.json");
    let store = Store::init(path.clone(), registry(temp.path())).unwrap();
    let original = fs::read(&file).unwrap();

    // Simulate an external damaged prior while the in-memory snapshot and its
    // serialization cache still agree. It must not be accepted as a no-op.
    fs::write(&file, b"{broken").unwrap();
    assert!(store.save().is_err());
    assert_eq!(fs::read(&file).unwrap(), b"{broken");

    fs::write(&file, &original).unwrap();
    store.save().unwrap();
    assert_eq!(fs::read(&file).unwrap(), original);
    drop(store);
    assert!(Store::open(path).is_ok());
}

#[test]
fn unchanged_save_reconciles_a_valid_durable_prior_that_differs_from_cached_state() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let registry_path = path.join("registry.json");
    drop(Store::init(path.clone(), registry(temp.path())).unwrap());
    let store = Store::open(path.clone()).unwrap();
    let expected = store.registry.clone();

    let mut external = store::read_registry(&path).unwrap();
    external.config.max_parallel += 1;
    let mut external_bytes = serde_json::to_vec_pretty(&external).unwrap();
    external_bytes.push(b'\n');
    fs::write(&registry_path, external_bytes).unwrap();
    assert_eq!(
        store::read_registry(&path).unwrap().config.max_parallel,
        expected.config.max_parallel + 1
    );

    store.save().unwrap();

    let mut expected_bytes = serde_json::to_vec_pretty(&expected).unwrap();
    expected_bytes.push(b'\n');
    assert_eq!(fs::read(&registry_path).unwrap(), expected_bytes);
}

#[test]
fn changed_snapshot_atomically_replaces_inode_and_persists_after_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let registry_path = path.join("registry.json");
    let mut store = Store::init(path.clone(), registry(temp.path())).unwrap();
    let mut old_file = File::open(&registry_path).unwrap();
    let old_bytes = fs::read(&registry_path).unwrap();
    let old_inode = old_file.metadata().unwrap().ino();

    store.registry.config.max_parallel = 3;
    store.save().unwrap();

    let replaced_identity = identity(&registry_path);
    assert_ne!(replaced_identity.inode, old_inode);
    assert_ne!(fs::read(&registry_path).unwrap(), old_bytes);

    // Keeping the old file open prevents inode reuse and proves the old handle
    // still names the prior complete snapshot after the path is replaced.
    old_file.seek(SeekFrom::Start(0)).unwrap();
    let mut bytes_from_old_file = Vec::new();
    old_file.read_to_end(&mut bytes_from_old_file).unwrap();
    assert_eq!(bytes_from_old_file, old_bytes);

    drop(store);
    let reopened = Store::open(path).unwrap();
    assert_eq!(reopened.registry.config.max_parallel, 3);
}

#[test]
fn mutation_reverted_before_save_preserves_inode_and_mtime() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let registry_path = path.join("registry.json");
    let mut store = Store::init(path, registry(temp.path())).unwrap();
    let before_bytes = fs::read(&registry_path).unwrap();
    let before_identity = identity(&registry_path);

    store.registry.config.max_parallel = 3;
    store.registry.config.max_parallel = 2;
    store.save().unwrap();

    assert_eq!(identity(&registry_path), before_identity);
    assert_eq!(fs::read(&registry_path).unwrap(), before_bytes);
}
