use super::*;

const ID: &str = "01935e70-41bf-7000-a111-123456789012";

pub(crate) fn fixture() -> (tempfile::TempDir, Request, Connection) {
    let (home, _) = crate::channels::tests::fixture();
    let db = Connection::open(home.path().join("state_5.sqlite")).unwrap();
    db.execute_batch(&format!("CREATE TABLE threads(id TEXT PRIMARY KEY, model_provider TEXT, history_mode TEXT, model TEXT, rollout_path TEXT, cwd TEXT, updated_at INTEGER, title TEXT);
        INSERT INTO threads VALUES ('{ID}', 'gone', 'paginated', 'm', 'session.jsonl', '/work', 100, 'private'),
                                   ('other', 'gone', 'legacy', NULL, 'other.jsonl', '/', 1, 'other');")).unwrap();
    (
        home,
        Request {
            session_id: ID.into(),
            expected_source_provider: "gone".into(),
            target_provider: "openai".into(),
        },
        db,
    )
}

fn snapshot(db: &Connection) -> Vec<Vec<rusqlite::types::Value>> {
    let mut query = db.prepare("SELECT * FROM threads ORDER BY id").unwrap();
    let count = query.column_count();
    query
        .query_map([], |row| (0..count).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn migrates_only_selected_provider_in_active_database_and_preserves_files() {
    let (dir, request, db) = fixture();
    let home = dir.path();
    let path = home.join("state_5.sqlite");
    fs::create_dir(home.join("sqlite")).unwrap();
    let stale = home.join("sqlite/state_5.sqlite");
    fs::copy(&path, &stale).unwrap();
    Connection::open(&stale).unwrap().execute_batch("ALTER TABLE threads DROP COLUMN history_mode; UPDATE threads SET updated_at=0, model_provider='old'").unwrap();
    fs::write(home.join("session.jsonl"), "private").unwrap();
    let files = [
        "session.jsonl",
        "auth.json",
        "config.toml",
        "sqlite/state_5.sqlite",
    ];
    let read_files = || files.map(|name| fs::read(home.join(name)).unwrap());
    let original = read_files();
    let info = inspect(home, ID).unwrap();
    assert_eq!(info["sourceProvider"], "gone");
    assert_eq!(info["model"], "m");
    assert_eq!(info["sourceConfigured"], false);
    assert_eq!(info["supported"], true);
    assert!(info["reason"].is_null());
    assert!(
        info["targets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["providerId"] == "openai"
                && t["label"].as_str().unwrap().contains("当前登录的官方账号"))
    );
    let mut expected = snapshot(&db);
    expected[0][1] = "openai".to_string().into();
    request.preflight(home).unwrap();
    let result = request.migrate(home).unwrap();
    assert_eq!(result["status"], "migrated");
    let message = result["message"].as_str().unwrap();
    assert!(message.contains("从 gone 迁移到 openai"));
    assert!(message.contains("先打开一次该会话"));
    assert_eq!(snapshot(&db), expected);
    assert_eq!(original, read_files());
    let file = Path::new(result["backupPath"].as_str().unwrap());
    let record: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert!(record["timestamp"].is_number());
    assert_eq!(
        record,
        json!({"sessionId":ID, "databasePath":path, "sourceProvider":"gone", "targetProvider":"openai", "timestamp":record["timestamp"]})
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    fs::remove_file(home.join("auth.json")).unwrap();
    let info = inspect(home, ID).unwrap();
    assert_eq!(info["sourceConfigured"], true);
    assert_eq!(
        info["targets"],
        json!([{"providerId":"a","label":"A（a）"},{"providerId":"b.dot","label":"B（b.dot）"}])
    );
}

#[test]
fn only_available_configured_targets_and_one_logged_in_official_account() {
    let (dir, mut request, db) = fixture();
    let home = dir.path();
    fs::write(
        home.join("config.toml"),
        r#"
model_provider = "a"
[model_providers]
invalid = 42
[model_providers.a]
name = "A"
[model_providers.openai]
[model_providers.codey_router]
"#,
    )
    .unwrap();
    db.execute_batch("UPDATE threads SET model_provider='a'")
        .unwrap();
    request.expected_source_provider = "a".into();
    let info = inspect(home, ID).unwrap();
    assert_eq!(info["sourceConfigured"], true);
    assert_eq!(info["targets"].as_array().unwrap().len(), 1);
    assert_eq!(info["targets"][0]["providerId"], "openai");
    request.preflight(home).unwrap();
    fs::remove_file(home.join("auth.json")).unwrap();
    assert_eq!(inspect(home, ID).unwrap()["targets"], json!([]));
    for target in ["openai", "codey_router", "invalid"] {
        request.target_provider = target.into();
        assert!(request.preflight(home).is_err());
    }
}

#[test]
fn unsupported_history_never_changes_database() {
    for (sql, reason) in [
        ("UPDATE threads SET history_mode='legacy'", "legacy"),
        ("UPDATE threads SET history_mode='future'", "未知"),
        ("ALTER TABLE threads DROP COLUMN history_mode", "缺少"),
    ] {
        let (dir, request, db) = fixture();
        db.execute_batch(sql).unwrap();
        let path = dir.path().join("state_5.sqlite");
        let before = fs::read(&path).unwrap();
        let info = inspect(dir.path(), ID).unwrap();
        assert_eq!(info["supported"], false);
        assert!(info["reason"].as_str().unwrap().contains(reason));
        assert!(request.preflight(dir.path()).is_err());
        assert_eq!(request.migrate(dir.path()).unwrap()["status"], "refused");
        assert_eq!(before, fs::read(path).unwrap());
        assert!(!dir.path().join("backups_state").exists());
    }
}

#[test]
fn rejects_invalid_inputs_and_rechecks_source_and_configuration() {
    let (dir, mut request, db) = fixture();
    let home = dir.path();
    for id in ["", "../bad", "invalid", &Uuid::new_v4().to_string()] {
        assert!(inspect(home, id).is_err());
    }
    let original = snapshot(&db);
    for target in ["", "  ", "gone", "codey_router", "unknown"] {
        request.target_provider = target.into();
        assert!(request.preflight(home).is_err());
        assert_eq!(request.migrate(home).unwrap()["status"], "refused");
    }
    assert_eq!(snapshot(&db), original);
    request.target_provider = "a".into();
    request.preflight(home).unwrap();
    db.execute_batch("UPDATE threads SET model_provider='b.dot'")
        .unwrap();
    let changed = snapshot(&db);
    assert_eq!(request.migrate(home).unwrap()["status"], "refused");
    request.expected_source_provider = "b.dot".into();
    request.preflight(home).unwrap();
    fs::write(home.join("config.toml"), "").unwrap();
    assert_eq!(request.migrate(home).unwrap()["status"], "refused");
    assert_eq!(snapshot(&db), changed);
    fs::write(home.join("config.toml"), "[").unwrap();
    assert!(inspect(home, ID).is_err());
}

#[test]
fn preflight_does_not_create_writer_locks() {
    let (dir, request, _) = fixture();
    request.preflight(dir.path()).unwrap();
    assert!(!dir.path().join("thread-writer-locks").exists());
}

#[test]
fn only_post_stop_migration_probes_writer_and_coordination_locks() {
    let (dir, request, db) = fixture();
    let before = snapshot(&db);
    let locks = dir.path().join("thread-writer-locks");
    fs::create_dir(&locks).unwrap();
    for (name, reason) in [
        (format!("{ID}.lock"), "另一个 Codex 进程"),
        (".coordination.lock".into(), "协调会话写入"),
    ] {
        let file = File::create(locks.join(name)).unwrap();
        file.try_lock().unwrap();
        request.preflight(dir.path()).unwrap();
        let result = request.migrate(dir.path()).unwrap();
        assert_eq!(result["status"], "refused");
        assert!(result["message"].as_str().unwrap().contains(reason));
        assert_eq!(before, snapshot(&db));
    }
    assert_eq!(request.migrate(dir.path()).unwrap()["status"], "migrated");
}

#[test]
fn rollback_on_update_error_wrong_count_or_readback_mismatch() {
    for trigger in [
        "BEFORE UPDATE ON threads BEGIN SELECT RAISE(ABORT,'failed'); END",
        "BEFORE UPDATE ON threads BEGIN SELECT RAISE(IGNORE); END",
        "AFTER UPDATE ON threads BEGIN UPDATE threads SET model_provider='wrong'; END",
    ] {
        let (dir, request, db) = fixture();
        db.execute_batch(&format!("CREATE TRIGGER sabotage {trigger}"))
            .unwrap();
        let before = snapshot(&db);
        assert!(request.migrate(dir.path()).is_err());
        assert_eq!(snapshot(&db), before);
    }
}

#[test]
fn busy_database_times_out_and_backup_failure_prevents_write() {
    let (dir, request, db) = fixture();
    let before = snapshot(&db);
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let start = std::time::Instant::now();
    assert!(request.migrate(dir.path()).is_err());
    assert!(start.elapsed() < Duration::from_secs(6));
    db.execute_batch("ROLLBACK").unwrap();
    fs::write(dir.path().join("backups_state"), "").unwrap();
    assert!(
        request
            .migrate(dir.path())
            .unwrap_err()
            .to_string()
            .contains("备份")
    );
    assert_eq!(before, snapshot(&db));
}

#[test]
fn backup_retention_only_prunes_migration_records() {
    let (dir, request, _) = fixture();
    let root = dir
        .path()
        .join("backups_state/codey-session-provider-migrate");
    fs::create_dir_all(&root).unwrap();
    for i in 0..51 {
        fs::write(root.join(format!("{i}-{ID}.json")), "").unwrap();
    }
    fs::write(root.join("other.json"), "").unwrap();
    request.migrate(dir.path()).unwrap();
    assert_eq!(fs::read_dir(&root).unwrap().count(), 51);
    assert!(!root.join(format!("1-{ID}.json")).exists());
    assert!(root.join(format!("2-{ID}.json")).exists());
    assert!(root.join("other.json").exists());
}
