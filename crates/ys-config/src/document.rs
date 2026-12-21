//! `ConfigDocument` —— TOML 文档的读-改-写封装：**单键编辑**（`toml_edit`）保留注释、键序与未知键；
//! 落盘是临时文件 + `rename`（不半写）+ 0600（含密钥）。

use std::path::Path;

use toml_edit::{DocumentMut, Item, Table, Value};

/// 一份已解析的 TOML 文档（或空文档）。写路径的唯一入口。
#[derive(Debug, Clone)]
pub struct ConfigDocument {
    doc: DocumentMut,
    /// 是否真从盘上读到过内容（写回时用于判断「要不要先建父目录」）。
    existed: bool,
}

impl ConfigDocument {
    /// 读盘；文件不存在 / 解析失败 ⇒ 空文档（**绝不 panic**，也不在这里报错）。
    pub fn load(path: &Path) -> Self {
        let existed = path.is_file();
        let doc = std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| raw.parse::<DocumentMut>().ok())
            .unwrap_or_default();
        Self { doc, existed }
    }

    /// 解析字符串（测试与迁移用）。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let doc = raw.parse::<DocumentMut>().map_err(|e| e.to_string())?;
        Ok(Self {
            doc,
            existed: true,
        })
    }

    /// 是否从盘上读到过内容。
    pub fn existed(&self) -> bool {
        self.existed
    }

    /// 整份文档的只读视图（消费方按自己的域语义取值）。
    pub fn doc(&self) -> &DocumentMut {
        &self.doc
    }

    /// 转成 JSON 值（对象）：消费方沿用已有的逐项校验（`serde_json::Value` 型）而不必重写。
    /// `null` 不会出现（TOML 无 null）；整数 / 浮点 / 布尔 / 字符串 / 数组 / 表逐一映射。
    pub fn to_json(&self) -> serde_json::Value {
        item_to_json(&Item::Table(self.doc.as_table().clone()))
    }

    /// 取 `[table]` 下的 `key` 的字符串值；表 / 键不存在 ⇒ `None`。
    pub fn get_str(&self, table: &str, key: &str) -> Option<&str> {
        self.doc
            .get(table)?
            .get(key)?
            .as_str()
    }

    /// 顶层标量取字符串值（迁移与 `[weixin]` 等顶层键用）。
    pub fn get_top_str(&self, key: &str) -> Option<&str> {
        self.doc.get(key)?.as_str()
    }

    /// 取 `[table]` 下某 `key` 的原始 `Item`（消费方按类型自行校验）。
    pub fn get_item(&self, table: &str, key: &str) -> Option<&Item> {
        self.doc.get(table)?.get(key)
    }

    /// 取顶层原始 `Item`。
    pub fn get_top_item(&self, key: &str) -> Option<&Item> {
        self.doc.get(key)
    }

    /// 写 `[table].key = "value"`（字符串）。表不存在则建；**保留**表内其它键与注释。
    pub fn set_str(&mut self, table: &str, key: &str, value: &str) {
        let tbl = ensure_table(&mut self.doc, table);
        set_value(tbl, key, value);
    }

    /// 写顶层 `key = "value"`。
    pub fn set_top_str(&mut self, key: &str, value: &str) {
        set_value(self.doc.as_table_mut(), key, value);
    }

    /// 写 `[table.sub].key = "value"`（嵌套表，`[providers.deepseek]` 这类）；两层表不存在则建。
    pub fn set_nested_str(&mut self, table: &str, sub: &str, key: &str, value: &str) {
        let parent = ensure_table(&mut self.doc, table);
        if !parent.contains_key(sub) {
            parent.insert(sub, Item::Table(Table::new()));
        }
        if let Some(t) = parent.get_mut(sub).and_then(|i| i.as_table_mut()) {
            set_value(t, key, value);
        }
    }

    /// 删 `[table.sub]` 整张子表（`/logout` 删一个 provider 的凭证）；父表变空则一并删。
    pub fn remove_nested_table(&mut self, table: &str, sub: &str) {
        let Some(parent) = self.doc.get_mut(table).and_then(|i| i.as_table_mut()) else {
            return;
        };
        parent.remove(sub);
        if parent.is_empty() {
            self.doc.remove(table);
        }
    }

    /// 写 `[table].key = <int>`（整数）。表不存在则建；保留表内其它键与注释。
    pub fn set_int(&mut self, table: &str, key: &str, value: i64) {
        let tbl = ensure_table(&mut self.doc, table);
        tbl.insert(key, Item::Value(Value::from(value)));
    }

    /// 删 `[table].key`；表因此变空则把表一起删（不留空表噪声）。
    pub fn remove(&mut self, table: &str, key: &str) {
        let Some(item) = self.doc.get_mut(table) else {
            return;
        };
        let Some(tbl) = item.as_table_mut() else {
            return;
        };
        tbl.remove(key);
        if tbl.is_empty() {
            self.doc.remove(table);
        }
    }

    /// 删顶层 `key`。
    pub fn remove_top(&mut self, key: &str) {
        self.doc.remove(key);
    }

    /// 仅当文件不存在时写入（`create_new` 防止覆盖已有配置）；已存在返回 `Ok(false)`，新建返回 `Ok(true)`，落盘 0600。
    pub fn save_if_missing(&self, path: &Path) -> Result<bool, String> {
        use std::io::Write;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = match opts.open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(format!("create: {e}")),
        };
        if let Err(e) = file.write_all(self.doc.to_string().as_bytes()) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(format!("write: {e}"));
        }
        restrict(path)?;
        Ok(true)
    }

    /// 原子写：临时文件（同目录，`<name>.tmp-<pid>`）→ `rename` → 0600。
    ///
    /// 临时文件与目标同目录是为了 `rename` 在同一文件系统内（跨设备会 `EXDEV`）。
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
        }
        let tmp = tmp_sibling(path);
        std::fs::write(&tmp, self.doc.to_string()).map_err(|e| format!("write tmp: {e}"))?;
        restrict(&tmp)?;
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("rename: {e}")
        })?;
        restrict(path)?;
        Ok(())
    }
}

