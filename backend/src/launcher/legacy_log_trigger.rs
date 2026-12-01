use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::json;

pub(super) fn uninstall(home: &Path) {
    for directory in [home, &home.join("sqlite")] {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                log_failure(directory, error);
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    log_failure(directory, error);
                    continue;
                }
            };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("logs_") || !name.ends_with(".sqlite") {
                continue;
            }
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_file() => {
                    if let Err(error) = drop_trigger(&path) {
                        log_failure(&path, error);
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => log_failure(&path, error),
            }
        }
    }
}

fn drop_trigger(path: &Path) -> rusqlite::Result<()> {
    let flags = OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | flags)?;
    db.busy_timeout(Duration::from_secs(5))?;
    let installed = db
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND name = 'block_log_inserts'",
            [],
            |_| Ok(()),
        )
        .optional()?;
    if installed.is_some() {
        drop(db);
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | flags)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("DROP TRIGGER IF EXISTS block_log_inserts;")?;
    }
    Ok(())
}

fn log_failure(path: &Path, error: impl std::fmt::Display) {
    crate::error_log::record_failure(
        "cleanup_failed",
        "uninstall_legacy_log_trigger",
        format!("卸载 Codex 日志写入触发器失败：{error}"),
        json!({"path": path}),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstalls_the_legacy_trigger_without_changing_other_databases() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        fs::create_dir(home.join("sqlite")).unwrap();
        fs::write(home.join("logs_0.sqlite"), b"invalid SQLite database").unwrap();
        let root_logs = home.join("logs_1.sqlite");
        let nested_logs = home.join("sqlite/logs_2.sqlite");
        let unguarded = home.join("logs_3.sqlite");
        let unrelated = home.join("state_5.sqlite");
        for path in [&root_logs, &nested_logs, &unguarded, &unrelated] {
            let db = Connection::open(path).unwrap();
            db.execute_batch("CREATE TABLE logs (level TEXT); INSERT INTO logs VALUES ('INFO');")
                .unwrap();
            if path != &unguarded {
                db.execute_batch(
                    "CREATE TRIGGER block_log_inserts BEFORE INSERT ON logs
                     BEGIN SELECT RAISE(IGNORE); END;",
                )
                .unwrap();
            }
        }
        let unguarded_before = fs::read(&unguarded).unwrap();
        let unrelated_before = fs::read(&unrelated).unwrap();
        let missing = home.join("logs_4.sqlite");
        assert!(drop_trigger(&missing).is_err());

        uninstall(home);
        uninstall(home);

        for path in [&root_logs, &nested_logs] {
            let db = Connection::open(path).unwrap();
            assert_eq!(
                db.execute("INSERT INTO logs VALUES ('TRACE')", []).unwrap(),
                1
            );
            let count: u32 = db
                .query_row("SELECT COUNT(*) FROM logs", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 2);
        }
        assert_eq!(fs::read(&unguarded).unwrap(), unguarded_before);
        assert_eq!(fs::read(&unrelated).unwrap(), unrelated_before);
        assert!(!missing.exists());
    }
}
