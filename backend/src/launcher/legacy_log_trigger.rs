use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::json;

pub(super) fn uninstall(home: &Path) {
    for directory in [home, &home.join("sqlite")] {
        let entries = match resolve_directory(directory).and_then(fs::read_dir) {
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

// NOFOLLOW 会拒绝路径中任意一级符号链接；先解析目录，让文件路径只剩最后一级需要保护。
#[cfg(unix)]
fn resolve_directory(directory: &Path) -> std::io::Result<PathBuf> {
    fs::canonicalize(directory)
}

// Windows 的 canonicalize 会返回 `\\?\` 路径，保持原路径。
#[cfg(not(unix))]
fn resolve_directory(directory: &Path) -> std::io::Result<PathBuf> {
    Ok(directory.to_path_buf())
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

    #[cfg(unix)]
    #[test]
    fn uninstalls_through_symlinked_directories_without_opening_symlinked_logs() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let real_home = temp.path().join("real-home");
        fs::create_dir_all(real_home.join("real-sqlite")).unwrap();
        symlink("real-sqlite", real_home.join("sqlite")).unwrap();
        let linked_home = temp.path().join("linked-home");
        symlink(&real_home, &linked_home).unwrap();

        let guard = |path: &Path| {
            let db = Connection::open(path).unwrap();
            db.execute_batch(
                "CREATE TABLE logs (level TEXT);
                 CREATE TRIGGER block_log_inserts BEFORE INSERT ON logs
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();
        };
        let root_logs = real_home.join("logs_1.sqlite");
        let nested_logs = real_home.join("real-sqlite/logs_2.sqlite");
        let target = temp.path().join("target.sqlite");
        for path in [&root_logs, &nested_logs, &target] {
            guard(path);
        }
        symlink(&target, real_home.join("logs_3.sqlite")).unwrap();
        let target_before = fs::read(&target).unwrap();

        uninstall(&linked_home);

        for path in [&root_logs, &nested_logs] {
            let db = Connection::open(path).unwrap();
            assert_eq!(
                db.execute("INSERT INTO logs VALUES ('TRACE')", []).unwrap(),
                1
            );
        }
        assert_eq!(fs::read(&target).unwrap(), target_before);
    }
}