/// `toml_edit::Item` → `serde_json::Value`（表 → 对象、数组 → 数组、标量 → 值）。
fn item_to_json(item: &Item) -> serde_json::Value {
    use serde_json::Value as J;
    match item {
        Item::None => J::Null,
        Item::Value(v) => value_to_json(v),
        Item::Table(t) => table_to_json(t),
        Item::ArrayOfTables(arr) => {
            J::Array(arr.iter().map(table_to_json).collect())
        }
    }
}

fn table_to_json(t: &toml_edit::Table) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (k, v) in t.iter() {
        map.insert(k.to_string(), item_to_json(v));
    }
    serde_json::Value::Object(map)
}

fn value_to_json(v: &Value) -> serde_json::Value {
    use serde_json::Value as J;
    match v {
        Value::String(s) => J::String(s.value().clone()),
        Value::Integer(i) => J::Number((*i.value()).into()),
        Value::Float(f) => serde_json::Number::from_f64(*f.value())
            .map(J::Number)
            .unwrap_or(J::Null),
        Value::Boolean(b) => J::Bool(*b.value()),
        Value::Datetime(d) => J::String(d.value().to_string()),
        Value::Array(arr) => J::Array(arr.iter().map(value_to_json).collect()),
        Value::InlineTable(t) => {
            let mut map = serde_json::Map::new();
            for (k, v) in t.iter() {
                map.insert(k.to_string(), value_to_json(v));
            }
            J::Object(map)
        }
    }
}

/// 把一份 JSON 对象转成 TOML 文本（`null` 丢弃）；解析失败 / 非对象 ⇒ 空串。
/// 用途：旧 json → toml 迁移与测试构造；调用方自行决定落盘。
pub fn json_to_toml_string(value: &serde_json::Value) -> String {
    let mut doc = DocumentMut::new();
    let mut tbl = Table::new();
    if let Some(map) = value.as_object() {
        for (k, v) in map {
            if let Some(item) = json_to_item_pub(v) {
                tbl.insert(k, item);
            }
        }
    }
    *doc.as_table_mut() = tbl;
    doc.to_string()
}

