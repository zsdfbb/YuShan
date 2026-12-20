//! 旧 JSON → TOML 一次性迁移：`config.json` + `auth.json` → `config.toml`（凭证进 `[providers.<name>]`）；
//! `state.json` → `state.toml`。**幂等**：目标 `.toml` 已存在就跳过、不碰 `.json`；
//! 失败只产出诊断文案（由调用方落日志），绝不阻断启动。

use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Table, Value};

use crate::document::ConfigDocument;
use crate::paths::ConfigPaths;

/// 迁移结果：给调用方落日志的一行行诊断（正常路径为空）。
pub fn ensure_migrated(paths: &ConfigPaths) -> Vec<String> {
    let mut notes = Vec::new();
    migrate_config(paths, &mut notes);
    migrate_state(paths, &mut notes);
    notes
}

/// `config.toml` ← `config.json` + `auth.json`。
fn migrate_config(paths: &ConfigPaths, notes: &mut Vec<String>) {
    if paths.config.is_file() {
        return;
    }
    let cfg_json = paths.root.join("config.json");
    let auth_json = paths.root.join("auth.json");
    if !cfg_json.is_file() && !auth_json.is_file() {
        return;
    }

    let mut doc = DocumentMut::new();
    if cfg_json.is_file() {
        match read_json(&cfg_json) {
            Some(value) => json_into_table(value, doc.as_table_mut()),
            None => notes.push(format!(
                "migration: {} is not valid JSON — skipped its contents",
                cfg_json.display()
            )),
        }
    }
    if auth_json.is_file() {
        match read_json(&auth_json) {
            Some(value) => merge_providers(value, &mut doc),
            None => notes.push(format!(
                "migration: {} is not valid JSON — credentials not migrated",
                auth_json.display()
            )),
        }
    }

    let file = ConfigDocument::parse(&doc.to_string()).unwrap_or_else(|_| ConfigDocument::parse("").expect("空文档必能解析"));
    if let Err(e) = file.save(&paths.config) {
        notes.push(format!(
            "migration: could not write {} ({e}) — kept the old JSON files",
            paths.config.display()
        ));
        return;
    }
    for src in [cfg_json, auth_json] {
        if src.is_file() {
            backup(&src, notes);
        }
    }
}

/// `state.toml` ← `state.json`。
fn migrate_state(paths: &ConfigPaths, notes: &mut Vec<String>) {
    if paths.state.is_file() {
        return;
    }
    let src = paths.root.join("state.json");
    if !src.is_file() {
        return;
    }
    let Some(value) = read_json(&src) else {
        notes.push(format!(
            "migration: {} is not valid JSON — state not migrated",
            src.display()
        ));
        return;
    };
    let mut doc = DocumentMut::new();
    json_into_table(value, doc.as_table_mut());
    let file = ConfigDocument::parse(&doc.to_string()).unwrap_or_else(|_| ConfigDocument::parse("").expect("空文档必能解析"));
    if let Err(e) = file.save(&paths.state) {
        notes.push(format!(
            "migration: could not write {} ({e}) — kept the old state.json",
            paths.state.display()
        ));
        return;
    }
    backup(&src, notes);
}

/// 读 JSON 文件（`Err` / 畸形 ⇒ `None`，不 panic）。
fn read_json(path: &Path) -> Option<serde_json::Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// 把 `auth.json` 的 `{ provider → { api_base, api_key, model } }` 并进 `[providers.<name>]`；
/// 既有的 `[providers]` 表里的同名项被覆盖（auth.json 是凭证真值）。
fn merge_providers(auth: serde_json::Value, doc: &mut DocumentMut) {
    let Some(entries) = auth.as_object() else {
        return;
    };
    if !doc.contains_key("providers") {
        doc["providers"] = Item::Table(Table::new());
    }
    let Some(providers) = doc["providers"].as_table_mut() else {
        return;
    };
    for (name, entry) in entries {
        let mut tbl = Table::new();
        json_into_table(entry.clone(), &mut tbl);
        providers.insert(name, Item::Table(tbl));
    }
}

/// 把一份 JSON 值写进 `toml_edit` 表：对象 → 表、数组 → 数组、标量 → 值；`null` 丢弃（TOML 无 null）。
fn json_into_table(value: serde_json::Value, dst: &mut dyn toml_edit::TableLike) {
    let Some(map) = value.as_object() else {
        return;
    };
    for (key, val) in map {
        match json_to_item(val.clone()) {
            Some(item) => {
                dst.insert(key, item);
            }
            None => continue,
        }
    }
}

