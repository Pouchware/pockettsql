use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use pockettsql_types::{ExecOutput, SqlValue};
use std::fs;

fn check(engine: &Engine, name: &str, value: i32) {
    let mut s = engine.open_session(name, "sa").unwrap();
    let result = s.execute_batch("SELECT i FROM dbo.Marker").unwrap();
    let ExecOutput::ResultSet(rows) = &result[0] else {
        panic!()
    };
    assert_eq!(rows.rows, vec![vec![SqlValue::Int(value)]], "{name}");
}

fn create(engine: &Engine, name: &str, value: i32) {
    engine.instance().create_database(name).unwrap();
    let mut s = engine.open_session(name, "sa").unwrap();
    s.execute_batch(&format!(
        "CREATE TABLE dbo.Marker(i INT); INSERT dbo.Marker VALUES({value})"
    ))
    .unwrap();
}

#[test]
fn active_bindings_exclude_drop_and_rename() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    create(&engine, "Busy", 1);
    let mut s = engine.open_session("Busy", "sa").unwrap();
    let inst = engine.instance();
    assert_eq!(inst.drop_database("busy", true).unwrap_err().number, 3702);
    assert_eq!(
        inst.rename_database("Busy", "new").unwrap_err().number,
        5030
    );
    s.execute_batch("USE master; SELECT i FROM Busy.dbo.Marker")
        .unwrap();
    assert_eq!(inst.drop_database("busy", false).unwrap_err().number, 3702);
    drop(s);
    inst.drop_database("Busy", false).unwrap();
    create(&engine, "Busy", 2);
    check(&engine, "Busy", 2);
}

#[test]
fn rename_preserves_memory_contents_and_releases_the_old_name() {
    let engine = Engine::new(Instance::in_memory().unwrap());
    create(&engine, "Before", 7);
    engine
        .instance()
        .rename_database("Before", "After")
        .unwrap();
    check(&engine, "After", 7);
    create(&engine, "Before", 42);
    check(&engine, "Before", 42);
    check(&engine, "After", 7);
}