fn json_to_item_pub(value: &serde_json::Value) -> Option<Item> {
    match value {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(b) => Some(Item::Value(Value::from(*b))),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(Item::Value(Value::from(i)))
            } else {
                n.as_f64().map(|f| Item::Value(Value::from(f)))
            }
        }
        serde_json::Value::String(s) => Some(Item::Value(Value::from(s.clone()))),
        serde_json::Value::Array(items) => {
            let mut arr = toml_edit::Array::new();
            for it in items {
                if let Some(Item::Value(v)) = json_to_item_pub(it) {
                    arr.push(v);
                }
            }
            Some(Item::Value(Value::Array(arr)))
        }
        serde_json::Value::Object(map) => {
            let mut tbl = Table::new();
            for (k, v) in map {
                if let Some(item) = json_to_item_pub(v) {
                    tbl.insert(k, item);
                }
            }
            Some(Item::Table(tbl))
        }
    }
}

/// 取 `[table]`；不存在则插入一个空表（保留既有键与注释）。
fn ensure_table<'a>(doc: &'a mut DocumentMut, table: &str) -> &'a mut dyn toml_edit::TableLike {
    if !doc.contains_key(table) {
        doc[table] = Item::Table(Table::new());
    }
    doc[table]
        .as_table_mut()
        .expect("ensure_table 刚建的就是 Table")
}

/// 写一个字符串值；原位置有注释时保留其 `decor`（`toml_edit` 的 `Value` 替换会保留键侧装饰）。
fn set_value(tbl: &mut dyn toml_edit::TableLike, key: &str, value: &str) {
    match tbl.get_mut(key) {
        Some(item) => {
            *item = Item::Value(Value::from(value));
        }
        None => {
            tbl.insert(key, Item::Value(Value::from(value)));
        }
    }
}

/// 与目标同目录的临时文件名（`<name>.tmp-<pid>`）。
fn tmp_sibling(path: &Path) -> std::path::PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "config.toml".to_string());
    path.with_file_name(format!("{name}.tmp-{}", std::process::id()))
}

