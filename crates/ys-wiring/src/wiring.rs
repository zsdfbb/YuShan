//! 接线器（ADR-0010）：持有**会话 + 模型 + 事件出口**（agent 无状态，`/new` 与 `/clear` 走同一条换会话路径且**旧会话文件保留**）；未处理输入无队列，UI 每收一条 `Request::Prompt` 就跑一个回合。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ys_event::EventSink;
use ys_model::Model;
use ys_protocol::BoundarySource;
use ys_runtime::AgentPorts;
use ys_session::{
    JsonlSession, MemorySession, Session, SessionError, SessionMeta, SessionRecovery,
};
// `Session` trait 需在作用域内才能对 `Box<dyn Session>` 调方法。
use ys_session::Message;
use ys_tool::SessionSlot;

/// 接线器：agent 之外的所有权所在。持久形态（[`Wiring::persistent_new`] / [`Wiring::resume`]）落盘，[`Wiring::ephemeral`]（仅测试）不落盘。
pub struct Wiring {
    /// 当前模型。**用 `Arc` 而非 `Box`** —— 异步派发的后台任务需要 `'static` 地持有它；入参仍是 `Box<dyn Model>`，在边界上转 `Arc`。
    model: Option<Arc<dyn Model>>,
    session: Box<dyn Session>,
    events: Box<dyn EventSink>,
    /// 会话落盘目录；`None` = 一次性会话。
    sessions_dir: Option<PathBuf>,
    /// 当前会话文件路径（持久形态）。
    session_path: Option<PathBuf>,
    /// 当前会话 id 的共享槽（**进程级**；工具表建表期冻结、id 运行期变，故由调用方注入同一份）。
    session_slot: SessionSlot,
}

impl Wiring {
    /// 一次性会话：`MemorySession` 是「不落盘」构造的唯一入口（生产路径已持久化）。
    pub fn ephemeral(model: Option<Box<dyn Model>>, events: Box<dyn EventSink>) -> Self {
        Self {
            model: model.map(Arc::from),
            session: Box::new(MemorySession::new()),
            events,
            sessions_dir: None,
            session_path: None,
            session_slot: SessionSlot::new(session_id_for(None)),
        }
    }

    /// 新会话（默认形态）：`create_dir_all` 后算出 `{unix}_{nanos}.jsonl`，`JsonlSession::open` **惰性**打开（首次追加才落盘）。
    pub async fn persistent_new(
        model: Option<Box<dyn Model>>,
        events: Box<dyn EventSink>,
        sessions_dir: PathBuf,
    ) -> Result<Self, SessionError> {
        Self::persistent_at(model, events, sessions_dir, None).await
    }

    /// 恢复指定会话文件（显式 `--resume`）：读回其 meta 与消息。
    pub async fn resume(
        model: Option<Box<dyn Model>>,
        events: Box<dyn EventSink>,
        sessions_dir: PathBuf,
        path: PathBuf,
    ) -> Result<Self, SessionError> {
        Self::persistent_at(model, events, sessions_dir, Some(path)).await
    }

    /// 持久形态的公共构造：`path` 为 `Some` 即恢复该文件。`create_dir_all` 必须在**两个**入口都发生 —— 惰性落盘首次 `flush_to_file` 的 rename 要求父目录已在。
    async fn persistent_at(
        model: Option<Box<dyn Model>>,
        events: Box<dyn EventSink>,
        sessions_dir: PathBuf,
        path: Option<PathBuf>,
    ) -> Result<Self, SessionError> {
        ensure_sessions_dir(&sessions_dir)?;
        let path = path.unwrap_or_else(|| sessions_dir.join(format!("{}.jsonl", new_session_id())));
        let session = JsonlSession::open(&path).await?;
        Ok(Self {
            model: model.map(Arc::from),
            session: Box::new(session),
            events,
            sessions_dir: Some(sessions_dir),
            session_path: Some(path),
            session_slot: SessionSlot::new(session_id_for(None)),
        })
    }

    /// 换新会话（`/new` 与 `/clear` 共用；旧会话文件保留）；**先 open 成功后才替换** `session` / `session_path` ⇒ 失败时状态原样（`/clear` 依赖这条：失败不清屏）。
    pub async fn new_session(&mut self) -> Result<Option<PathBuf>, SessionError> {
        match &self.sessions_dir {
            Some(dir) => {
                // 同 [`Wiring::persistent_at`]：目录不存在则首次 `flush_to_file` 的 rename 会失败（目录可能在运行期被外部删掉）。
                ensure_sessions_dir(dir)?;
                let path = dir.join(format!("{}.jsonl", new_session_id()));
                let session = JsonlSession::open(&path).await?;
                self.session = Box::new(session);
                self.session_path = Some(path.clone());
                self.sync_session();
                Ok(Some(path))
            }
            None => {
                self.session = Box::new(MemorySession::new());
                self.session_path = None;
                self.sync_session();
                Ok(None)
            }
        }
    }