#[test]
fn catalog_keys_do_not_alias_files_or_filegroups() {
    let dir = std::env::temp_dir().join(format!("pql-key-{}", std::process::id()));
    let open = || Engine::new(Instance::open_dir(&dir).unwrap());
    let names = ["a", "a__fg_b", "a.b", "a_b", "a?b", "製造", "💾", "Ürün"];
    {
        let engine = open();
        for (i, name) in names.iter().enumerate() {
            create(&engine, name, i as i32);
        }
        let mut s = engine.open_session("a", "sa").unwrap();
        s.execute_batch("CREATE TABLE Side(i INT) ON b; INSERT Side VALUES(11)")
            .unwrap();
        drop(s);
        engine.instance().rename_database("a", "After").unwrap();
        create(&engine, "a", 99);
    }
    {
        let engine = open();
        check(&engine, "After", 0);
        let mut s = engine.open_session("After", "sa").unwrap();
        let result = s.execute_batch("SELECT i FROM Side").unwrap();
        let ExecOutput::ResultSet(rows) = &result[0] else {
            panic!()
        };
        assert_eq!(rows.rows, vec![vec![SqlValue::Int(11)]]);
        drop(s);
        let unrelated = dir.join("a__fg_unrelated.db");
        fs::write(&unrelated, b"not a shard").unwrap();
        engine.instance().drop_database("After", false).unwrap();
        assert_eq!(fs::read(&unrelated).unwrap(), b"not a shard");
        assert!(!dir.join("a__fg_b.db").exists());
        check(&engine, "a", 99);
        for (i, name) in names.iter().enumerate().skip(1) {
            check(&engine, name, i as i32);
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn checkpoint_tracks_physical_identity_and_busy_readers() {
    let dir = std::env::temp_dir().join(format!("pql-checkpoint-{}", std::process::id()));
    let inst = Instance::open_dir(&dir).unwrap();
    let engine = Engine::new(inst.clone());
    create(&engine, "Original", 1);
    inst.rename_database("Original", "New.Name").unwrap();
    let mut epochs = std::collections::HashMap::new();
    inst.bump_db_write_epoch("New.Name");
    inst.passive_checkpoint_dirty_dbs(&mut epochs);
    assert!(epochs.contains_key("new.name"));
    assert!(!epochs.contains_key("original"));

    let path = inst.parallel_read_db_path("New.Name").unwrap();
    let reader = rusqlite::Connection::open(&path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM sqlite_master")
        .unwrap();
    let writer = rusqlite::Connection::open(path).unwrap();
    writer
        .execute_batch("CREATE TABLE checkpoint_probe(i INTEGER)")
        .unwrap();
    let busy = inst.checkpoint_all_dbs();
    reader.execute_batch("ROLLBACK").unwrap();
    assert_eq!(inst.checkpoint_all_dbs(), busy + 1);
    drop(writer);
    drop(reader);
    drop(engine);
    drop(inst);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn legacy_storage_migration_is_atomic_and_never_guesses_missing_mappings() {
    for ambiguous in [false, true] {
        let dir =
            std::env::temp_dir().join(format!("pql-legacy-{}-{ambiguous}", std::process::id()));
        let master = || rusqlite::Connection::open(dir.join("master.db")).unwrap();
        {
            let engine = Engine::new(Instance::open_dir(&dir).unwrap());
            create(&engine, "a_b", 7);
            if ambiguous {
                create(&engine, "a.b", 8);
            }
        }
        master()
            .execute_batch("DROP TABLE __master_storage")
            .unwrap();
        if ambiguous {
            assert!(Instance::open_dir(&dir).is_err());
            let count: i64 = master()
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name='__master_storage'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 0);
        } else {
            let engine = Engine::new(Instance::open_dir(&dir).unwrap());
            check(&engine, "a_b", 7);
            engine.instance().rename_database("a_b", "other").unwrap();
            drop(engine);
            master()
                .execute_batch("DELETE FROM __master_storage WHERE storage_key='a_b'")
                .unwrap();
            assert!(Instance::open_dir(&dir).is_err());
        }
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn a_snapshot_carries_the_collation_of_its_database() {
    let source = Engine::new(Instance::in_memory().unwrap());
    let mut session = source.open_session("master", "sa").unwrap();
    session.execute_batch("CREATE DATABASE Tr COLLATE Turkish_CI_AS; CREATE DATABASE Plain").unwrap();
    drop(session);
    let images = source.instance().export_user_db_snapshots().unwrap();
    let dir = std::env::temp_dir().join(format!("pql-collation-{}", std::process::id()));
    let target = Instance::open_dir(&dir).unwrap();
    // An existing database takes the collation of the new image.
    target.create_database("Tr").unwrap();
    target.restore_user_db_snapshots(&images).unwrap();
    let known = |instance: &Instance| ["Tr", "Plain"].map(|name| instance.database_collation(name).unwrap().name);
    let expected = ["Turkish_CI_AS", "SQL_Latin1_General_CP1_CI_AS"];
    assert_eq!(known(&target), expected);
    drop(target);
    assert_eq!(known(&Instance::open_dir(&dir).unwrap()), expected);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn replication_publishes_all_databases_together() {
    let source = Engine::new(Instance::in_memory().unwrap());
    create(&source, "First", 11);
    create(&source, "NewDb", 33);
    create(&source, "Last", 22);
    let images = source.instance().export_user_db_snapshots().unwrap();
    let dir = std::env::temp_dir().join(format!("pql-batch-{}", std::process::id()));
    for disk in [false, true] {
        let engine = Engine::new(if disk {
            Instance::open_dir(&dir).unwrap()
        } else {
            Instance::in_memory().unwrap()
        });
        create(&engine, "First", 1);
        create(&engine, "Last", 2);
        let target = engine.instance();
        let install = |items: &[(String, Vec<u8>)]| target.restore_user_db_snapshots(items);
        let unchanged = || {
            check(&engine, "First", 1);
            check(&engine, "Last", 2);
            assert!(target.resolve_database_name("NewDb").unwrap().is_none());
        };
        let mut broken = images.clone();
        broken.last_mut().unwrap().1.truncate(120);
        assert!(install(&broken).is_err());
        unchanged();
        let reader = engine.open_session("Last", "sa").unwrap();
        assert_eq!(install(&images).unwrap_err().number, 3101);
        drop(reader);
        unchanged();
        if disk {
            let master = rusqlite::Connection::open(dir.join("master.db")).unwrap();
            master.execute_batch("CREATE TRIGGER fail_last BEFORE UPDATE ON __master_storage
                WHEN OLD.storage_key='last' BEGIN SELECT RAISE(ABORT,'late mapping failure'); END").unwrap();
            let error = install(&images).unwrap_err();
            assert!(error.message.contains("late mapping failure"), "{error}");
            unchanged();
            master.execute_batch("DROP TRIGGER fail_last").unwrap();
            let reopened = Engine::new(Instance::open_dir(&dir).unwrap());
            check(&reopened, "First", 1);
            check(&reopened, "Last", 2);
            assert!(reopened.instance().resolve_database_name("NewDb").unwrap().is_none());
        }
        install(&images).unwrap();
        check(&engine, "First", 11);
        check(&engine, "Last", 22);
        check(&engine, "NewDb", 33);
    }
    let restarted = Engine::new(Instance::open_dir(&dir).unwrap());
    check(&restarted, "First", 11);
    check(&restarted, "Last", 22);
    check(&restarted, "NewDb", 33);
    drop(restarted);
    fs::remove_dir_all(dir).unwrap();
}