/// 单个 JSON 值 → `toml_edit::Item`；`null` 与不可表示者（无）返回 `None`。
fn json_to_item(value: serde_json::Value) -> Option<Item> {
    match value {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(b) => Some(Item::Value(Value::from(b))),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(Item::Value(Value::from(i)))
            } else {
                n.as_f64().map(|f| Item::Value(Value::from(f)))
            }
        }
        serde_json::Value::String(s) => Some(Item::Value(Value::from(s))),
        serde_json::Value::Array(items) => {
            let mut arr = toml_edit::Array::new();
            for it in items {
                if let Some(Item::Value(v)) = json_to_item(it) {
                    arr.push(v);
                }
            }
            Some(Item::Value(Value::Array(arr)))
        }
        serde_json::Value::Object(map) => {
            let mut tbl = Table::new();
            for (k, v) in map {
                if let Some(item) = json_to_item(v) {
                    tbl.insert(&k, item);
                }
            }
            Some(Item::Table(tbl))
        }
    }
}

/// 把旧文件改名成 `.bak`；已有 `.bak` 则加时间戳（**绝不覆盖旧备份**）。失败只落一条诊断。
fn backup(src: &Path, notes: &mut Vec<String>) {
    let mut dst = PathBuf::from(format!("{}.bak", src.display()));
    if dst.exists() {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        dst = PathBuf::from(format!("{}.bak.{ts}", src.display()));
    }
    if let Err(e) = std::fs::rename(src, &dst) {
        notes.push(format!(
            "migration: could not rename {} to {} ({e})",
            src.display(),
            dst.display()
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 进程内唯一临时根（含 `process::id()` + 原子序号）。
    fn unique_root(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ys_config_migrate_{tag}_{}_{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn paths_for(root: &Path) -> ConfigPaths {
        ConfigPaths::from_root(root.to_path_buf())
    }

    /// M1：首次迁移把 `config.json` + `auth.json` 合进 `config.toml` 并留 `.bak`；二次调用不写、不碰 `.json`。
    #[test]
    fn migrate_config_and_auth_once_then_idempotent() {
        let root = unique_root("cfg");
        let p = paths_for(&root);
        std::fs::write(
            root.join("config.json"),
            r#"{"sandbox":"rw","websearch":{"tavily_key":"tvly-old"},"mcpServers":{"tavily":{"type":"http"}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("auth.json"),
            r#"{"deepseek":{"api_base":"https://api.deepseek.com","api_key":"sk-1","model":"deepseek-chat"},"opencode-go":{"api_base":"https://x/v1","api_key":"sk-2","model":"glm-5.3"}}"#,
        )
        .unwrap();

        let notes = ensure_migrated(&p);
        assert!(notes.is_empty(), "正常路径不该有诊断：{notes:?}");
        assert!(p.config.is_file(), "config.toml 应被写出");
        assert!(!root.join("config.json").exists(), "config.json 应被改名");
        assert!(root.join("config.json.bak").is_file(), "应留 .bak");
        assert!(root.join("auth.json.bak").is_file(), "auth.json 也应留 .bak");

        let doc = ConfigDocument::load(&p.config);
        assert_eq!(doc.get_top_str("sandbox"), Some("rw"));
        assert_eq!(doc.get_str("websearch", "tavily_key"), Some("tvly-old"));
        assert_eq!(
            doc.get_str("providers", "deepseek").map(str::to_string),
            None,
            "providers 是表不是字符串"
        );
        let raw = std::fs::read_to_string(&p.config).unwrap();
        assert!(raw.contains("[providers.deepseek]"), "凭证应进 [providers.deepseek]：{raw}");
        assert!(raw.contains("api_key = \"sk-1\""), "凭证值应在：{raw}");
        assert!(raw.contains("[providers.\"opencode-go\"]") || raw.contains("[providers.opencode-go]"), "带 - 的 provider 名应在：{raw}");
        assert!(raw.contains("[mcpServers.tavily]"), "未知段应原样带过：{raw}");

        // 幂等：二次调用不动任何文件（把 .bak 的 mtime 记下来比对）。
        let mtime_before = std::fs::metadata(root.join("config.json.bak")).unwrap().modified().unwrap();
        let notes2 = ensure_migrated(&p);
        assert!(notes2.is_empty());
        let mtime_after = std::fs::metadata(root.join("config.json.bak")).unwrap().modified().unwrap();
        assert_eq!(mtime_before, mtime_after, "二次迁移不得碰 .bak");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 已有 `.bak` 时不覆盖它，改用带时间戳的新名。
    #[test]
    fn existing_bak_is_not_overwritten() {
        let root = unique_root("bak");
        let p = paths_for(&root);
        std::fs::write(root.join("config.json"), r#"{"sandbox":"ro"}"#).unwrap();
        std::fs::write(root.join("config.json.bak"), "old-backup-content").unwrap();

        let notes = ensure_migrated(&p);
        assert!(notes.is_empty());
        let old = std::fs::read_to_string(root.join("config.json.bak")).unwrap();
        assert_eq!(old, "old-backup-content", "旧备份不得被覆盖");
        let stamped: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("config.json.bak."))
            .collect();
        assert_eq!(stamped.len(), 1, "应有带时间戳的新备份：{stamped:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 半迁移：只有 `auth.json`（没有 `config.json`）也要能搬出 `[providers]`。
    #[test]
    fn auth_only_still_migrates_providers() {
        let root = unique_root("authonly");
        let p = paths_for(&root);
        std::fs::write(
            root.join("auth.json"),
            r#"{"deepseek":{"api_base":"https://api.deepseek.com","api_key":"sk-1","model":"m"}}"#,
        )
        .unwrap();
        let notes = ensure_migrated(&p);
        assert!(notes.is_empty(), "{notes:?}");
        let raw = std::fs::read_to_string(&p.config).unwrap();
        assert!(raw.contains("[providers.deepseek]"), "{raw}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `state.json` → `state.toml` 独立迁移，且同样幂等。
    #[test]
    fn migrate_state_separately() {
        let root = unique_root("state");
        let p = paths_for(&root);
        std::fs::write(
            root.join("state.json"),
            r#"{"last_active_provider":"deepseek","last_active_model":"m","theme":"nord"}"#,
        )
        .unwrap();
        let notes = ensure_migrated(&p);
        assert!(notes.is_empty(), "{notes:?}");
        assert!(p.state.is_file());
        let doc = ConfigDocument::load(&p.state);
        assert_eq!(doc.get_top_str("theme"), Some("nord"));
        assert_eq!(doc.get_top_str("last_active_provider"), Some("deepseek"));
        assert!(root.join("state.json.bak").is_file());
        assert!(!p.config.exists(), "只有 state.json 时不该凭空造 config.toml");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 目标 `.toml` 已存在 ⇒ 不迁移、不碰 `.json`（M1 的变异靶）。
    #[test]
    fn existing_toml_skips_migration() {
        let root = unique_root("skip");
        let p = paths_for(&root);
        std::fs::write(&p.config, "sandbox = \"rw\"\n").unwrap();
        std::fs::write(root.join("config.json"), r#"{"sandbox":"off"}"#).unwrap();
        let notes = ensure_migrated(&p);
        assert!(notes.is_empty());
        assert!(root.join("config.json").is_file(), "旧文件不得被动");
        let raw = std::fs::read_to_string(&p.config).unwrap();
        assert!(raw.contains("rw"), "现有 toml 不得被覆盖：{raw}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 畸形 `config.json` ⇒ 不 panic、留诊断、不产生 `config.toml`（按无配置继续）。
    #[test]
    fn broken_json_is_reported_not_fatal() {
        let root = unique_root("broken");
        let p = paths_for(&root);
        std::fs::write(root.join("config.json"), "{not json").unwrap();
        let notes = ensure_migrated(&p);
        assert!(notes.iter().any(|n| n.contains("not valid JSON")), "{notes:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `null` 值被丢弃（TOML 无 null），其余照搬。
    #[test]
    fn null_values_are_dropped() {
        let root = unique_root("null");
        let p = paths_for(&root);
        std::fs::write(
            root.join("config.json"),
            r#"{"sandbox":"rw","theme":null,"compaction":{"trigger_ratio":0.8}}"#,
        )
        .unwrap();
        let notes = ensure_migrated(&p);
        assert!(notes.is_empty(), "{notes:?}");
        let raw = std::fs::read_to_string(&p.config).unwrap();
        assert!(!raw.contains("theme"), "null 应被丢弃：{raw}");
        assert!(raw.contains("trigger_ratio = 0.8"), "{raw}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