/// Unix 上设为 0600（文件含密钥）；其它平台空实现。
fn restrict(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("set permissions: {e}"))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 进程内唯一临时目录（含 `process::id()` + 原子序号）。
    fn unique_dir(tag: &str) -> std::path::PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ys_config_{tag}_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// M2：单键写后未知键、注释、键序逐字保留（变异靶：换整份 `toml::to_string`）。
    #[test]
    fn set_str_preserves_comments_unknown_keys_and_order() {
        let raw = "# 顶层注释\nsandbox = \"rw\"\n\n[websearch]\n# 搜索注释\ntavily_key = \"old\"\n\n[mcpServers.tavily]\ntype = \"http\"\n";
        let mut d = ConfigDocument::parse(raw).unwrap();
        d.set_str("websearch", "tavily_key", "new");
        let out = d.doc().to_string();
        assert!(out.contains("# 顶层注释"), "顶层注释丢了：{out}");
        assert!(out.contains("# 搜索注释"), "段内注释丢了：{out}");
        assert!(out.contains("[mcpServers.tavily]"), "未知段丢了：{out}");
        assert!(out.contains("type = \"http\""), "未知键值丢了：{out}");
        assert!(out.contains("tavily_key = \"new\""), "新值没写进去：{out}");
        assert!(out.find("sandbox").unwrap() < out.find("[websearch]").unwrap(), "键序被改了：{out}");
    }

    /// 新建表：`[websearch]` 不存在时 `set_str` 要能建出它。
    #[test]
    fn set_str_creates_missing_table() {
        let mut d = ConfigDocument::parse("sandbox = \"rw\"\n").unwrap();
        d.set_str("websearch", "tavily_key", "tvly-1");
        assert_eq!(d.get_str("websearch", "tavily_key"), Some("tvly-1"));
    }

    /// 删键；表变空则连表一起删（不留空表噪声）。
    #[test]
    fn remove_drops_empty_table() {
        let mut d = ConfigDocument::parse("[websearch]\ntavily_key = \"x\"\n\n[other]\na = 1\n").unwrap();
        d.remove("websearch", "tavily_key");
        assert!(d.get_item("websearch", "tavily_key").is_none());
        assert!(d.doc().get("websearch").is_none(), "空表应被删掉");
        assert!(d.doc().get("other").is_some(), "别的表不能被误删");
    }

    /// 删表里一个键但表还有别的键 ⇒ 表保留。
    #[test]
    fn remove_keeps_table_when_other_keys_remain() {
        let mut d = ConfigDocument::parse("[websearch]\ntavily_key = \"x\"\nbocha_key = \"y\"\n").unwrap();
        d.remove("websearch", "tavily_key");
        assert!(d.get_item("websearch", "tavily_key").is_none());
        assert_eq!(d.get_str("websearch", "bocha_key"), Some("y"));
    }

    /// 删不存在的键 / 表不 panic。
    #[test]
    fn remove_missing_is_noop() {
        let mut d = ConfigDocument::parse("sandbox = \"rw\"\n").unwrap();
        d.remove("nope", "key");
        d.remove("websearch", "nope");
        assert_eq!(d.get_top_str("sandbox"), Some("rw"));
    }

    /// M6：写入后 0600；且原子写后目录里只剩目标文件（临时文件已被 rename 掉）。
    #[test]
    fn save_sets_0600_and_leaves_no_tmp() {
        let dir = unique_dir("save");
        let path = dir.join("config.toml");
        let mut d = ConfigDocument::parse("").unwrap();
        d.set_str("websearch", "tavily_key", "tvly-x");
        d.save(&path).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "权限应为 0600，实际 {mode:#o}");
        }
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["config.toml".to_string()], "残留临时文件：{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `to_json` 的映射：段 → 对象、数组 → 数组、整数 / 浮点 / 布尔 / 字符串逐一对应。
    #[test]
    fn to_json_maps_sections_and_scalars() {
        let d = ConfigDocument::parse(
            "sandbox = \"rw\"\nmax_rounds = 40\n\n[compaction]\ntrigger_ratio = 0.8\n\n[context_window]\n\"glm-4.6\" = 200000\n",
        )
        .unwrap();
        let j = d.to_json();
        assert_eq!(j["sandbox"], "rw");
        assert_eq!(j["max_rounds"], 40);
        assert_eq!(j["compaction"]["trigger_ratio"], 0.8);
        assert_eq!(j["context_window"]["glm-4.6"], 200000);
    }

    /// `load` 对不存在 / 畸形文件都返回空文档且不 panic（`existed()` 反映盘上是否有文件）。
    #[test]
    fn load_missing_and_broken_yield_empty_doc() {
        let dir = unique_dir("load");
        let missing = dir.join("nope.toml");
        let d = ConfigDocument::load(&missing);
        assert!(!d.existed());
        assert!(d.doc().is_empty());

        let broken = dir.join("broken.toml");
        std::fs::write(&broken, "this is = = not toml").unwrap();
        let d = ConfigDocument::load(&broken);
        assert!(d.existed(), "文件在但畸形，existed 仍为 true");
        assert!(d.doc().is_empty(), "畸形 ⇒ 空文档");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 读写闭环：`save` 之后 `load` 能读回同一个值。
    #[test]
    fn save_then_load_roundtrip() {
        let dir = unique_dir("roundtrip");
        let path = dir.join("config.toml");
        let mut d = ConfigDocument::parse("sandbox = \"rw\"\n").unwrap();
        d.set_top_str("reasoning_effort", "low");
        d.set_str("websearch", "searxng_url", "http://127.0.0.1:8888");
        d.save(&path).unwrap();

        let back = ConfigDocument::load(&path);
        assert_eq!(back.get_top_str("sandbox"), Some("rw"));
        assert_eq!(back.get_top_str("reasoning_effort"), Some("low"));
        assert_eq!(
            back.get_str("websearch", "searxng_url"),
            Some("http://127.0.0.1:8888")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
