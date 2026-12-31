use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{Value, json};

use crate::{channels, fs_util, session_transfer, sqlite_util, uuid::Uuid};

#[cfg(test)]
pub(crate) mod tests;

#[derive(Clone)]
pub(crate) struct Request {
    pub session_id: String,
    pub expected_source_provider: String,
    pub target_provider: String,
}

struct Thread {
    source: String,
    model: Option<String>,
    reason: Option<&'static str>,
}

fn validate_id(id: &str) -> Result<()> {
    ensure!(
        Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id),
        "会话 ID 无效"
    );
    Ok(())
}

fn database(home: &Path, flags: OpenFlags) -> Result<(PathBuf, Connection)> {
    let path = session_transfer::active_thread_database(home)?.context("未找到在用的会话索引")?;
    let db = Connection::open_with_flags(&path, flags)?;
    db.busy_timeout(Duration::from_secs(2))?;
    Ok((path, db))
}

fn thread(db: &Connection, id: &str) -> Result<Thread> {
    let columns = sqlite_util::table_columns(db, "threads")?;
    let history = if columns.contains("history_mode") {
        "history_mode"
    } else {
        "NULL"
    };
    let model = if columns.contains("model") {
        "model"
    } else {
        "NULL"
    };
    db.query_row(
        &format!("SELECT model_provider, {model}, {history} FROM threads WHERE id = ?1"),
        [id],
        |row| {
            let reason = match row.get_ref(2)?.as_str().ok() {
                Some("paginated") => None,
                Some("legacy") => Some("旧版历史模式（legacy）迁移后会话将无法打开"),
                _ if history == "NULL" => Some("会话索引缺少 history_mode 列，无法安全迁移"),
                _ => Some("未知的会话历史模式，仅支持 paginated"),
            };
            Ok(Thread {
                source: row.get(0)?,
                model: row.get(1)?,
                reason,
            })
        },
    )
    .optional()?
    .context("在用的会话索引中没有该会话")
}

pub(crate) fn inspect(home: &Path, id: &str) -> Result<Value> {
    validate_id(id)?;
    let (_, db) = database(home, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let row = thread(&db, id)?;
    let mut providers = channels::migration_providers(home)?;
    let configured = providers.remove(&row.source).is_some() || row.source == "openai";
    let targets = providers
        .into_iter()
        .map(|(id, label)| json!({"providerId":id, "label":label}))
        .collect::<Vec<_>>();
    Ok(
        json!({"status":"ok", "sessionId":id, "sourceProvider":row.source,
        "sourceConfigured":configured, "model":row.model, "supported":row.reason.is_none(),
        "reason":row.reason, "targets":targets}),
    )
}

impl Request {
    fn validate(&self, home: &Path, db: &Connection) -> Result<()> {
        let row = thread(db, &self.session_id)?;
        if let Some(reason) = row.reason {
            anyhow::bail!(reason);
        }
        ensure!(
            row.source == self.expected_source_provider,
            "会话供应商已变化，请重新确认"
        );
        ensure!(
            !self.target_provider.trim().is_empty(),
            "目标供应商不能为空"
        );
        ensure!(
            row.source != self.target_provider,
            "目标供应商与当前供应商相同"
        );
        ensure!(
            channels::migration_providers(home)?.contains_key(&self.target_provider),
            "目标供应商不可用"
        );
        Ok(())
    }

    pub(crate) fn preflight(&self, home: &Path) -> Result<()> {
        validate_id(&self.session_id)?;
        let (_, db) = database(home, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        // 桌面端打开会话时会持有写入锁，停止后才能判断是否还有其他写入者。
        self.validate(home, &db)
    }

    fn lock_writer(&self, home: &Path) -> Result<File> {
        let dir = home.join("thread-writer-locks");
        fs::create_dir_all(&dir)?;
        let coordination = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(".coordination.lock"))?;
        coordination
            .try_lock()
            .context("Codex 正在协调会话写入，请稍后重试")?;
        // 持有协调锁期间不会有新写入者，只需探测现有会话锁。
        match File::options()
            .read(true)
            .write(true)
            .open(dir.join(format!("{}.lock", self.session_id)))
        {
            Ok(file) => file
                .try_lock()
                .context("另一个 Codex 进程（例如命令行）正在占用该会话，请退出该进程后重试")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(coordination)
    }

    fn backup(&self, home: &Path, path: &Path) -> Result<PathBuf> {
        let dir = home.join("backups_state/codey-session-provider-migrate");
        fs::create_dir_all(&dir)?;
        fs_util::ensure_managed_non_symlink_path(home, &dir)?;
        #[cfg(windows)]
        fs_util::restrict_directory_to_current_user(&dir)?;
        let time = fs_util::timestamp_millis();
        let file = dir.join(format!("{time}-{}.json", Uuid::new_v4()));
        let data = json!({"sessionId":self.session_id, "databasePath":path,
            "sourceProvider":self.expected_source_provider, "targetProvider":self.target_provider, "timestamp":time});
        fs_util::atomic_write_private(&file, &serde_json::to_vec(&data)?)?;
        let mut previous = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path != file
                && path.extension().is_some_and(|ext| ext == "json")
                && let Some((stamp, id)) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.split_once('-'))
                && let Ok(stamp) = stamp.parse::<u128>()
                && Uuid::parse_str(id).is_ok()
            {
                previous.push((stamp, path));
            }
        }
        previous.sort_unstable();
        for (_, path) in previous.iter().rev().skip(49) {
            fs::remove_file(path)?;
        }
        Ok(file)
    }

    pub(crate) fn report(&self, status: &str, message: &str, backup: Option<&Path>) -> Value {
        json!({"status":status, "message":message, "sessionId":self.session_id,
            "sourceProvider":self.expected_source_provider, "targetProvider":self.target_provider,
            "backupPath":backup})
    }

    pub(crate) fn migrate(&self, home: &Path) -> Result<Value> {
        validate_id(&self.session_id)?;
        let _coordination = match self.lock_writer(home) {
            Ok(lock) => lock,
            Err(error) => return Ok(self.report("refused", &error.to_string(), None)),
        };
        let (path, mut db) = database(home, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("无法锁定会话索引，请稍后重试")?;
        if let Err(error) = self.validate(home, &tx) {
            return Ok(self.report("refused", &error.to_string(), None));
        }
        let backup = self.backup(home, &path).context("备份会话供应商信息失败")?;
        let changed = tx
            .execute(
                "UPDATE threads SET model_provider = ?1 WHERE id = ?2 AND model_provider = ?3",
                [
                    &self.target_provider,
                    &self.session_id,
                    &self.expected_source_provider,
                ],
            )
            .context("更新会话供应商失败")?;
        ensure!(changed == 1, "更新的会话数量异常");
        ensure!(
            thread(&tx, &self.session_id)?.source == self.target_provider,
            "会话供应商写入核对失败"
        );
        tx.commit().context("提交会话供应商迁移失败")?;
        let message = format!(
            "会话供应商已从 {} 迁移到 {}。请先打开一次该会话。",
            self.expected_source_provider, self.target_provider
        );
        Ok(self.report("migrated", &message, Some(&backup)))
    }
}
