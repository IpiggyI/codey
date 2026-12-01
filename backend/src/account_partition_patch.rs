//! 渠道没有 ChatGPT 身份时，Codex 26.1120 从 `signed-out` 分区读取界面状态。
//! shortcut: 启动前以最近会话的分区为来源，在官方账号与未登录分区间同步界面状态，旧版 JSON 仍并回共享状态;
//! ceiling: 最近会话未登录或标记为空时，只有一个官方账号才能确定目标分区; replace when: Codex 更改分区选择或存储格式。

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::value::{RawValue, to_raw_value};

use crate::pet_slim_patch::{
    GLOBAL_STATE_FILE, GLOBAL_STATE_SQLITE_FILE, open_global_state_sqlite, read_state,
};

const PARTITION_KEY: &str = "electron-account-renderer-state-v1";
const ATOM_STATE_KEY: &str = "electron-persisted-atom-state";
pub(crate) const DROPPED_PARTITIONS_FILE: &str = "codex-account-partitions-backup.json";

#[derive(Debug, Deserialize)]
struct AccountPartitions {
    owner: Option<String>,
    inactive: BTreeMap<String, Partition>,
}

#[derive(Debug, Deserialize)]
struct Partition {
    atoms: BTreeMap<String, Box<RawValue>>,
    globals: BTreeMap<String, Box<RawValue>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartitionMerge {
    /// 没有需要收回的分区状态。
    Absent,
    /// 已同步的全局项数、界面项数和备份的分区数。
    Merged {
        restored_globals: usize,
        restored_atoms: usize,
        backed_up_partitions: usize,
    },
    /// 当前账号为空且有多个账号分区，无法判断归属，不写文件。
    Ambiguous { partitions: usize },
}

enum Plan {
    Restore {
        partition: Option<Partition>,
        dropped: usize,
    },
    Ambiguous(usize),
}

pub fn merge(codex_home: &Path, backup_dir: &Path) -> Result<PartitionMerge> {
    let database = codex_home.join(GLOBAL_STATE_SQLITE_FILE);
    if database.try_exists()? {
        return merge_database(&database, backup_dir)
            .with_context(|| format!("收回 Codex 数据库账号分区失败：{}", database.display()));
    }
    let state_path = codex_home.join(GLOBAL_STATE_FILE);
    let backup_path = codex_home.join(format!("{GLOBAL_STATE_FILE}.bak"));
    let mut state = read_state(&state_path, &backup_path)?;
    let Some(raw) = state.remove(PARTITION_KEY) else {
        return Ok(PartitionMerge::Absent);
    };
    let partitions: AccountPartitions = serde_json::from_str(raw.get())
        .with_context(|| format!("解析 Codex 账号分区失败：{}", state_path.display()))?;
    let (partition, dropped) = match plan(partitions) {
        Plan::Ambiguous(partitions) => return Ok(PartitionMerge::Ambiguous { partitions }),
        Plan::Restore { partition, dropped } => (partition, dropped),
    };
    if dropped > 0 {
        let destination = backup_dir.join(DROPPED_PARTITIONS_FILE);
        crate::fs_util::atomic_write_private(&destination, raw.get().as_bytes())
            .with_context(|| format!("备份 Codex 账号分区失败：{}", destination.display()))?;
    }
    let outcome = PartitionMerge::Merged {
        restored_globals: partition.as_ref().map_or(0, |part| part.globals.len()),
        restored_atoms: partition.as_ref().map_or(0, |part| part.atoms.len()),
        backed_up_partitions: dropped,
    };
    if let Some(partition) = partition {
        restore_partition(&mut state, partition)?;
    }
    write_state(&state, &state_path, &backup_path)?;
    Ok(outcome)
}

const OWNER_KEY: &str = "electron-renderer-content-owner";
const SIGNED_OUT: &str = "signed-out";
const ATOMS_PREFIX: &str = "electron-owner-atoms:";

fn merge_database(path: &Path, backup_dir: &Path) -> Result<PartitionMerge> {
    let mut conn = open_global_state_sqlite(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let marker: Option<String> = tx
        .query_row(
            "SELECT value FROM settings WHERE scope='global' AND key=?1",
            [OWNER_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let owner = marker
        .as_deref()
        .map(serde_json::from_str::<Option<String>>)
        .transpose()?
        .flatten();
    let (source, destination) = match owner.filter(|owner| owner != SIGNED_OUT) {
        Some(owner) => (owner, SIGNED_OUT.to_owned()),
        None => {
            let mut owners = std::collections::BTreeSet::new();
            let mut stmt = tx.prepare("SELECT DISTINCT scope, CASE WHEN scope='global' THEN key ELSE '' END FROM settings
                WHERE scope GLOB 'electron-owner-atoms:*' OR (scope='global' AND key GLOB 'electron-owner-value:*:*')")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let scope: String = row.get(0)?;
                let key: String = row.get(1)?;
                if let Some(id) = scope
                    .strip_prefix(ATOMS_PREFIX)
                    .or_else(|| key.rsplit_once(':').map(|(_, id)| id))
                    && id != SIGNED_OUT
                {
                    owners.insert(id.to_owned());
                }
            }
            match owners.len() {
                0 => return Ok(PartitionMerge::Absent),
                1 => (SIGNED_OUT.to_owned(), owners.pop_first().unwrap()),
                partitions => return Ok(PartitionMerge::Ambiguous { partitions }),
            }
        }
    };
    // 比较两个分区的完整快照，来源分区中已取消的置顶也要从目标分区移除。
    let mut stmt = tx.prepare(
        "WITH source(scope,key,value) AS (
             SELECT ?1,key,value FROM settings WHERE scope=?2
             UNION ALL SELECT scope,substr(key,1,length(key)-length(?3)) || ?4,value
             FROM settings WHERE scope='global' AND key GLOB 'electron-owner-value:*' AND substr(key,-length(?3))=?3
         ), dest AS (
             SELECT * FROM settings WHERE scope=?1 OR (scope='global' AND key GLOB 'electron-owner-value:*' AND substr(key,-length(?4))=?4)
         ), keys AS (SELECT scope,key FROM source UNION SELECT scope,key FROM dest)
         SELECT keys.scope,keys.key,source.value,dest.value FROM keys
         LEFT JOIN source USING(scope,key) LEFT JOIN dest USING(scope,key) WHERE source.value IS NOT dest.value",
    )?;
    let mut changes = Vec::new();
    let mut replaced = BTreeMap::<String, BTreeMap<String, String>>::new();
    let mut rows = stmt.query(params![
        format!("{ATOMS_PREFIX}{destination}"),
        format!("{ATOMS_PREFIX}{source}"),
        format!(":{source}"),
        format!(":{destination}")
    ])?;
    while let Some(row) = rows.next()? {
        let scope: String = row.get(0)?;
        let key: String = row.get(1)?;
        if let Some(old) = row.get::<_, Option<String>>(3)? {
            replaced
                .entry(scope.clone())
                .or_default()
                .insert(key.clone(), old);
        }
        changes.push((scope, key, row.get::<_, Option<String>>(2)?));
    }
    drop(rows);
    drop(stmt);
    if changes.is_empty() {
        return Ok(PartitionMerge::Absent);
    }
    if !replaced.is_empty() {
        crate::fs_util::atomic_write_private(
            &backup_dir.join(DROPPED_PARTITIONS_FILE),
            &serde_json::to_vec(&replaced)?,
        )?;
    }
    let globals = changes
        .iter()
        .filter(|(scope, _, _)| scope == "global")
        .count();
    let atoms = changes.len() - globals;
    for (scope, key, value) in changes {
        if let Some(value) = value {
            tx.execute("INSERT INTO settings(scope,key,value) VALUES (?1,?2,?3) ON CONFLICT(scope,key) DO UPDATE SET value=excluded.value", params![scope,key,value])?;
        } else {
            tx.execute(
                "DELETE FROM settings WHERE scope=?1 AND key=?2",
                params![scope, key],
            )?;
        }
    }
    tx.commit()?;
    Ok(PartitionMerge::Merged {
        restored_globals: globals,
        restored_atoms: atoms,
        backed_up_partitions: usize::from(!replaced.is_empty()),
    })
}

/// 当前账号不为空时，共享状态已经属于该账号，其余分区都不放回。
fn plan(partitions: AccountPartitions) -> Plan {
    let AccountPartitions {
        owner,
        mut inactive,
    } = partitions;
    if let Some(owner) = owner {
        inactive.remove(&owner);
        return Plan::Restore {
            partition: None,
            dropped: inactive.len(),
        };
    }
    match inactive.len() {
        0 | 1 => Plan::Restore {
            partition: inactive.into_values().next(),
            dropped: 0,
        },
        count => Plan::Ambiguous(count),
    }
}

/// 分区里的界面状态覆盖共享状态中的同名项；Codex 收进分区时已排除与账号无关的项。
fn restore_partition(
    state: &mut BTreeMap<String, Box<RawValue>>,
    partition: Partition,
) -> Result<()> {
    let mut atoms: BTreeMap<String, Box<RawValue>> = match state.get(ATOM_STATE_KEY) {
        Some(raw) => serde_json::from_str(raw.get()).context("解析 Codex 界面状态失败")?,
        None => BTreeMap::new(),
    };
    atoms.extend(partition.atoms);
    state.insert(ATOM_STATE_KEY.to_string(), to_raw_value(&atoms)?);
    state.extend(partition.globals);
    Ok(())
}

fn write_state(
    state: &BTreeMap<String, Box<RawValue>>,
    state_path: &Path,
    backup_path: &Path,
) -> Result<()> {
    let bytes = serde_json::to_vec(state)?;
    crate::fs_util::atomic_write_private(state_path, &bytes)
        .with_context(|| format!("更新 Codex 全局状态失败：{}", state_path.display()))?;
    crate::fs_util::atomic_write_private(backup_path, &bytes)
        .with_context(|| format!("更新 Codex 备份全局状态失败：{}", backup_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn write_global_state(home: &Path, state: &str) -> std::path::PathBuf {
        let path = home.join(GLOBAL_STATE_FILE);
        std::fs::write(&path, state).unwrap();
        path
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn snapshot(conn: &rusqlite::Connection) -> BTreeMap<(String, String), String> {
        let mut stmt = conn
            .prepare("SELECT scope,key,value FROM settings ORDER BY scope,key")
            .unwrap();
        stmt.query_map([], |row| {
            Ok((
                (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()
        .unwrap()
    }

    #[test]
    fn mirrors_relay_changes_into_the_only_official_owner() {
        for marker in [r#""signed-out""#, "null"] {
            let home = tempfile::tempdir().unwrap();
            let backups = tempfile::tempdir().unwrap();
            let conn =
                rusqlite::Connection::open(home.path().join(GLOBAL_STATE_SQLITE_FILE)).unwrap();
            conn.execute_batch(r#"CREATE TABLE settings(scope TEXT, key TEXT, value TEXT NOT NULL, PRIMARY KEY(scope,key));
                INSERT INTO settings VALUES
                ('global','electron-owner-value:electron-saved-workspace-roots:signed-out','["relay"]'),
                ('global','electron-owner-value:electron-saved-workspace-roots:owner-a','["old"]'),
                ('electron-owner-atoms:signed-out','last_completed_onboarding','5'),
                ('electron-owner-atoms:owner-a','obsolete','true'),('atom','shared','42');"#).unwrap();
            conn.execute(
                "INSERT INTO settings VALUES ('global',?1,?2)",
                params![OWNER_KEY, marker],
            )
            .unwrap();
            let mut expected = snapshot(&conn);
            let owner_scope = "electron-owner-atoms:owner-a";
            let owner_roots = "electron-owner-value:electron-saved-workspace-roots:owner-a";
            expected.remove(&(owner_scope.into(), "obsolete".into()));
            expected.insert(
                (owner_scope.into(), "last_completed_onboarding".into()),
                "5".into(),
            );
            expected.insert(("global".into(), owner_roots.into()), r#"["relay"]"#.into());
            assert_eq!(
                merge(home.path(), backups.path()).unwrap(),
                PartitionMerge::Merged {
                    restored_globals: 1,
                    restored_atoms: 2,
                    backed_up_partitions: 1
                }
            );
            assert_eq!(snapshot(&conn), expected);
            assert_eq!(
                read_json(&backups.path().join(DROPPED_PARTITIONS_FILE)),
                json!({"global":{(owner_roots):r#"["old"]"#},(owner_scope):{"obsolete":"true"}})
            );
        }
    }

    #[test]
    fn mirrors_only_the_last_owner_into_signed_out_before_launch() {
        for legacy in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let backups = tempfile::tempdir().unwrap();
            let json = home.path().join(GLOBAL_STATE_FILE);
            if legacy {
                std::fs::write(&json, b"legacy bytes").unwrap();
            }
            let conn =
                rusqlite::Connection::open(home.path().join(GLOBAL_STATE_SQLITE_FILE)).unwrap();
            conn.execute_batch(r#"CREATE TABLE settings(scope TEXT, key TEXT, value TEXT NOT NULL, PRIMARY KEY(scope,key));
                PRAGMA user_version=1;
                INSERT INTO settings VALUES
                ('global','electron-renderer-content-owner','"owner-a"'),
                ('global','electron-owner-value:electron-saved-workspace-roots:owner-a','["root"]'),
                ('global','electron-owner-value:electron-saved-workspace-roots:signed-out','[]'),
                ('global','local-projects','{"sample":1}'),('global','pinned-thread-ids','["pin"]'),
                ('electron-owner-atoms:owner-a','last_completed_onboarding','5'),
                ('electron-owner-atoms:owner-b','last_completed_onboarding','3'),
                ('electron-owner-atoms:signed-out','obsolete','true'),('atom','shared','42');"#).unwrap();
            let mut expected = snapshot(&conn);
            expected.remove(&("electron-owner-atoms:signed-out".into(), "obsolete".into()));
            expected.insert(
                (
                    "electron-owner-atoms:signed-out".into(),
                    "last_completed_onboarding".into(),
                ),
                "5".into(),
            );
            expected.insert(
                (
                    "global".into(),
                    "electron-owner-value:electron-saved-workspace-roots:signed-out".into(),
                ),
                r#"["root"]"#.into(),
            );
            assert!(matches!(
                merge(home.path(), backups.path()).unwrap(),
                PartitionMerge::Merged {
                    backed_up_partitions: 1,
                    ..
                }
            ));
            assert_eq!(snapshot(&conn), expected);
            let backup = read_json(&backups.path().join(DROPPED_PARTITIONS_FILE));
            assert_eq!(
                backup["electron-owner-atoms:signed-out"]["obsolete"],
                "true"
            );
            assert_eq!(
                backup["global"]["electron-owner-value:electron-saved-workspace-roots:signed-out"],
                "[]"
            );
            assert_eq!(
                merge(home.path(), backups.path()).unwrap(),
                PartitionMerge::Absent
            );
            conn.execute(
                "UPDATE settings SET value=?1 WHERE key=?2",
                params![r#""signed-out""#, OWNER_KEY],
            )
            .unwrap();
            let before = snapshot(&conn);
            assert_eq!(
                merge(home.path(), backups.path()).unwrap(),
                PartitionMerge::Ambiguous { partitions: 2 }
            );
            assert_eq!(snapshot(&conn), before);
            if legacy {
                assert_eq!(std::fs::read(json).unwrap(), b"legacy bytes");
            } else {
                assert!(!json.exists());
            }
        }
    }

    #[test]
    fn restores_the_only_partition_when_codex_parked_it_without_an_account() {
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let path = write_global_state(
            home.path(),
            r#"{"keep":1,"electron-persisted-atom-state":{"agnostic":true,"last_completed_onboarding":5},
            "electron-account-renderer-state-v1":{"owner":null,"inactive":{"hash-a":{
              "atoms":{"last_completed_onboarding":1,"pinned":["x"]},
              "globals":{"local-projects":{"p1":{"name":"codey"}},"note":"\ud800"}}}}}"#,
        );

        let outcome = merge(home.path(), backups.path()).unwrap();

        assert_eq!(
            outcome,
            PartitionMerge::Merged {
                restored_globals: 2,
                restored_atoms: 2,
                backed_up_partitions: 0,
            }
        );
        // `Value` rejects lone surrogates, so check the raw escape before parsing the rest.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains(r#""note":"\ud800""#));
        let state: Value = serde_json::from_str(&raw.replace(r"\ud800", "surrogate")).unwrap();
        assert!(state.get(PARTITION_KEY).is_none());
        assert_eq!(state["keep"], 1);
        assert_eq!(state["local-projects"]["p1"]["name"], "codey");
        assert_eq!(
            state[ATOM_STATE_KEY],
            json!({"agnostic":true,"last_completed_onboarding":1,"pinned":["x"]})
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            std::fs::read(home.path().join(format!("{GLOBAL_STATE_FILE}.bak"))).unwrap()
        );
        assert!(!backups.path().join(DROPPED_PARTITIONS_FILE).exists());
    }

    #[test]
    fn drops_the_key_but_keeps_the_owner_state_and_backs_up_other_accounts() {
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let partitions = r#"{"owner":"hash-a","inactive":{"hash-b":{"atoms":{"b":1},"globals":{"local-projects":{}}}}}"#;
        let path = write_global_state(
            home.path(),
            &format!(
                r#"{{"local-projects":{{"p1":{{}}}},"electron-persisted-atom-state":{{"a":1}},"{PARTITION_KEY}":{partitions}}}"#
            ),
        );

        let outcome = merge(home.path(), backups.path()).unwrap();

        assert_eq!(
            outcome,
            PartitionMerge::Merged {
                restored_globals: 0,
                restored_atoms: 0,
                backed_up_partitions: 1,
            }
        );
        assert_eq!(
            read_json(&path),
            json!({"local-projects":{"p1":{}},"electron-persisted-atom-state":{"a":1}})
        );
        assert_eq!(
            std::fs::read_to_string(backups.path().join(DROPPED_PARTITIONS_FILE)).unwrap(),
            partitions
        );
    }

    #[test]
    fn leaves_state_untouched_without_a_partition_or_with_ambiguous_partitions() {
        let ambiguous = format!(
            r#"{{"{PARTITION_KEY}":{{"owner":null,"inactive":{{"a":{{"atoms":{{}},"globals":{{}}}},"b":{{"atoms":{{}},"globals":{{}}}}}}}}}}"#
        );
        for (original, expected) in [
            (r#"{"keep":1}"#.to_string(), PartitionMerge::Absent),
            (ambiguous, PartitionMerge::Ambiguous { partitions: 2 }),
        ] {
            let home = tempfile::tempdir().unwrap();
            let backups = tempfile::tempdir().unwrap();
            let path = write_global_state(home.path(), &original);

            assert_eq!(merge(home.path(), backups.path()).unwrap(), expected);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            assert!(
                !home
                    .path()
                    .join(format!("{GLOBAL_STATE_FILE}.bak"))
                    .exists()
            );
        }
    }

    #[test]
    fn reads_the_backup_when_the_primary_state_is_corrupt() {
        let home = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let path = write_global_state(home.path(), "{broken");
        std::fs::write(
            home.path().join(format!("{GLOBAL_STATE_FILE}.bak")),
            format!(
                r#"{{"{PARTITION_KEY}":{{"owner":null,"inactive":{{"a":{{"atoms":{{}},"globals":{{"local-projects":{{"p":1}}}}}}}}}}}}"#
            ),
        )
        .unwrap();

        merge(home.path(), backups.path()).unwrap();

        assert_eq!(
            read_json(&path),
            json!({"local-projects":{"p":1},"electron-persisted-atom-state":{}})
        );
    }
}
