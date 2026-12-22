use super::*;

#[test]
fn legacy_store_without_new_columns_migrates_additively() {
    let (f, v) = Fixture::configured();
    f.append(vec![
        dir(1, 0, "docs"),
        file(2, 1, "a.txt", f.info(b"hello", None)),
    ]);
    v.sync_now().unwrap();
    v.lock().unwrap();
    drop(v);

    // A store from before this feature: no sync_folders, no config.last_sync_at_ms.
    {
        let db = f.db();
        db.execute_batch("DROP TABLE sync_folders").unwrap();
        db.execute_batch("ALTER TABLE config DROP COLUMN last_sync_at_ms")
            .unwrap();
        assert_eq!(
            db.query_row("SELECT url FROM config", [], |r| r.get::<_, String>(0))
                .unwrap(),
            URL
        );
    }

    let v = f.open();
    v.unlock_with_recovery_key(SECRETS.2.to_text().to_string())
        .unwrap();
    // Rows intact...
    let names: Vec<String> = v
        .list_children(ROOT_ID.into(), ssync_core::SortKey::Name, false, 0, 100)
        .unwrap()
        .into_iter()
        .map(|n| n.name)
        .collect();
    assert!(names.contains(&"docs".to_string()));
    // ...and the additive schema is back.
    {
        let db = f.db();
        let tables: i64 = db
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name='sync_folders'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
        let cols: Vec<String> = db
            .prepare("PRAGMA table_info(config)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(cols.iter().any(|c| c == "last_sync_at_ms"));
    }
    // New APIs work on the upgraded store.
    v.sync_now().unwrap();
    assert!(v.vault_status().unwrap().last_sync_at_ms.is_some());
}