    /// **运行期 `/resume`**：恢复到指定会话文件，`open` **成功后才替换** `session` / `session_path` —— 失败时 `self` 原样（原子性同 [`Wiring::new_session`]）；`sessions_dir` 不变。
    pub async fn resume_into(
        &mut self,
        path: PathBuf,
    ) -> Result<Option<SessionMeta>, SessionError> {
        let session = JsonlSession::open(&path).await?;
        let meta = session.meta().cloned();
        self.session = Box::new(session);
        self.session_path = Some(path);
        self.sync_session();
        Ok(meta)
    }

    /// 注入会话 id 的共享槽（**进程级**）：工具表建表期冻结而会话 id 运行期变，换会话时本结构替它写槽。
    pub fn attach_session_slot(&mut self, slot: SessionSlot) {
        slot.set(self.session_id());
        self.session_slot = slot;
    }

    /// 会话 id 的共享槽 —— 调用方（后台注册表等）与工具读的是同一份。
    pub fn session_slot(&self) -> &SessionSlot {
        &self.session_slot
    }

    /// 本接线器当前会话的 id —— 落盘目录名与会话键。
    pub fn session_id(&self) -> String {
        session_id_for(self.session_path())
    }

    /// 换会话后同步会话槽：工具在**调用时**读槽 ⇒ 不同步会挂到**旧会话**。
    fn sync_session(&self) {
        self.session_slot.set(self.session_id());
    }

    /// 会话落盘目录（`None` = 一次性 / 内存会话）—— 运行期 `/resume` 扫目录的取数口。
    pub fn sessions_dir_path(&self) -> Option<&Path> {
        self.sessions_dir.as_deref()
    }

    /// 借用端口给 `Agent::run_turn`，**不携带**边界源（边界源每回合新建，经 [`Wiring::ports_with_boundary`] 传入）。
    pub fn ports(&mut self) -> AgentPorts<'_> {
        self.ports_with_boundary(None)
    }

    /// 借用端口并**就地传入本回合的边界源**（`None` 等价于 [`Wiring::ports`]）；**每回合必须新建** —— `Abort` 的标志位永久置位，复用会立刻取消之后的回合。
    pub fn ports_with_boundary<'a>(
        &'a mut self,
        boundary: Option<Arc<dyn BoundarySource>>,
    ) -> AgentPorts<'a> {
        AgentPorts::new(
            self.model.as_deref(),
            self.session.as_mut(),
            self.events.as_mut(),
            boundary,
        )
    }

    pub fn is_configured(&self) -> bool {
        self.model.is_some()
    }

    /// 当前模型的**共享所有权**副本（后台任务用它持有 `'static`）；`None` = 未配置模型。
    pub fn model_arc(&self) -> Option<Arc<dyn Model>> {
        self.model.clone()
    }

    pub fn model_id(&self) -> Option<&str> {
        self.model.as_deref().map(|m| m.model_id())
    }

    /// 替换模型（`/login`、`/logout`、`/model` 经此，不再伸手进 Agent）。
    pub fn set_model(&mut self, model: Option<Box<dyn Model>>) {
        self.model = model.map(Arc::from);
    }

    /// 当前会话消息（构造 `CodingView` 快照用）。
    pub fn session_messages(&self) -> &[Message] {
        self.session.messages()
    }

    /// 当前会话历史的共享快照（`/resume` 跨信道送整份历史用）：同一次会话内恒同一 `Arc`。
    pub fn shared_messages(&self) -> Arc<Vec<Message>> {
        self.session.shared_messages()
    }

    /// 往当前会话尾部追加一条消息（**不发任何事件**）：走 `Boundary::Steer` 会 emit `UserMessage`，把注入块显示成用户自己敲的话。
    pub async fn append_message(&mut self, message: Message) -> Result<(), SessionError> {
        self.session.append(message).await
    }

    /// 当前会话文件路径（一次性会话为 `None`）；消费者：`CodingView.session_path` 与 `/export` 的默认落点。
    pub fn session_path(&self) -> Option<&Path> {
        self.session_path.as_deref()
    }

    /// 当前会话元数据（`None` = 尚无首行 meta）。
    pub fn meta(&self) -> Option<&SessionMeta> {
        self.session.meta()
    }

    /// 取走当前会话打开时的一次性修复摘要：必须在会话内容展示给用户之前调用（`open` 已把中断的工具调用补成错误结果并落盘）。
    pub fn take_recovery(&mut self) -> Option<SessionRecovery> {
        self.session.take_recovery()
    }

    /// 就地修改 meta 并落盘：缺省 meta 必须用 [`SessionMeta::new`] 起头（`v = 1`），`SessionMeta::default()` 的 `v = 0` 与 serde 缺省 `1` 不一致。
    pub async fn update_meta(
        &mut self,
        f: impl FnOnce(&mut SessionMeta),
    ) -> Result<(), SessionError> {
        let mut meta = self
            .session
            .meta()
            .cloned()
            .unwrap_or_else(|| SessionMeta::new(now_unix()));
        f(&mut meta);
        self.session.set_meta(meta).await
    }
}

/// 会话落盘目录：**两个**入口共用，建目录不能只做在进程启动时（首次 `flush_to_file` 的 rename 要求父目录已在）。
fn ensure_sessions_dir(dir: &Path) -> Result<(), SessionError> {
    std::fs::create_dir_all(dir).map_err(|e| {
        SessionError::Storage(format!(
            "failed to create sessions dir {}: {e}",
            dir.display()
        ))
    })
}

/// 会话 id：与 session 文件 stem 同源；无文件（一次性会话）时退回进程级稳定值。
pub fn session_id_for(path: Option<&Path>) -> String {
    path.and_then(Path::file_stem)
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("ephemeral-{}", std::process::id()))
}

/// 会话 id：`{unix 秒}_{纳秒零填充}`。按字典序即时间序。
fn new_session_id() -> String {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch");
    format!("{}_{:09}", d.as_secs(), d.subsec_nanos())
}

/// 当前 Unix 秒（新建 meta 的 `created_at`）。
fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use ys_core::{ContentBlock, Role};
    use ys_event::CollectingSink;

    fn text_message(text: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// 临时目录名含**进程内原子序号 + `process::id()`**（并行安全）。
    fn temp_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("yushan_wiring_{name}_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `/new`（一次性）：历史清空、无会话文件。
    #[tokio::test]
    async fn new_session_ephemeral_clears_history() {
        let mut w = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        w.ports().session.append(text_message("old")).await.unwrap();

        let path = w.new_session().await.unwrap();

        assert!(path.is_none(), "一次性会话无文件");
        assert!(w.session_messages().is_empty(), "历史应清空");
    }

    /// **M5**：`shared_messages()` 两次调用必须给同一份 `Arc` —— `/resume` 送历史不得复制整份会话。
    #[tokio::test]
    async fn shared_messages_is_stable_across_calls() {
        let mut w = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        w.ports().session.append(text_message("hi")).await.unwrap();

        let a = w.shared_messages();
        let b = w.shared_messages();
        assert!(
            Arc::ptr_eq(&a, &b),
            "两次 shared_messages 必须返回同一份 Arc：否则 /resume 每回都要复制整份历史"
        );
        assert_eq!(a.as_slice(), w.session_messages(), "快照内容与历史一致");
    }

    /// **会话切换 ⇒ 会话槽同步**：`/new` 与 `/resume` 两条路径都经 `Wiring` 的替换方法 ⇒ 工具读到的必须是**当前**会话 id。
    #[tokio::test]
    async fn session_slot_follows_session_switches() {
        let dir = temp_dir("bg_slot");
        let mut w = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        let slot = SessionSlot::new("placeholder");
        w.attach_session_slot(slot.clone());

        // 挂载即同步到当前会话（会话文件名的 stem）。
        let current = session_id_for(w.session_path());
        assert_eq!(slot.get(), current, "挂载后槽必须等于当前会话 id");

        // `/new` ⇒ 换会话 ⇒ 槽跟着换。
        w.new_session().await.unwrap();
        let after_new = session_id_for(w.session_path());
        assert_ne!(after_new, current, "换会话后会话 id 必须变");
        assert_eq!(slot.get(), after_new, "`/new` 后槽必须同步到新会话");

        // `/resume` ⇒ 换会话 ⇒ 槽跟着换。
        let target = dir.join("target.jsonl");
        std::fs::write(&target, "").unwrap();
        w.resume_into(target).await.unwrap();
        assert_eq!(slot.get(), "target", "`/resume` 后槽必须同步到目标会话");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/new`（持久）：旧文件保留；新会话**惰性**（不发消息则不落盘）。
    #[tokio::test]
    async fn new_session_persistent_keeps_old_file_and_is_lazy() {
        let dir = temp_dir("new_session");
        let mut w = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();

        w.ports()
            .session
            .append(text_message("held in old"))
            .await
            .unwrap();
        let old_path = w.session_path().unwrap().to_path_buf();
        assert!(old_path.exists());

        let new_path = w.new_session().await.unwrap().expect("持久会话应返回路径");

        assert_ne!(old_path, new_path, "应生成新会话文件");
        assert!(old_path.exists(), "旧会话文件必须保留");
        assert!(
            std::fs::read_to_string(&old_path)
                .unwrap()
                .contains("held in old"),
            "旧文件内容应保留"
        );
        // 惰性：`/new` 只换句柄，不预建空文件。
        assert!(!new_path.exists(), "未追加前不应落盘新文件");
        assert!(w.session_messages().is_empty(), "新会话历史为空");

        w.ports()
            .session
            .append(text_message("fresh"))
            .await
            .unwrap();
        let new_content = std::fs::read_to_string(&new_path).unwrap();
        assert!(
            new_content.contains("fresh") && !new_content.contains("held in old"),
            "新文件应只含新会话内容: {new_content}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `persistent_new` **惰性**：构造后文件不存在，首次 append 才落盘。
    #[tokio::test]
    async fn persistent_new_is_lazy_until_first_append() {
        let dir = temp_dir("lazy_new");
        let mut w = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        let path = w.session_path().unwrap().to_path_buf();
        assert!(!path.exists(), "构造（open）不得预建文件");

        w.ports()
            .session
            .append(text_message("first"))
            .await
            .unwrap();
        assert!(path.exists(), "首次 append 才落盘");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `persistent_new` 不扫目录：即使目录里已有别的新会话，也另起一个新文件。
    #[tokio::test]
    async fn persistent_new_does_not_scan_existing_sessions() {
        let dir = temp_dir("no_scan");
        {
            let mut w = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
                .await
                .unwrap();
            w.ports()
                .session
                .append(text_message("existing"))
                .await
                .unwrap();
        }

        let w2 = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        assert!(w2.session_messages().is_empty(), "默认新会话不恢复旧内容");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `resume` 读回指定文件的 meta 与消息。
    #[tokio::test]
    async fn resume_reads_back_meta_and_messages() {
        let dir = temp_dir("resume_meta");
        let path = {
            let mut w = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
                .await
                .unwrap();
            w.update_meta(|m| {
                m.title = Some("标题".into());
                m.provider = Some("deepseek".into());
                m.model = Some("deepseek-chat".into());
                m.thinking_visible = true;
                m.input_tokens = 10;
                m.output_tokens = 3;
                m.turns = 2;
            })
            .await
            .unwrap();
            w.ports()
                .session
                .append(text_message("persisted"))
                .await
                .unwrap();
            w.session_path().unwrap().to_path_buf()
        };

        let w2 = Wiring::resume(
            None,
            Box::new(CollectingSink::new()),
            dir.clone(),
            path.clone(),
        )
        .await
        .unwrap();
        assert_eq!(w2.session_path(), Some(path.as_path()));
        assert_eq!(w2.session_messages().len(), 1, "消息应恢复");
        let meta = w2.meta().expect("meta 应恢复");
        assert_eq!(meta.title.as_deref(), Some("标题"));
        assert_eq!(meta.provider.as_deref(), Some("deepseek"));
        assert!(meta.thinking_visible);
        assert_eq!(meta.input_tokens, 10);
        assert_eq!(meta.turns, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `update_meta` 幂等：title 只写一次，后续刷新不覆盖；缺省 meta 用 `v = 1`。
    #[tokio::test]
    async fn update_meta_title_is_written_once() {
        let dir = temp_dir("meta_idempotent");
        let mut w = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();

        w.update_meta(|m| {
            if m.title.is_none() {
                m.title = Some("第一次".into());
            }
            m.turns = 1;
        })
        .await
        .unwrap();
        let meta = w.meta().unwrap();
        assert_eq!(meta.title.as_deref(), Some("第一次"));
        assert_eq!(meta.v, 1, "缺省 meta 必须 v=1（不能用 default 的 v=0）");

        w.update_meta(|m| {
            if m.title.is_none() {
                m.title = Some("第二次".into());
            }
            m.turns = 2;
        })
        .await
        .unwrap();
        let meta = w.meta().unwrap();
        assert_eq!(meta.title.as_deref(), Some("第一次"), "title 只写一次");
        assert_eq!(meta.turns, 2, "其余字段照常刷新");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Session::clear`：消息清空，但会话文件仍在（同一个文件）—— 钉住底层语义，`/new` 与压缩写回都依赖它。
    #[tokio::test]
    async fn session_clear_empties_history_but_keeps_file() {
        let dir = temp_dir("clear");
        let mut w = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        w.ports()
            .session
            .append(text_message("gone"))
            .await
            .unwrap();
        let path = w.session_path().unwrap().to_path_buf();

        w.ports().session.clear().await.unwrap();

        assert!(w.session_messages().is_empty());
        assert_eq!(w.session_path(), Some(path.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 覆盖：`set_model` 后 `model_id()` 精确值、`is_configured()` 两态。
    #[test]
    fn set_model_updates_model_id_and_is_configured() {
        let mut w = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        assert!(!w.is_configured(), "无 model 时未配置");
        assert_eq!(w.model_id(), None);

        w.set_model(Some(Box::new(ys_model::MockModel::new("test-model"))));
        assert!(w.is_configured(), "有 model 时已配置");
        assert_eq!(w.model_id(), Some("test-model"), "model_id 应为精确值");

        w.set_model(None);
        assert!(!w.is_configured(), "移除 model 后未配置");
        assert_eq!(w.model_id(), None);
    }

    /// `ports()` 不携带边界源（边界由 `app_loop` 每回合新建）。
    #[test]
    fn ports_carry_no_boundary_source() {
        let mut w = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        assert!(
            w.ports().boundary.is_none(),
            "接线器不持有边界源 —— 它随回合生灭"
        );
    }

    /// **T10 —— `resume_into` 成功**：换到目标会话文件并读回其 meta / 消息，`sessions_dir` 不变。
    #[tokio::test]
    async fn resume_into_swaps_session_and_returns_meta() {
        let dir = temp_dir("resume_into_ok");
        let target = {
            let mut w = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
                .await
                .unwrap();
            w.update_meta(|m| {
                m.title = Some("目标".into());
                m.thinking_visible = true;
                m.turns = 3;
            })
            .await
            .unwrap();
            w.ports()
                .session
                .append(text_message("目标历史"))
                .await
                .unwrap();
            w.session_path().unwrap().to_path_buf()
        };

        let mut w = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        w.ports()
            .session
            .append(text_message("当前历史"))
            .await
            .unwrap();
        let dir_getter = w.sessions_dir_path().map(Path::to_path_buf);
        assert_eq!(dir_getter.as_deref(), Some(dir.as_path()));

        let meta = w.resume_into(target.clone()).await.unwrap();

        assert_eq!(w.session_path(), Some(target.as_path()), "应换到目标文件");
        let meta = meta.expect("目标会话应有 meta");
        assert_eq!(meta.title.as_deref(), Some("目标"));
        assert!(meta.thinking_visible);
        assert_eq!(meta.turns, 3);
        assert_eq!(w.session_messages().len(), 1, "应读回目标历史");
        assert_eq!(w.sessions_dir_path(), Some(dir.as_path()), "恢复不换目录");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **T10 —— `resume_into` 失败原子性**：`session` / `session_path` / `meta` 全不变。`JsonlSession::open` 是惰性的（路径不存在、内容非法都不失败）⇒ 这里传**目录**逼出 `EISDIR`。
    #[tokio::test]
    async fn resume_into_failure_leaves_current_session_untouched() {
        let dir = temp_dir("resume_into_fail");
        let mut w = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        w.update_meta(|m| m.title = Some("当前".into()))
            .await
            .unwrap();
        w.ports()
            .session
            .append(text_message("当前历史"))
            .await
            .unwrap();

        let before_path = w.session_path().unwrap().to_path_buf();
        let before_meta = w.meta().cloned();
        let before_msgs = w.session_messages().to_vec();

        // 目录：`exists()` 为真 ⇒ 走 `load_from_file` ⇒ `read` 必失败（EISDIR）。
        let bad = temp_dir("resume_into_fail_target");

        let err = w.resume_into(bad.clone()).await;

        assert!(err.is_err(), "打开不可读路径必须失败");
        assert_eq!(
            w.session_path(),
            Some(before_path.as_path()),
            "失败时不得换会话文件"
        );
        assert_eq!(w.meta().cloned(), before_meta, "失败时 meta 不得变");
        assert_eq!(
            w.session_messages(),
            before_msgs.as_slice(),
            "失败时历史不得变"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bad);
    }
}
