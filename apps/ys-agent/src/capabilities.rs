//! 命令的**能力实现**：`app_loop` 收到 [`Request`](ys_protocol::Request) 后「世界要怎么变」，用户可见的提示与浮层归 `ys-tui-coding`；输出一律返回 `Vec<String>` 由 `app_loop` 包成 [`Outbound::Output`](ys_protocol::Outbound::Output) —— **本模块绝不 print**（TUI 起屏后 stderr/stdout 会冲掉整屏，失败文案同此路）。

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use ys_core::{EffortLevel, Message};
use ys_model::Model;
use ys_protocol::{SessionSummary, SharedHistory};
use ys_session::SessionMeta;

use crate::config::Config;
use crate::provider::{ApiModel, AuthEntry};
use crate::state::StateStore;
use ys_wiring::Wiring;

/// `/login` 的 api_base 解析（回退：显式 `requested_api_base` > provider 目录 > `config.api_base`），空串一律视同未提供；调用方须先用它拉 `/v1/models` 再交给 [`login`]，两处必须是同一个 base。
pub fn resolve_login_base(
    config: &Config,
    provider_name: &str,
    requested_api_base: Option<&str>,
) -> Result<String, Vec<String>> {
    let Some(provider) = config.registry.find_provider(provider_name) else {
        let names: Vec<String> = config
            .registry
            .providers()
            .iter()
            .map(|p| p.name.clone())
            .collect();
        return Err(vec![format!(
            "Unknown provider: {provider_name}. Available: {}",
            names.join(", ")
        )]);
    };

    requested_api_base
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| Some(provider.api_base.clone()).filter(|b| !b.is_empty()))
        .or_else(|| config.api_base.clone().filter(|b| !b.is_empty()))
        .ok_or_else(|| {
            vec![
                format!("Provider `{provider_name}` has no API base."),
                "Please provide the API base URL when logging in (deepseek / minimax have built-in bases).".to_string(),
            ]
        })
}

/// `/login`：起始模型**只取自 `catalog` 第一条**（代码不写死模型名）；目录拿不到 ⇒ **只存凭证、不动端点与模型**，让用户 `/model <provider>/<name>` 点名。
pub fn login(
    config: &mut Config,
    wiring: &mut Wiring,
    state: &StateStore,
    provider_name: &str,
    api_key: &str,
    requested_api_base: Option<&str>,
    catalog: Option<&[ApiModel]>,
) -> Vec<String> {
    let api_base = match resolve_login_base(config, provider_name, requested_api_base) {
        Ok(base) => base,
        Err(lines) => return lines,
    };

    // **模型名只来自目录**（provider 自己报的第一条）：拿不到就不切端点 —— 把上一家的模型名发到这一家的 base 只会换来 400。
    let model_name = catalog
        .and_then(|models| models.first())
        .map(|m| m.id.clone());
    let Some(model_name) = model_name else {
        let mut out = Vec::new();
        if let Err(e) = config.registry.save_auth(
            provider_name,
            &AuthEntry {
                api_base: api_base.clone(),
                api_key: api_key.to_string(),
                model: String::new(),
            },
        ) {
            out.push(format!("Warning: Could not persist credentials: {e}"));
        }
        out.push(format!("✓ Saved credentials for {provider_name}."));
        out.push(format!(
            "Could not read the model list from {api_base} — model unchanged. \
             Pick one with `/model {provider_name}/<name>`."
        ));
        return out;
    };

    let mut out = Vec::new();

    // 持久化凭证（失败不致命：本次会话照样能用，只是下次启动恢复不到）。
    if let Err(e) = config.registry.save_auth(
        provider_name,
        &AuthEntry {
            api_base: api_base.clone(),
            api_key: api_key.to_string(),
            model: model_name.clone(),
        },
    ) {
        out.push(format!("Warning: Could not persist credentials: {e}"));
    }

    config.api_base = Some(api_base);
    config.api_key = Some(api_key.to_string());
    // `/login` 同样是一次用户显式选择 ⇒ 写 `user_model`（D13），`Config.model` 只保留启动期默认。
    config.user_model = Some(model_name.clone());
    config.provider = Some(provider_name.to_string());

    // 经 factory 重建 model 交给接线器（ADR-0010：配置归接线器）。
    match config.build_model() {
        Some(model) => wiring.set_model(Some(model)),
        None => out.push("Warning: Could not build model. Check API credentials.".to_string()),
    }

    // 读现有 state 再改自己的字段 —— 直接构字面量会**清掉 `theme`**（全局偏好，与登录无关）。
    let mut st = state.load();
    st.last_active_provider = Some(provider_name.to_string());
    st.last_active_model = Some(model_name.clone());
    if let Err(e) = state.save(&st) {
        out.push(format!("Warning: Could not persist state: {e}"));
    }

    out.push(format!("✓ Logged in to {provider_name} ({model_name})."));

    // 只剩全局默认值时窗口是猜的：压缩会按错误大小触发，静默出错 ⇒ 必须在登录时告知。
    let (declared, source) = config.context_window_with_source();
    if source == crate::config::ContextWindowSource::Default {
        out.push(format!(
            "Warning: no context window known for {model_name} — assuming {declared}. \
             Set the real one with `/context <tokens>`."
        ));
    }
    out
}

/// `/logout`：清空当前 provider 的凭证 + config 字段 + 接线器的 model。
pub fn logout(config: &mut Config, wiring: &mut Wiring, state: &StateStore) -> Vec<String> {
    let mut out = Vec::new();

    if let Some(name) = config.provider.clone()
        && let Err(e) = config.registry.remove_auth(&name)
    {
        out.push(format!(
            "Warning: Could not remove persisted credentials: {e}"
        ));
    }

    config.api_base = None;
    config.api_key = None;
    config.provider = None;
    // `/logout` 清用户显式 model（D13：否则旧模型会接着压过之后选的角色/默认）。
    config.user_model = None;
    // 配置归接线器，不伸手进 agent（ADR-0010）。
    wiring.set_model(None);

    // 只清 provider/model：`theme` 是全局偏好，**不随登出重置**。
    let mut st = state.load();
    st.last_active_provider = None;
    st.last_active_model = None;
    if let Err(e) = state.save(&st) {
        out.push(format!("Warning: Could not persist state: {e}"));
    }

    out.push("Logged out. API credentials cleared.".to_string());
    out
}

/// `/model <name>`：切模型并重建（无参的浮层选路在 TUI，选完发 [`Request::SetModel`](ys_protocol::Request::SetModel)）；**跨 provider 选模型必须连端点一起切**，否则 A 家的模型名会发到 B 家的 base。归属优先级：`provider` 形参 > 限定名 `provider/model`（仅当前缀逐字命中已知 provider）> [`ProviderRegistry::provider_for_model`] 反查；都未命中 ⇒ provider 不变。
pub fn set_model(
    config: &mut Config,
    wiring: &mut Wiring,
    state: &StateStore,
    model: &str,
    provider: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();

    let (model, owner) = match provider {
        Some(p) => (model.to_string(), Some(p.to_string())),
        None => match config.registry.split_qualified_model(model) {
            Some((p, bare)) => (bare, Some(p)),
            None => (model.to_string(), config.registry.provider_for_model(model)),
        },
    };

    if let Some(owner) = owner
        && config.provider.as_deref() != Some(owner.as_str())
        && let Some(entry) = config.registry.auth_for(&owner).cloned()
    {
        let from = config
            .provider
            .clone()
            .unwrap_or_else(|| "(none)".to_string());
        config.api_base = Some(entry.api_base);
        config.api_key = Some(entry.api_key);
        config.provider = Some(owner.clone());
        out.push(format!("Provider switched: {from} → {owner}"));
    }

    // `/model` 是用户显式选择 ⇒ 写 `user_model`（D13）；`effective_model()` 由它压过角色 model 与配置默认。
    config.user_model = Some(model.clone());

    // 读现有 state 再改自己的字段 —— 直接构字面量会**清掉 `theme`**。
    let mut st = state.load();
    st.last_active_provider = config.provider.clone();
    st.last_active_model = Some(model.clone());
    if let Err(e) = state.save(&st) {
        out.push(format!("Warning: Could not persist state: {e}"));
    }

    // 重建失败（缺凭证）时把接线器的 model 一并置空：否则「用户刚切的模型」与「实际在跑的」静默不一致。
    match config.build_model() {
        Some(built) => {
            wiring.set_model(Some(built));
            out.push(format!("Model switched to: {model}"));
        }
        None => {
            wiring.set_model(None);
            out.push(format!("Model set to: {model}"));
            out.push("Note: Cannot build model. Check API credentials with /login.".to_string());
        }
    }

    // 窗口值与**来源**同源报出；声明值（未封顶）与 effective 不等时并列并标 `(capped)` —— 只报一个都会误导。
    let (declared, source) = config.context_window_with_source();
    let effective = config.effective_context_window();
    if effective != declared {
        out.push(format!(
            "Context window: {effective} / {declared} (capped) (source: {source})"
        ));
    } else {
        out.push(format!("Context window: {declared} (source: {source})"));
    }

    out
}

/// `/context <tokens>`：运行中覆盖当前模型的窗口；`None` = 删掉覆盖、回到目录/兜底解析。写进用户级 `windows`（四级里的①级）并落盘 `config.toml`，重启后仍生效。
///
/// **不重建 model**：窗口是每回合开头从 `config` 读的（`app_loop` 的 `set_context_window` 是唯一消费点），
/// 与 `reasoning_effort` 不同 —— 后者落在 `OpenAICompatibleConfig` 上，不重建就不发。
pub fn set_context_window(config: &mut Config, model: &str, tokens: Option<usize>) -> Vec<String> {
    if model.is_empty() {
        return vec!["No model selected; set one with /login or /model first.".to_string()];
    }
    let mut out = Vec::new();

    match tokens {
        Some(tokens) => {
            config.set_context_window_override(model, Some(tokens));
            out.push(format!(
                "Context window for {model} set to {tokens} tokens."
            ));
        }
        None => {
            if config.set_context_window_override(model, None) {
                out.push(format!("Context window override removed for {model}."));
            } else {
                out.push(format!("No override was set for {model}."));
            }
        }
    }

    // 写入后必须重新报出**生效值**：声明值可能被 `context_cap_tokens` 封顶，只报声明值会误导。
    let (declared, source) = config.context_window_with_source();
    let effective = config.effective_context_window();
    if effective != declared {
        out.push(format!(
            "Context window: {effective} / {declared} (capped) (source: {source})"
        ));
    } else {
        out.push(format!("Context window: {declared} (source: {source})"));
    }

    out
}

/// `/login` 选搜索后端：单键写盘（`[websearch].<field>`，空值 = 删键）+ 更新内存 + `set_search_config` 热生效。
/// **写盘失败 ⇒ 只报 Warning，内存与后端链都不变**（半截生效比什么都不做更糟）。
pub fn set_websearch(
    config: &mut Config,
    web: &ys_tools_web::WebConfig,
    field: &str,
    value: &str,
) -> Vec<String> {
    if let Err(e) = config.set_websearch_key(field, value) {
        return vec![format!(
            "warning: failed to write {field} to config.toml: {e} — active chain unchanged"
        )];
    }
    web.set_search_config(config.websearch());
    let chain = chain_text(web);
    let trimmed = value.trim();
    if trimmed.is_empty() {
        vec![format!(
            "Removed {field} from config.toml — active chain: {chain}"
        )]
    } else {
        vec![format!(
            "Saved {field} to config.toml — active now (chain: {chain})"
        )]
    }
}

/// 当前搜索后端链的可读串（`tavily → deepseek → yuanbao`；空链 ⇒ `(none)`）。
fn chain_text(web: &ys_tools_web::WebConfig) -> String {
    let names: Vec<&str> = web
        .backends()
        .iter()
        .map(|b| ys_tools_web::kind_slug(b.kind))
        .collect();
    if names.is_empty() {
        "(none)".to_string()
    } else {
        names.join(" → ")
    }
}

/// `/effort <level>`：设置会话档位并**重建 model**（有效强度落在 `OpenAICompatibleConfig` 上，只有重建才能进请求）；`None` = 清除覆盖、回落配置默认，同样重建。设置**照常保存**（不因当前 provider/模型不支持而拒绝），只在输出里多一条 warning。
pub fn set_effort(
    config: &mut Config,
    wiring: &mut Wiring,
    effort: Option<EffortLevel>,
) -> Vec<String> {
    config.effort = effort;
    let shown = config
        .effective_reasoning_effort()
        .unwrap_or_else(|| "default".to_string());
    let mut lines = vec![format!("effort: {shown}")];
    // 门控按**模型级**判（同一 provider 上能否识别模型决定发不发），只说「provider 不支持」会误导。
    if effort.is_some() && !config.accepts_reasoning_effort() {
        let provider = config.provider.as_deref().unwrap_or("custom");
        lines.push(format!(
            "warning: provider {provider} / model {} 不接受思考参数；请求中不会发送思考字段",
            config.effective_model()
        ));
    }
    // 与 `/model` 同规：无凭证时**清空**接线器的 model，绝不留下与 config 不一致的旧实例。
    match config.build_model() {
        Some(built) => wiring.set_model(Some(built)),
        None => wiring.set_model(None),
    }
    lines
}

/// `/new`：换会话（`Wiring::new_session`）。一次性会话返回 `None`。
pub async fn new_session(wiring: &mut Wiring) -> Vec<String> {
    match wiring.new_session().await {
        Ok(Some(path)) => vec![format!(
            "New conversation started. Session: {}",
            path.display()
        )],
        Ok(None) => vec!["New conversation started. Session cleared.".to_string()],
        Err(e) => vec![format!("Failed to start new session: {e}")],
    }
}

/// `/clear`：换新会话文件、**旧文件保留**（不用 `Session::clear()` —— append 会全量重写，原地清空等于丢掉旧内容）；返回值第二分量 = **是否成功**，调用方据此决定发不发 `SessionCleared`（失败绝不能清屏）。
pub async fn clear_session(wiring: &mut Wiring) -> (Vec<String>, bool) {
    // 换会话**之前**取旧路径 —— `new_session` 之后槽里已是新 id。
    let old = wiring.session_path().map(Path::to_path_buf);
    match wiring.new_session().await {
        Ok(path) => {
            let mut lines = vec!["Context cleared. The conversation starts fresh.".to_string()];
            match old.as_ref() {
                Some(prev) => {
                    lines.push(format!("Previous transcript kept at: {}", prev.display()))
                }
                // 一次性会话：没有落盘文件可保留 ⇒ 明说，别让用户以为找得回来。
                None => lines
                    .push("This session was not persisted; nothing was kept on disk.".to_string()),
            }
            if let Some(p) = path {
                lines.push(format!("New session: {}", p.display()));
            }
            (lines, true)
        }
        Err(e) => (vec![format!("Failed to clear context: {e}")], false),
    }
}

/// 「没有 model」的唯一提示文案（两个调用方共用，避免同一件事两种说法）。
fn no_model_lines() -> Vec<String> {
    vec!["Cannot compact: no model configured. Use /login.".to_string()]
}

/// 「现在不能 / 不必压」的**唯一判定处**：`Some(lines)` = 一行收场提示；两个调用方共用，分开写迟早漂移成「先打『正在压缩』再说无事可压」。
fn compact_blockers(
    configured: bool,
    messages: &[Message],
    policy: &ys_component::CompactPolicy,
    window: usize,
    fixed_prompt_tokens: usize,
) -> Option<Vec<String>> {
    // 无 model ⇒ 明确提示并收手。**绝不**退回 `clear_session`：那会把「压不了」变成「历史没了」。
    if !configured {
        return Some(no_model_lines());
    }
    // `plan()` 是纯同步函数、**不碰 model**；返回 `None` 表示消息太少或结构上无法同时保证摘要段与保留段非空。
    if ys_loop::plan(messages, policy, window, fixed_prompt_tokens).is_none() {
        return Some(vec!["Nothing to compact.".to_string()]);
    }
    None
}

/// 每轮固定开销（system prompt + 工具表 spec）叠进会话估算 —— 与 `CompactOutcome::estimated_tokens_*` 同口径，开始行与收场行报的是同一个数的前后两端。
fn estimated_occupancy(messages: &[Message], fixed_prompt_tokens: usize) -> usize {
    ys_loop::token::estimate_session_tokens(messages) + fixed_prompt_tokens
}

/// `/compact` 的**开场判定**：**开始提示必须早于真正开压**（摘要是独立模型调用，`compact` 一进去就 `await` 且中途无出站口）；判定与文案复用 `compact_blockers`，不会与收场行矛盾。
#[derive(Debug)]
pub enum CompactOpening {
    /// 现在不会压：`lines` 就是**唯一**输出（与收场行是同一行，不再有开始行）。
    Blocked(Vec<String>),
    /// 会压：先把 `line` 打给用户（开始提示），再等 [`compact`] 的收场行。
    Start(String),
}

/// 见 [`CompactOpening`]；入参与 [`compact`] 逐项对应且取自**同一份** config/agent（口径分叉会让开始行与收场行对不上）。`plan()` 算两次是可接受的：纯同步线性扫描。
pub fn compact_opening(
    wiring: &Wiring,
    policy: &ys_component::CompactPolicy,
    window: usize,
    fixed_prompt_tokens: usize,
) -> CompactOpening {
    let messages = wiring.session_messages();
    if let Some(lines) = compact_blockers(
        wiring.is_configured(),
        messages,
        policy,
        window,
        fixed_prompt_tokens,
    ) {
        return CompactOpening::Blocked(lines);
    }
    CompactOpening::Start(format!(
        "Compacting context (~{} tokens)…",
        estimated_occupancy(messages, fixed_prompt_tokens)
    ))
}

/// `/compact`：真压缩 —— 旧消息摘要成一条 checkpoint、尾部原样保留；无 model / 无事可压 / 摘要失败三条失败路径**都不碰 session 一个字节**（靠「什么都不做」降级，**绝不**退回清空）。`fixed_prompt_tokens` 是每轮重发却不在消息里的固定开销，传 `0` 会低估；`live_system` 作摘要请求的 `system` 以命中 KV cache。
pub async fn compact(
    wiring: &mut Wiring,
    policy: &ys_component::CompactPolicy,
    window: usize,
    fixed_prompt_tokens: usize,
    live_system: Option<&str>,
) -> Vec<String> {
    // model 与会话必须**同时**借出：`Wiring::ports` 是唯一的同时借出口（分开借会被借用检查器拦下）。
    let ports = wiring.ports();
    let Some(model) = ports.model else {
        return no_model_lines();
    };

    // 早退判定与 [`compact_opening`] **同一份实现**：开始行说「会压」，这里必须同结论。
    let messages = ports.session.messages();
    if let Some(lines) = compact_blockers(true, messages, policy, window, fixed_prompt_tokens) {
        return lines;
    }
    let Some(plan) = ys_loop::plan(messages, policy, window, fixed_prompt_tokens) else {
        // 不可达：`compact_blockers` 已用同一个 `plan()` 判过；保留一行而不是 `unwrap`（会话可能被换掉）。
        return vec!["Nothing to compact.".to_string()];
    };

    match ys_loop::execute(
        messages,
        &plan,
        model,
        policy,
        fixed_prompt_tokens,
        live_system,
    )
    .await
    {
        Ok(outcome) => {
            let before = outcome.estimated_tokens_before;
            let after = outcome.estimated_tokens_after;
            let summarized = outcome.summarized;
            let kept = outcome.kept;
            // 写回由**调用方**做（`execute` 不持有 session）—— 这正是「失败不丢历史」的结构保证。
            if let Err(e) = ports.session.replace_all(outcome.messages).await {
                return vec![format!("Compaction failed: {e}")];
            }
            vec![format!(
                "Compacted: ~{before} → ~{after} tokens ({summarized} summarized, {kept} kept)."
            )]
        }
        // `execute` 失败时它自己什么都没改 —— 这里**只**返回提示，不得「顺手」清掉会话。
        Err(e) => vec![format!("Compaction failed: {e}")],
    }
}

/// `/export [path]`：把会话文件复制到目标路径；`path` 为 `None` 时落点就是会话文件自身（= 确认已落盘）；一次性会话没有文件可导出，明确告知而非静默 no-op。**保持同步**：把非 `Sync` 的 `&Wiring` 借进跨 `await` 的 future 会让 app 循环失去 `Send`。
pub fn export(wiring: &Wiring, path: Option<PathBuf>) -> Vec<String> {
    let Some(source) = wiring.session_path().map(PathBuf::from) else {
        return vec!["Export: this session is not persisted — nothing to export.".to_string()];
    };
    let target = path.unwrap_or_else(|| source.clone());

    // **自拷贝护栏**：`fs::copy` 对「源 == 目标」会先截断目标 —— 那不是导出，是把会话清空。
    if is_same_file(&source, &target) {
        return vec![format!("Session already persisted at {}", source.display())];
    }

    match std::fs::copy(&source, &target) {
        Ok(bytes) => vec![format!(
            "Exported {} byte(s) to {}",
            bytes,
            target.display()
        )],
        Err(e) => vec![format!("Export failed: {e}")],
    }
}

/// 两个路径是否指向同一个文件（目标还不存在时 canonicalize 会失败，退回字面比较）。
fn is_same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(real_a), Ok(real_b)) => real_a == real_b,
        _ => a == b,
    }
}

/// 列出会话目录下的既有会话（`/resume` 无参的能力）：**同步**调用，单次总成本毫秒量级，不为此引入 `spawn_blocking`；不落盘、不发网络。
pub fn list_sessions(dir: &Path) -> Vec<SessionSummary> {
    ys_wiring::sessions::list(dir)
}

/// 会话恢复摘要的用户可见文案：只列实际发生的修复，不输出「0 个」这类噪声。
pub fn session_recovery_notice(recovery: ys_session::SessionRecovery) -> String {
    let mut parts = Vec::new();
    if recovery.repaired_tool_calls > 0 {
        let noun = if recovery.repaired_tool_calls == 1 {
            "tool call"
        } else {
            "tool calls"
        };
        parts.push(format!(
            "synthesized error results for {} interrupted {noun}",
            recovery.repaired_tool_calls
        ));
    }
    if recovery.normalized_tool_arguments > 0 {
        let noun = if recovery.normalized_tool_arguments == 1 {
            "tool call"
        } else {
            "tool calls"
        };
        parts.push(format!(
            "normalized {} {noun} with non-object arguments",
            recovery.normalized_tool_arguments
        ));
    }
    if recovery.skipped_lines > 0 {
        let noun = if recovery.skipped_lines == 1 {
            "line"
        } else {
            "lines"
        };
        parts.push(format!(
            "skipped {} corrupt session {noun}",
            recovery.skipped_lines
        ));
    }
    format!("Session recovery: {}.", parts.join("; "))
}

/// 一次成功的运行期恢复 —— `app_loop` 据此完成提交步与出站；**不放进 `ys-protocol`**（它是 app 侧中间产物）。
pub struct ResumedSession {
    pub summary: SessionSummary,
    /// 目标会话 meta 的 thinking 开关（`app_loop` 用它重设进程级镜像，见 I9）。
    pub thinking_visible: bool,
    /// 目标会话 meta 的工作树路径；`None` = 未绑定工作树（回共享工作区），**绝不**回退成调用方 cwd（那会静默扩大可写根）。
    pub workspace: Option<PathBuf>,
    /// 目标会话的完整历史（`app_loop` 随 `SessionResumed` 交给 UI 回放）；共享句柄，不复制。
    pub history: SharedHistory,
    /// 目标会话 meta 记录的角色名（`None` = general）；`app_loop` 据此判恢复判据。
    pub agent: Option<String>,
}

/// `/resume` 的运行期恢复：**所有可失败步前置到替换会话之前** —— `wiring.resume_into` 之后只有不可失败的提交步，任一步失败都只回一条文案、**不改动**会话/模型/thinking/统计。
pub async fn resume_session(
    cfg: &mut Config,
    wiring: &mut Wiring,
    state: &StateStore,
    target: &str,
) -> (Vec<String>, Option<ResumedSession>) {
    // 1. 目录：内存会话无目录可扫（生产恒有）。
    let Some(dir) = wiring.sessions_dir_path().map(Path::to_path_buf) else {
        return (
            vec!["Cannot resume: this session is not persisted.".to_string()],
            None,
        );
    };
    // 2. 解析目标（id 或路径）—— 失败 ⇒ 只报错，状态未动。
    let path = match ys_wiring::sessions::resolve(&dir, target) {
        Ok(p) => p,
        Err(e) => return (vec![e], None),
    };
    // 3. 读目标 meta（只读首行）—— 复用启动期的读法。
    let meta = ys_wiring::sessions::read_meta(&path);
    // 目标会话记录的思考档位（`None` = 未设置 ⇒ provider 默认）。
    let effort = meta.as_ref().and_then(|m| m.effort);
    // 4. **纯解析**模型四字段（不写 `cfg`）；无可用凭证 ⇒ 报错、状态未动。
    let saved = state.load();
    let Some(choice) = crate::resolve_model_from_meta(cfg, meta.as_ref(), Some(&saved)) else {
        return (
            vec!["Cannot resume: no usable API credentials for this session.".to_string()],
            None,
        );
    };
    // 5. 用**候选四字段**构建候选 model（不改动 `cfg` 的可见状态）—— 构建失败 ⇒ 报错。
    let Some(built) = build_candidate_model(cfg, &choice, effort) else {
        return (
            vec!["Cannot resume: failed to build a model for this session.".to_string()],
            None,
        );
    };
    // 6. 替换会话（`open` 成功才替换）。
    let meta = match wiring.resume_into(path.clone()).await {
        Ok(m) => m,
        Err(e) => return (vec![format!("Failed to resume session: {e}")], None),
    };
    // 7. 提交（此后不得再有失败路径）：写回 `cfg` 四字段 + 交给接线器。
    cfg.provider = choice.provider;
    cfg.api_base = Some(choice.api_base);
    cfg.api_key = Some(choice.api_key);
    // 档 1 原样保留：不写模型格（写 meta.model 会换掉刚用当前模型构建出来的实例）；其余档落 user_model（D13），未记录则清。
    if !choice.preserve {
        cfg.user_model = meta.as_ref().and_then(|m| m.model.clone());
    }
    cfg.effort = effort;
    wiring.set_model(Some(built));

    let recovery = wiring.take_recovery();
    let summary = session_summary(&path, meta.as_ref());
    let thinking_visible = meta.as_ref().map(|m| m.thinking_visible).unwrap_or(false);
    let workspace = meta.as_ref().and_then(|m| m.workspace.clone());
    let history = SharedHistory::new(wiring.shared_messages());
    let mut lines = vec![format!("Resumed session: {}", summary.id)];
    if let Some(recovery) = recovery {
        lines.push(session_recovery_notice(recovery));
    }
    (
        lines,
        Some(ResumedSession {
            summary,
            thinking_visible,
            workspace,
            history,
            agent: meta.as_ref().and_then(|m| m.agent.clone()),
        }),
    )
}

/// 用**候选四字段 + 候选档位**构建 model，但**不改动 `cfg` 对外可见的状态**：就地换入、同步构建、随即还原（全程在任一 `await` 之前）。还原不是 RAII —— **factory 不得 panic**，否则栈展开会跳过还原、把候选凭证留在 `cfg` 里。
fn build_candidate_model(
    cfg: &mut Config,
    choice: &crate::ModelChoice,
    effort: Option<EffortLevel>,
) -> Option<Box<dyn Model>> {
    let prev_provider = cfg.provider.take();
    let prev_api_base = cfg.api_base.take();
    let prev_api_key = cfg.api_key.take();
    // 候选模型名经 `user_model` 生效（`effective_model()` 首读它），故不碰 `cfg.model`。
    let prev_model = cfg.user_model.replace(choice.model.clone());
    let prev_effort = std::mem::replace(&mut cfg.effort, effort);
    cfg.provider = choice.provider.clone();
    cfg.api_base = Some(choice.api_base.clone());
    cfg.api_key = Some(choice.api_key.clone());
    let built = cfg.build_model();
    cfg.provider = prev_provider;
    cfg.api_base = prev_api_base;
    cfg.api_key = prev_api_key;
    cfg.user_model = prev_model;
    cfg.effort = prev_effort;
    built
}

/// 由目标会话路径 + 其 meta 构造一条 [`SessionSummary`]（`sessions::list` 的单文件版）：`title` 与 `sessions::list` **同源**，改缺省标题只需改一处。
pub(crate) fn session_summary(path: &Path, meta: Option<&SessionMeta>) -> SessionSummary {
    let id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(UNIX_EPOCH);
    let title = meta
        .and_then(|m| m.title.as_deref())
        .map(ys_wiring::sessions::derive_title)
        .unwrap_or_else(|| ys_wiring::sessions::DEFAULT_TITLE.to_string());
    let (input_tokens, output_tokens) = meta
        .map(|m| (m.input_tokens, m.output_tokens))
        .unwrap_or((0, 0));
    SessionSummary {
        id,
        path: path.to_path_buf(),
        mtime,
        title,
        input_tokens,
        output_tokens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use std::sync::atomic::{AtomicU64, Ordering};

    use ys_core::{ContentBlock, Message, Role};
    use ys_event::CollectingSink;
    use ys_model::{MockModel, Model, ModelError, ModelEventSink, ModelRequest, ModelResponse};
    use ys_session::SessionRecovery;

    /// 一条 `tokens` 量级的文本消息（估算器是「字节 / 4」，故长度取整数倍让切分边界可精确断言）。
    fn tagged_message(role: Role, tag: &str, tokens: usize) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text {
                text: format!("{tag}{}", "a".repeat(tokens * 4)),
            }],
        }
    }

    /// 往当前会话灌 `n` 条各 `tokens` 量级的消息（User / Assistant 交替）。
    async fn seed(wiring: &mut Wiring, n: usize, tokens: usize) {
        for i in 0..n {
            let role = if i % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            };
            wiring
                .ports()
                .session
                .append(tagged_message(role, &format!("m{i}"), tokens))
                .await
                .unwrap();
        }
    }

    /// 拼出一条消息里的全部文本块。
    fn text_of(msg: &Message) -> String {
        msg.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// 测试目录名：**进程内原子序号 + `process::id()`**（并行安全，血液教训）。
    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "yushan_capabilities_{tag}_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn session_recovery_notice_lists_only_observed_repairs() {
        assert_eq!(
            session_recovery_notice(SessionRecovery {
                repaired_tool_calls: 1,
                normalized_tool_arguments: 0,
                skipped_lines: 0,
            }),
            "Session recovery: synthesized error results for 1 interrupted tool call."
        );
        assert_eq!(
            session_recovery_notice(SessionRecovery {
                repaired_tool_calls: 2,
                normalized_tool_arguments: 0,
                skipped_lines: 3,
            }),
            "Session recovery: synthesized error results for 2 interrupted tool calls; \
             skipped 3 corrupt session lines."
        );
        assert_eq!(
            session_recovery_notice(SessionRecovery {
                repaired_tool_calls: 0,
                normalized_tool_arguments: 0,
                skipped_lines: 1,
            }),
            "Session recovery: skipped 1 corrupt session line."
        );
        // 非对象参数的自愈必须单独可见：不报的话用户不知道「为何之前一直 400」。
        assert_eq!(
            session_recovery_notice(SessionRecovery {
                repaired_tool_calls: 0,
                normalized_tool_arguments: 2,
                skipped_lines: 0,
            }),
            "Session recovery: normalized 2 tool calls with non-object arguments."
        );
        // 三个通道同时发生时按固定顺序拼接（repaired → normalized → skipped）。
        assert_eq!(
            session_recovery_notice(SessionRecovery {
                repaired_tool_calls: 1,
                normalized_tool_arguments: 1,
                skipped_lines: 1,
            }),
            "Session recovery: synthesized error results for 1 interrupted tool call; \
             normalized 1 tool call with non-object arguments; \
             skipped 1 corrupt session line."
        );
    }

    /// 测试 model：`build_model` 的产物，只需满足 `Model`。
    struct DummyModel;

    #[async_trait::async_trait]
    impl Model for DummyModel {
        fn model_id(&self) -> &str {
            "dummy"
        }
        async fn complete(
            &self,
            _request: ModelRequest,
            _sink: &mut dyn ModelEventSink,
        ) -> Result<ModelResponse, ModelError> {
            unimplemented!("test dummy")
        }
    }

    /// 指向临时 config.toml 的 Config（默认 provider 目录保持不变）。
    fn test_config() -> (Config, PathBuf) {
        // `from_env` 的 `getenv` 必须与改写这些 env 的用例串行（getenv/setenv 并发即数据竞争）；本函数同步，guard 恰好覆盖这一次读。
        let _guard = crate::test_env::env_lock();

        let dir = temp_dir("auth");
        let mut config = Config::blank();
        config.registry.set_auth_override(dir.join("config.toml"));
        config.set_model_factory(|cfg| {
            if cfg.api_base.is_some() && cfg.api_key.is_some() {
                Some(Box::new(DummyModel))
            } else {
                None
            }
        });
        (config, dir)
    }

    fn test_state() -> (StateStore, PathBuf) {
        let dir = temp_dir("state");
        let mut store = StateStore::new();
        store.set_override(dir.join("state.toml"));
        (store, dir)
    }

    fn test_wiring() -> Wiring {
        Wiring::ephemeral(None, Box::new(CollectingSink::new()))
    }

    /// 测试用目录：`id` 列表 ⇒ `ApiModel`（不带窗口）。
    fn catalog(ids: &[&str]) -> Vec<ApiModel> {
        ids.iter()
            .map(|id| ApiModel {
                id: (*id).into(),
                owned_by: None,
                name: None,
                context_window: None,
                kind: None,
                api: None,
            })
            .collect()
    }

    /// `/login` 成功路径：config 三字段被填、auth 落盘、接线器拿到 model；起始模型 = 目录第一条。
    #[test]
    fn test_login_success_sets_config_wiring_and_auth_file() {
        let (mut config, dir) = test_config();
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();
        assert!(wiring.model_id().is_none());

        let out = login(
            &mut config,
            &mut wiring,
            &state,
            "deepseek",
            "sk-test",
            None,
            Some(&catalog(&["deepseek-flash", "deepseek-v4-pro"])),
        );

        assert_eq!(config.provider.as_deref(), Some("deepseek"));
        assert_eq!(config.api_base.as_deref(), Some("https://api.deepseek.com"));
        assert_eq!(config.api_key.as_deref(), Some("sk-test"));
        assert_eq!(
            config.user_model.as_deref(),
            Some("deepseek-flash"),
            "起始模型 = 目录第一条（D13：写 user_model）"
        );
        assert_eq!(wiring.model_id(), Some("dummy"), "应经 factory 构建 model");
        assert!(
            out.iter().any(|l| l.contains("Logged in to deepseek")),
            "{out:?}"
        );

        // 凭证真的落盘了（新 registry 重读）
        let mut reloaded = crate::provider::ProviderRegistry::new();
        reloaded.set_auth_override(dir.join("config.toml"));
        reloaded.load_auth();
        let entry = reloaded.auth_for("deepseek").expect("应已落盘");
        assert_eq!(entry.api_key, "sk-test");
        assert_eq!(entry.model, "deepseek-flash");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// **拿不到目录 ⇒ 只存凭证、不动端点与模型**：把上一家的模型名发到这一家的 base 只会换来 400。
    #[test]
    fn test_login_without_catalog_keeps_credentials_only() {
        let (mut config, dir) = test_config();
        config.provider = Some("minimax".into());
        config.api_base = Some("https://api.minimax.chat/v1".into());
        config.api_key = Some("sk-mm".into());
        config.model = "MiniMax-M3".into();
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = login(
            &mut config,
            &mut wiring,
            &state,
            "deepseek",
            "sk-test",
            None,
            None,
        );

        assert_eq!(
            config.provider.as_deref(),
            Some("minimax"),
            "未取到目录 ⇒ 不切端点：{out:?}"
        );
        assert_eq!(
            config.effective_model(),
            "MiniMax-M3",
            "未取到目录 ⇒ 不改模型"
        );
        assert!(
            out.iter()
                .any(|l| l.contains("Could not read the model list")),
            "应明确告知并给出点名路径：{out:?}"
        );
        // 凭证照样落盘（key 是好的，只是这次读不到目录）
        let mut reloaded = crate::provider::ProviderRegistry::new();
        reloaded.set_auth_override(dir.join("config.toml"));
        reloaded.load_auth();
        assert_eq!(
            reloaded.auth_for("deepseek").map(|e| e.api_key.as_str()),
            Some("sk-test")
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// 未知 provider：给出可用列表，**不改任何状态**。
    #[test]
    fn test_login_unknown_provider_reports_and_changes_nothing() {
        let (mut config, dir) = test_config();
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = login(
            &mut config,
            &mut wiring,
            &state,
            "nope",
            "sk-test",
            None,
            None,
        );

        assert_eq!(out.len(), 1);
        assert!(out[0].contains("Unknown provider: nope"), "{out:?}");
        assert!(out[0].contains("deepseek"), "应列出可用 provider：{out:?}");
        assert!(config.api_key.is_none(), "不得改 config");
        assert!(config.provider.is_none());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// `custom` provider 且 `config.api_base` 为空 → 提示提供 API base URL，**不静默失败**、也不落盘空 base 的 auth。
    #[test]
    fn test_login_custom_without_api_base_hints_api_base_url() {
        let (mut config, dir) = test_config();
        config.api_base = None;
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = login(
            &mut config,
            &mut wiring,
            &state,
            "custom",
            "sk-test",
            None,
            None,
        );

        assert!(
            out.iter().any(|l| l.contains("API base URL")),
            "应提示填 API base URL：{out:?}"
        );
        assert!(config.api_key.is_none(), "不得半途写入凭证");
        assert!(!dir.join("config.toml").exists(), "不得落盘半截凭证");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// `custom` provider 回退到 `config.api_base`。
    #[test]
    fn test_login_custom_falls_back_to_config_api_base() {
        let (mut config, dir) = test_config();
        config.api_base = Some("https://custom.example.com".into());
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = login(
            &mut config,
            &mut wiring,
            &state,
            "custom",
            "sk-test",
            None,
            Some(&catalog(&["custom-model"])),
        );

        assert_eq!(
            config.api_base.as_deref(),
            Some("https://custom.example.com")
        );
        assert_eq!(wiring.model_id(), Some("dummy"));
        assert!(out.iter().any(|l| l.contains("✓ Logged in")), "{out:?}");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// `requested_api_base`（UI 追问到的 URL）**必须优先于** `config.api_base`，否则 TUI 里填的 URL 会被旧值悄悄盖掉。
    #[test]
    fn test_login_custom_uses_requested_api_base_over_config() {
        let (mut config, dir) = test_config();
        config.api_base = Some("https://stale-from-env.example.com".into());
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = login(
            &mut config,
            &mut wiring,
            &state,
            "custom",
            "sk-test",
            Some("https://typed-in-tui.example.com/v1"),
            Some(&catalog(&["custom-model"])),
        );

        assert_eq!(
            config.api_base.as_deref(),
            Some("https://typed-in-tui.example.com/v1"),
            "用户显式填的 URL 优先于环境变量"
        );
        assert_eq!(wiring.model_id(), Some("dummy"), "应能据此构建 model");
        assert!(out.iter().any(|l| l.contains("✓ Logged in")), "{out:?}");

        // 落盘的也是用户填的那个 URL
        let mut reloaded = crate::provider::ProviderRegistry::new();
        reloaded.set_auth_override(dir.join("config.toml"));
        reloaded.load_auth();
        assert_eq!(
            reloaded.auth_for("custom").map(|e| e.api_base.as_str()),
            Some("https://typed-in-tui.example.com/v1")
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// 空白串的 `requested_api_base` 视同「未提供」—— 不得拿空 base 覆盖内置 base。
    #[test]
    fn test_login_blank_requested_api_base_falls_back_to_builtin() {
        let (mut config, dir) = test_config();
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = login(
            &mut config,
            &mut wiring,
            &state,
            "deepseek",
            "sk-test",
            Some("   "),
            Some(&catalog(&["deepseek-flash"])),
        );

        assert_eq!(
            config.api_base.as_deref(),
            Some("https://api.deepseek.com"),
            "空白 URL 不得覆盖内置 base"
        );
        assert!(out.iter().any(|l| l.contains("✓ Logged in")), "{out:?}");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// `/model <name>`：config.model 更新 + 接线器换 model + state 落盘。
    #[test]
    fn test_set_model_switches_config_wiring_and_state() {
        let (mut config, dir) = test_config();
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-x".into());
        config.provider = Some("deepseek".into());
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = set_model(&mut config, &mut wiring, &state, "deepseek-reasoner", None);

        assert_eq!(config.effective_model(), "deepseek-reasoner");
        assert_eq!(wiring.model_id(), Some("dummy"), "应重建并交给接线器");
        assert_eq!(
            state.load().last_active_model.as_deref(),
            Some("deepseek-reasoner")
        );
        assert!(
            out.iter().any(|l| l.contains("Model switched to")),
            "{out:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// 缺凭证时 `/model`：config 记下名字，接线器**置空**（不留下会骗人的旧模型）。
    #[test]
    fn test_set_model_without_credentials_clears_wiring_model() {
        let (mut config, dir) = test_config();
        let (state, state_dir) = test_state();
        let mut wiring =
            Wiring::ephemeral(Some(Box::new(DummyModel)), Box::new(CollectingSink::new()));
        assert!(wiring.model_id().is_some());

        let out = set_model(&mut config, &mut wiring, &state, "gpt-4o", None);

        assert_eq!(config.effective_model(), "gpt-4o");
        assert!(
            wiring.model_id().is_none(),
            "构建失败 → 接线器不得留着旧模型"
        );
        assert!(
            out.iter().any(|l| l.contains("Cannot build model")),
            "{out:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// U5：`set_websearch` 写盘 + 更新内存 + 热生效三处一致；空值删键；写盘失败 ⇒ 内存与链不变。
    #[test]
    fn test_set_websearch_persists_updates_memory_and_chain() {
        use ys_tools_web::{FetchedDir, WebConfig};
        let dir = temp_dir("set_websearch");
        let path = dir.join("config.toml");
        // 用户注释与未知键必须保留（单键编辑）。
        std::fs::write(&path, "# keep me\n[other]\nk = 1\n").unwrap();

        let mut config = Config::blank();
        config.set_user_config_path(path.clone());
        let web = WebConfig::from_config(
            config.websearch().clone(),
            FetchedDir::Temp(dir.join("fetched")),
            None,
        );
        assert!(web.backends().is_empty(), "前提：初始链空");

        // ① 写入 tavily_key：盘上 / 内存 / 链三处一致。
        let out = set_websearch(&mut config, &web, "tavily_key", " tvly-1 ");
        assert!(out[0].contains("Saved tavily_key"), "{out:?}");
        assert!(out[0].contains("tavily"), "回显应带当前链：{out:?}");
        assert_eq!(config.websearch().tavily_key.as_deref(), Some("tvly-1"));
        assert_eq!(web.backends().len(), 1, "热生效：链里应有 tavily");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("tavily_key = \"tvly-1\""), "{raw}");
        assert!(
            raw.contains("# keep me") && raw.contains("[other]"),
            "注释与未知键必须保留：{raw}"
        );

        // ② 空值 = 删键：盘上 / 内存 / 链都回退。
        let out = set_websearch(&mut config, &web, "tavily_key", "   ");
        assert!(out[0].contains("Removed tavily_key"), "{out:?}");
        assert_eq!(config.websearch().tavily_key, None);
        assert!(web.backends().is_empty(), "删键后链应变空");
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("tavily_key")
        );
        // ③ 元宝键同样走完写盘 + 内存 + 热生效。
        let out = set_websearch(&mut config, &web, "yuanbao_key", " sk-yb ");
        assert!(out[0].contains("Saved yuanbao_key"), "{out:?}");
        assert!(out[0].contains("yuanbao"), "回显链应含 yuanbao：{out:?}");
        assert_eq!(config.websearch().yuanbao_key.as_deref(), Some("sk-yb"));
        assert_eq!(
            web.backends()
                .into_iter()
                .map(|b| b.kind)
                .collect::<Vec<_>>(),
            vec![ys_tools_web::Kind::Yuanbao],
            "热生效：链里应有 yuanbao"
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("yuanbao_key = \"sk-yb\""),
            "应写进 config.toml"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 写盘失败（父路径是文件）⇒ 只报 Warning，内存与后端链都不变。
    #[test]
    fn test_set_websearch_write_failure_keeps_memory_and_chain() {
        use ys_tools_web::{FetchedDir, WebConfig};
        let dir = temp_dir("set_websearch_fail");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"not a dir").unwrap();
        // `blocker/config.toml` 之父是文件 ⇒ 不可能创建目录。
        let path = blocker.join("config.toml");

        let mut config = Config::blank();
        config.set_user_config_path(path);
        let web = WebConfig::from_config(
            config.websearch().clone(),
            FetchedDir::Temp(dir.join("fetched")),
            None,
        );

        let out = set_websearch(&mut config, &web, "tavily_key", "tvly-1");
        assert!(out[0].contains("warning:"), "{out:?}");
        assert_eq!(config.websearch().tavily_key, None, "写盘失败不得改内存");
        assert!(web.backends().is_empty(), "写盘失败不得改后端链");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/model` 的输出带**窗口值与来源**：声明值超上限时并列 effective 与声明值并标 `(capped)`，否则保持单值。
    #[test]
    fn test_set_model_reports_context_window_and_source() {
        // 上限可调，测试只锚「机制」：声明值取「比上限多一点」以稳定跨入封顶分支。
        let cap = crate::config::DEFAULT_CONTEXT_CAP_TOKENS;
        let over_cap = cap + 100_000;

        let (mut config, dir) = test_config();
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-x".into());
        config.provider = Some("deepseek".into());

        // 用户级窗口覆盖：走 `config.toml` 的覆盖机制（用户动作，不改代码路径）。
        let cfg_dir = temp_dir("user_config");
        let cfg_path = cfg_dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            format!("[context_window]\ndeepseek-reasoner = {over_cap}\n"),
        )
        .unwrap();
        config.load_user_config(&cfg_path);

        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = set_model(&mut config, &mut wiring, &state, "deepseek-reasoner", None);
        assert!(
            out.iter().any(|l| l
                == &format!("Context window: {cap} / {over_cap} (capped) (source: user override)")),
            "窗口值与来源都要报出来，封顶时并列：{out:?}"
        );

        // 换模型 ⇒ 来源跟着变（内建兜底表）；1M 声明值被默认上限封顶。
        let out = set_model(&mut config, &mut wiring, &state, "MiniMax-M3", None);
        assert!(
            out.iter().any(|l| l
                == &format!("Context window: {cap} / 1000000 (capped) (source: builtin table)")),
            "换模型后来源要跟着变：{out:?}"
        );

        // 再换到没人报过窗口的模型 ⇒ 兜底默认值（同样被默认上限封顶）。
        let out = set_model(&mut config, &mut wiring, &state, "my-local-model", None);
        assert!(
            out.iter().any(
                |l| l == &format!("Context window: {cap} / 1000000 (capped) (source: default)")
            ),
            "未知模型回退默认值：{out:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
        let _ = std::fs::remove_dir_all(&cfg_dir);
    }

    /// 声明值**不超上限**时保持单值 —— 逐字节沿用既有输出（不加 `(capped)`）。
    #[test]
    fn test_set_model_reports_single_window_when_not_capped() {
        let (mut config, dir) = test_config();
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-x".into());
        config.provider = Some("deepseek".into());

        // 128k 声明值 < 默认上限 ⇒ effective == declared。
        let cfg_dir = temp_dir("user_config_uncapped");
        let cfg_path = cfg_dir.join("config.toml");
        std::fs::write(&cfg_path, "[context_window]\nsmall-model = 128000\n").unwrap();
        config.load_user_config(&cfg_path);

        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = set_model(&mut config, &mut wiring, &state, "small-model", None);
        assert!(
            out.iter()
                .any(|l| l == "Context window: 128000 (source: user override)"),
            "未封顶时保持单值：{out:?}"
        );
        assert!(
            !out.iter().any(|l| l.contains("(capped)")),
            "未封顶不得出现 (capped)：{out:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
        let _ = std::fs::remove_dir_all(&cfg_dir);
    }

    /// `/logout`：auth 落盘被移除、config 清空、接线器 model 置空、state 复位；且**不得清掉 `theme`**（它们写 `state.toml` 时若整份构造就会连主题一起抹掉）。
    #[test]
    fn test_login_and_logout_preserve_theme() {
        let (mut config, _dir) = test_config();
        let (state, state_dir) = test_state();
        // 前置：state.toml 里已有主题偏好。
        let mut st = state.load();
        st.theme = Some("nord".into());
        state.save(&st).unwrap();

        let mut wiring = test_wiring();
        let _ = login(
            &mut config,
            &mut wiring,
            &state,
            "deepseek",
            "sk-test",
            None,
            Some(&catalog(&["deepseek-flash"])),
        );
        assert_eq!(
            state.load().theme.as_deref(),
            Some("nord"),
            "login 不得清掉 theme"
        );

        // `/logout` 同理：只清凭证与 provider/model，主题留下。
        let _ = logout(&mut config, &mut wiring, &state);
        let after = state.load();
        assert_eq!(
            after.theme.as_deref(),
            Some("nord"),
            "logout 不得清掉 theme"
        );
        assert!(after.last_active_provider.is_none());
        assert!(after.last_active_model.is_none());

        let _ = std::fs::remove_dir_all(state_dir);
    }

    #[test]
    fn test_logout_clears_everything() {
        let (mut config, dir) = test_config();
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-x".into());
        config.provider = Some("deepseek".into());
        config
            .registry
            .save_auth(
                "deepseek",
                &AuthEntry {
                    api_base: "https://api.deepseek.com".into(),
                    api_key: "sk-x".into(),
                    model: "deepseek-chat".into(),
                },
            )
            .unwrap();
        let (state, state_dir) = test_state();
        state
            .save(&AppState {
                last_active_provider: Some("deepseek".into()),
                last_active_model: Some("deepseek-chat".into()),
                ..Default::default()
            })
            .unwrap();
        let mut wiring =
            Wiring::ephemeral(Some(Box::new(DummyModel)), Box::new(CollectingSink::new()));

        let out = logout(&mut config, &mut wiring, &state);

        assert!(config.api_base.is_none());
        assert!(config.api_key.is_none());
        assert!(config.provider.is_none());
        assert!(wiring.model_id().is_none());
        assert!(out.iter().any(|l| l.contains("Logged out")), "{out:?}");

        let mut reloaded = crate::provider::ProviderRegistry::new();
        reloaded.set_auth_override(dir.join("config.toml"));
        reloaded.load_auth();
        assert!(reloaded.auth_for("deepseek").is_none(), "凭证应从磁盘移除");
        assert_eq!(state.load(), AppState::default(), "state 应复位");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// `/new`（持久会话）：换到新文件，旧文件保留。
    #[tokio::test]
    async fn test_new_session_switches_session_file() {
        use ys_session::{JsonlSession, Session as _};

        let dir = temp_dir("newsession");
        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        let old = wiring.session_path().unwrap().to_path_buf();
        wiring
            .ports()
            .session
            .append(ys_core::Message {
                role: ys_core::Role::User,
                content: vec![ys_core::ContentBlock::Text { text: "hi".into() }],
            })
            .await
            .unwrap();

        let out = new_session(&mut wiring).await;

        let new = wiring.session_path().unwrap().to_path_buf();
        assert_ne!(old, new);
        assert!(old.exists(), "旧会话文件保留");
        // `/new` 惰性：只换句柄，未追加前不落盘新文件。
        assert!(!new.exists(), "/new 不预建空文件");
        assert!(wiring.session_messages().is_empty());
        assert!(out[0].contains("New conversation started"), "{out:?}");
        // 追加后新文件才落盘，且是可读的 jsonl。
        wiring
            .ports()
            .session
            .append(ys_core::Message {
                role: ys_core::Role::User,
                content: vec![ys_core::ContentBlock::Text { text: "new".into() }],
            })
            .await
            .unwrap();
        assert!(new.exists(), "追加后新会话文件落盘");
        let reopened = JsonlSession::open(&new).await.unwrap();
        assert_eq!(reopened.messages().len(), 1, "新文件只含新会话内容");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/clear`（持久会话）：换到新文件、旧文件**一字不丢**，文案交代旧路径。
    #[tokio::test]
    async fn clear_session_keeps_old_file() {
        use ys_session::{JsonlSession, Session as _};

        let dir = temp_dir("clearsession");
        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        let old = wiring.session_path().unwrap().to_path_buf();
        for text in ["hi", "there"] {
            wiring
                .ports()
                .session
                .append(ys_core::Message {
                    role: ys_core::Role::User,
                    content: vec![ys_core::ContentBlock::Text { text: text.into() }],
                })
                .await
                .unwrap();
        }

        let (out, ok) = clear_session(&mut wiring).await;

        assert!(ok, "持久会话换文件应成功：{out:?}");
        let new = wiring.session_path().unwrap().to_path_buf();
        assert_ne!(old, new, "应换到新会话文件");
        assert!(wiring.session_messages().is_empty(), "上下文已清空");
        assert!(
            out.iter().any(|l| l.contains(&old.display().to_string())),
            "文案必须交代旧会话文件去向：{out:?}"
        );
        assert!(
            out.iter().any(|l| l.contains("Context cleared")),
            "首行应是清理提示：{out:?}"
        );
        // 旧文件仍在，且内容一字未动（换文件而非原地清空）。
        assert!(old.exists(), "旧会话文件必须保留");
        let reopened = JsonlSession::open(&old).await.unwrap();
        assert_eq!(reopened.messages().len(), 2, "旧文件内容不得被重写");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/clear`（一次性会话）：没有落盘文件可保留 ⇒ 文案明说，别让用户以为找得回来。
    #[tokio::test]
    async fn clear_session_ephemeral_says_nothing_kept() {
        let mut wiring = Wiring::ephemeral(None, Box::new(CollectingSink::new()));
        wiring
            .ports()
            .session
            .append(ys_core::Message {
                role: ys_core::Role::User,
                content: vec![ys_core::ContentBlock::Text { text: "hi".into() }],
            })
            .await
            .unwrap();

        let (out, ok) = clear_session(&mut wiring).await;

        assert!(ok, "一次性会话换会话也应成功：{out:?}");
        assert!(wiring.session_messages().is_empty(), "上下文已清空");
        assert!(
            out.iter().any(|l| l.contains("nothing was kept on disk")),
            "必须明说没有落盘文件可保留：{out:?}"
        );
        assert!(
            !out.iter().any(|l| l.contains("Previous transcript")),
            "一次性会话没有旧路径可报：{out:?}"
        );
    }

    /// `/clear`（失败）：报一行错误且 `ok == false`，**原会话一字不动**（`sessions_dir` 被普通文件占住即稳定复现失败）。
    #[tokio::test]
    async fn clear_session_reports_failure_without_clearing() {
        let root = temp_dir("clearsession_fail");
        let dir = root.join("sessions");
        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        wiring
            .ports()
            .session
            .append(ys_core::Message {
                role: ys_core::Role::User,
                content: vec![ys_core::ContentBlock::Text { text: "hi".into() }],
            })
            .await
            .unwrap();
        let before = wiring.session_messages().to_vec();
        let old_path = wiring.session_path().map(Path::to_path_buf);

        // 把落盘目录换成一个普通文件 —— 下一次换会话必然失败。
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, b"not a dir").unwrap();

        let (out, ok) = clear_session(&mut wiring).await;

        assert!(
            !ok,
            "换会话失败时必须返回 false（否则调用方会清屏）：{out:?}"
        );
        assert_eq!(out.len(), 1, "失败只报一行：{out:?}");
        assert!(
            out[0].starts_with("Failed to clear context"),
            "失败文案：{out:?}"
        );
        assert_eq!(
            wiring.session_messages(),
            before.as_slice(),
            "换会话失败时原会话消息必须原样保留"
        );
        assert_eq!(
            wiring.session_path().map(Path::to_path_buf),
            old_path,
            "失败时不得换会话文件"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// **开场判定：会压时给一行带估算值的开始行** —— 估算口径必须与 [`compact`] 收场行同源（含 `fixed_prompt_tokens`）。
    #[tokio::test]
    async fn test_compact_opening_reports_estimated_occupancy() {
        let dir = temp_dir("compact_opening_start");
        let model = MockModel::new("mock");
        let mut wiring = Wiring::persistent_new(
            Some(Box::new(model)),
            Box::new(CollectingSink::new()),
            dir.clone(),
        )
        .await
        .unwrap();
        seed(&mut wiring, 6, 100).await;

        let policy = ys_component::CompactPolicy::default();
        let fixed = 777;
        let expected = ys_loop::token::estimate_session_tokens(wiring.session_messages()) + fixed;
        match compact_opening(&wiring, &policy, 3000, fixed) {
            CompactOpening::Start(line) => {
                assert_eq!(line, format!("Compacting context (~{expected} tokens)…"));
            }
            other => panic!("应判定为会压：{other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **开场判定：压不了的两种情形各给一行收场提示**，且**不**说「正在压缩」（与 [`compact`] 早退同一份判定）。
    #[tokio::test]
    async fn test_compact_opening_blocks_with_a_single_line() {
        let policy = ys_component::CompactPolicy::default();

        // ① 无 model。
        let dir = temp_dir("compact_opening_no_model");
        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        seed(&mut wiring, 6, 100).await;
        match compact_opening(&wiring, &policy, 3000, 0) {
            CompactOpening::Blocked(lines) => {
                assert_eq!(lines.len(), 1, "只给一行：{lines:?}");
                assert!(lines[0].contains("no model configured"), "{lines:?}");
            }
            other => panic!("无 model 时必须拦下：{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);

        // ② 消息太少（`plan()` 返回 `None`）。
        let dir = temp_dir("compact_opening_too_few");
        let model = MockModel::new("mock"); // 队列为空：被调用即 panic
        let mut wiring = Wiring::persistent_new(
            Some(Box::new(model)),
            Box::new(CollectingSink::new()),
            dir.clone(),
        )
        .await
        .unwrap();
        seed(&mut wiring, 1, 100).await;
        match compact_opening(&wiring, &policy, 3000, 0) {
            CompactOpening::Blocked(lines) => {
                assert_eq!(lines, vec!["Nothing to compact.".to_string()]);
            }
            other => panic!("无事可压时必须拦下：{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B2：固定开销吃光保留预算时，`/compact` 与开场判定同口径地退化为保留末条。
    #[tokio::test]
    async fn test_compact_deducts_fixed_prompt_tokens_from_keep_budget() {
        let dir = temp_dir("compact_fixed_budget");
        let model = MockModel::new("mock");
        model.push_text("HANDOFF SUMMARY");
        let mut wiring = Wiring::persistent_new(
            Some(Box::new(model)),
            Box::new(CollectingSink::new()),
            dir.clone(),
        )
        .await
        .unwrap();
        seed(&mut wiring, 6, 100).await;
        let policy = ys_component::CompactPolicy::default();
        match compact_opening(&wiring, &policy, 3000, 500) {
            CompactOpening::Start(_) => {}
            other => panic!("应判定为会压：{other:?}"),
        }
        let out = compact(&mut wiring, &policy, 3000, 500, None).await;
        assert!(out[0].starts_with("Compacted:"), "{out:?}");
        assert_eq!(wiring.session_messages().len(), 2, "摘要 + 末条");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/compact`（真压缩）：会话**变小且含摘要**，**而非变空**。
    #[tokio::test]
    async fn test_compact_summarizes_session_instead_of_clearing_it() {
        let dir = temp_dir("compact_summarize");
        let model = MockModel::new("mock");
        model.push_text("HANDOFF SUMMARY");
        let mut wiring = Wiring::persistent_new(
            Some(Box::new(model)),
            Box::new(CollectingSink::new()),
            dir.clone(),
        )
        .await
        .unwrap();
        seed(&mut wiring, 6, 100).await;
        let before = wiring.session_messages().to_vec();
        assert_eq!(before.len(), 6);

        let out = compact(
            &mut wiring,
            &ys_component::CompactPolicy::default(),
            3000,
            0,
            None,
        )
        .await;

        let after = wiring.session_messages();
        assert!(
            !after.is_empty(),
            "压缩**不是**清空：会话必须仍有消息（退回 clear_session 即变红）"
        );
        assert!(
            after.len() < before.len(),
            "压缩后条数必须变少：{} → {}",
            before.len(),
            after.len()
        );
        assert!(
            ys_loop::token::estimate_session_tokens(after)
                < ys_loop::token::estimate_session_tokens(&before),
            "压缩后估算 token 必须更小"
        );
        assert!(
            after.iter().any(|m| text_of(m).contains("HANDOFF SUMMARY")),
            "会话里应含摘要文本：{after:?}"
        );
        assert!(
            after.iter().any(|m| text_of(m).starts_with("m5")),
            "尾部保留段必须逐字还在：{after:?}"
        );
        assert!(
            !after.iter().any(|m| text_of(m).starts_with("m0")),
            "被摘要掉的首条不应再逐字出现（摘要取代了它）"
        );

        // 汇报走返回值（`Outbound::Output`）—— 本模块绝不 print。
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].starts_with("Compacted:"), "{out:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **无 model 时 `/compact` 什么都不做**，只给一行提示 —— 若退回 `clear_session()`，历史就真没了。
    #[tokio::test]
    async fn test_compact_without_model_keeps_session_intact() {
        let dir = temp_dir("compact_no_model");
        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        seed(&mut wiring, 6, 100).await;
        let before = wiring.session_messages().to_vec();

        let out = compact(
            &mut wiring,
            &ys_component::CompactPolicy::default(),
            3000,
            0,
            None,
        )
        .await;

        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].contains("no model configured"), "{out:?}");
        assert!(
            out[0].contains("/login"),
            "提示必须可操作（指向 /login）：{out:?}"
        );
        assert_eq!(
            wiring.session_messages(),
            before.as_slice(),
            "无 model 时必须逐条不变 —— 绝不退回 clear_session"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **摘要失败 ⇒ session 一个字节都不动**：报错，且内存消息与磁盘文件逐字节不变。
    #[tokio::test]
    async fn test_compact_failure_leaves_session_byte_identical() {
        let dir = temp_dir("compact_failure");
        let model = MockModel::new("mock");
        model.push_error("provider 挂了");
        let mut wiring = Wiring::persistent_new(
            Some(Box::new(model)),
            Box::new(CollectingSink::new()),
            dir.clone(),
        )
        .await
        .unwrap();
        seed(&mut wiring, 6, 100).await;
        let before = wiring.session_messages().to_vec();
        let path = wiring.session_path().unwrap().to_path_buf();
        let file_before = std::fs::read(&path).unwrap();

        let out = compact(
            &mut wiring,
            &ys_component::CompactPolicy::default(),
            3000,
            0,
            None,
        )
        .await;

        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].contains("Compaction failed"), "{out:?}");
        assert!(out[0].contains("provider 挂了"), "原因应可读：{out:?}");
        assert_eq!(
            wiring.session_messages(),
            before.as_slice(),
            "失败时内存消息必须逐条不变"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            file_before,
            "失败时会话文件必须逐字节不变"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 消息太少（`len < 2`）→ `Nothing to compact.`，且**不调用 model**（`MockModel` 空队列被调用即 panic）。
    #[tokio::test]
    async fn test_compact_with_too_few_messages_says_nothing_to_compact() {
        let dir = temp_dir("compact_too_few");
        let model = MockModel::new("mock"); // 队列为空：被调用即 panic
        let mut wiring = Wiring::persistent_new(
            Some(Box::new(model)),
            Box::new(CollectingSink::new()),
            dir.clone(),
        )
        .await
        .unwrap();
        seed(&mut wiring, 1, 100).await;
        let before = wiring.session_messages().to_vec();

        let out = compact(
            &mut wiring,
            &ys_component::CompactPolicy::default(),
            3000,
            0,
            None,
        )
        .await;

        assert_eq!(out, vec!["Nothing to compact.".to_string()], "{out:?}");
        assert_eq!(wiring.session_messages(), before.as_slice());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/export <path>`：会话文件被复制到目标路径。
    #[tokio::test]
    async fn test_export_copies_session_file_to_target() {
        let dir = temp_dir("export");
        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        wiring
            .ports()
            .session
            .append(ys_core::Message {
                role: ys_core::Role::User,
                content: vec![ys_core::ContentBlock::Text {
                    text: "exported".into(),
                }],
            })
            .await
            .unwrap();

        let target = dir.join("out.jsonl");
        let out = export(&wiring, Some(target.clone()));

        assert!(out[0].contains("Exported"), "{out:?}");
        let copied = std::fs::read_to_string(&target).unwrap();
        assert!(copied.contains("exported"), "{copied}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 无 path → 落点即会话文件自身，**不得自拷**（`fs::copy` 对「源 == 目标」会先截断目标）。
    #[tokio::test]
    async fn test_export_without_path_does_not_truncate_session_file() {
        let dir = temp_dir("export_default");
        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        // `JsonlSession` 惰性落盘：先写一条，文件才真实存在。
        wiring
            .ports()
            .session
            .append(ys_core::Message {
                role: ys_core::Role::User,
                content: vec![ys_core::ContentBlock::Text {
                    text: "kept".into(),
                }],
            })
            .await
            .unwrap();
        let path = wiring.session_path().unwrap().to_path_buf();
        assert!(path.exists());

        let out = export(&wiring, None);

        assert!(out[0].contains(&path.display().to_string()), "{out:?}");
        assert!(
            std::fs::read_to_string(&path).unwrap().contains("kept"),
            "自拷贝会把会话文件清空：{out:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 显式把目标指成会话文件自身时，同样走护栏（不截断）。
    #[tokio::test]
    async fn test_export_to_session_path_itself_is_guarded() {
        let dir = temp_dir("export_self");
        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        wiring
            .ports()
            .session
            .append(ys_core::Message {
                role: ys_core::Role::User,
                content: vec![ys_core::ContentBlock::Text {
                    text: "kept".into(),
                }],
            })
            .await
            .unwrap();
        let path = wiring.session_path().unwrap().to_path_buf();

        let out = export(&wiring, Some(path.clone()));

        assert!(out[0].contains("already persisted"), "{out:?}");
        assert!(std::fs::read_to_string(&path).unwrap().contains("kept"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一次性会话没有会话文件 → 明确告知，不静默 no-op。
    #[test]
    fn test_export_ephemeral_session_says_nothing_to_export() {
        let wiring = test_wiring();
        let out = export(&wiring, None);
        assert!(out[0].contains("nothing to export"), "{out:?}");
    }

    /// **跨 provider 选模型**：选中别家的模型必须连端点一起切 —— 只改 `config.model` 会把 A 家的模型名发到 B 家的 base。
    #[test]
    fn test_set_model_switches_provider_when_model_belongs_to_another() {
        let (mut config, dir) = test_config();
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-ds".into());
        config.provider = Some("deepseek".into());
        config
            .registry
            .save_auth(
                "minimax",
                &AuthEntry {
                    api_base: "https://api.minimax.chat/v1".into(),
                    api_key: "sk-mm".into(),
                    model: "MiniMax-Text-01".into(),
                },
            )
            .unwrap();
        // 归属来自**目录**（写死的名字表已删）：MiniMax-M3 只存在于这里。
        config
            .registry
            .seed_cached_models("https://api.minimax.chat/v1", &["MiniMax-M3"]);
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = set_model(&mut config, &mut wiring, &state, "MiniMax-M3", None);

        assert_eq!(config.provider.as_deref(), Some("minimax"), "{out:?}");
        assert_eq!(
            config.api_base.as_deref(),
            Some("https://api.minimax.chat/v1"),
            "端点必须跟着切，否则模型名会发到别家 base"
        );
        assert_eq!(config.api_key.as_deref(), Some("sk-mm"));
        assert_eq!(config.effective_model(), "MiniMax-M3");
        assert!(
            out.iter()
                .any(|l| l.contains("Provider switched: deepseek → minimax")),
            "切换应告知用户：{out:?}"
        );
        assert_eq!(
            state.load().last_active_provider.as_deref(),
            Some("minimax"),
            "state 记的也应是新 provider"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// 归属查不到的模型名（手敲的自定义名）→ **保持当前 provider 不变**，不把端点带跑。
    #[test]
    fn test_set_model_unknown_model_keeps_current_provider() {
        let (mut config, dir) = test_config();
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-ds".into());
        config.provider = Some("deepseek".into());
        config
            .registry
            .save_auth(
                "minimax",
                &AuthEntry {
                    api_base: "https://api.minimax.chat/v1".into(),
                    api_key: "sk-mm".into(),
                    model: "MiniMax-Text-01".into(),
                },
            )
            .unwrap();
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = set_model(&mut config, &mut wiring, &state, "my-local-model", None);

        assert_eq!(config.provider.as_deref(), Some("deepseek"), "{out:?}");
        assert_eq!(config.api_base.as_deref(), Some("https://api.deepseek.com"));
        assert!(
            !out.iter().any(|l| l.contains("Provider switched")),
            "未知名不该切 provider：{out:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// **显式归属压倒反查**：两个 provider 的目录里出现逐字同名的 id 时，`provider_for_model` 的答案是任意的（`HashMap` 迭代顺序不确定），靠它定位会把端点静默切到错的一家。
    #[test]
    fn test_set_model_prefers_explicit_provider_over_lookup() {
        let (mut config, dir) = test_config();
        config.provider = Some("deepseek".into());
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-ds".into());
        for (name, base, key) in [
            ("deepseek", "https://api.deepseek.com", "sk-ds"),
            ("opencode-go", "https://opencode.ai/zen/go/v1", "sk-oc"),
        ] {
            config
                .registry
                .save_auth(
                    name,
                    &AuthEntry {
                        api_base: base.into(),
                        api_key: key.into(),
                        model: "shared-flash".into(),
                    },
                )
                .unwrap();
            config.registry.seed_cached_models(base, &["shared-flash"]);
        }
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = set_model(
            &mut config,
            &mut wiring,
            &state,
            "shared-flash",
            Some("opencode-go"),
        );

        assert_eq!(config.provider.as_deref(), Some("opencode-go"), "{out:?}");
        assert_eq!(
            config.api_base.as_deref(),
            Some("https://opencode.ai/zen/go/v1"),
            "端点必须跟显式归属走，而不是反查挑中的那家"
        );
        assert_eq!(config.api_key.as_deref(), Some("sk-oc"));
        assert_eq!(config.effective_model(), "shared-flash");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// `/model deepseek/deepseek-chat` 直发：`/` 前是**已知 provider 名** ⇒ 拆开，`model` 落盘为**裸名**（前缀只用于定位端点）。
    #[test]
    fn test_set_model_qualified_name_splits_when_prefix_is_known_provider() {
        let (mut config, dir) = test_config();
        config.provider = Some("minimax".into());
        config.api_base = Some("https://api.minimax.chat/v1".into());
        config.api_key = Some("sk-mm".into());
        config
            .registry
            .save_auth(
                "deepseek",
                &AuthEntry {
                    api_base: "https://api.deepseek.com".into(),
                    api_key: "sk-ds".into(),
                    model: "deepseek-chat".into(),
                },
            )
            .unwrap();
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = set_model(
            &mut config,
            &mut wiring,
            &state,
            "deepseek/deepseek-chat",
            None,
        );

        assert_eq!(config.provider.as_deref(), Some("deepseek"), "{out:?}");
        assert_eq!(
            config.effective_model(),
            "deepseek-chat",
            "model 必须是裸名，不带前缀"
        );
        assert!(
            out.iter()
                .any(|l| l.contains("Provider switched: minimax → deepseek")),
            "切换应告知用户：{out:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// **网关的模型 id 可以自带 `/`**（`vendor/model`）⇒ 前缀**不是**已知 provider 名时整串当模型 id，否则会被误切成「provider=vendor」。
    #[test]
    fn test_set_model_slash_model_not_split_when_prefix_unknown() {
        let (mut config, dir) = test_config();
        config.provider = Some("deepseek".into());
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-ds".into());
        let (state, state_dir) = test_state();
        let mut wiring = test_wiring();

        let out = set_model(&mut config, &mut wiring, &state, "anthropic/claude-3", None);

        assert_eq!(
            config.effective_model(),
            "anthropic/claude-3",
            "前缀非已知 provider ⇒ 整串是模型 id：{out:?}"
        );
        assert_eq!(
            config.provider.as_deref(),
            Some("deepseek"),
            "未知名不得改端点：{out:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// `set_effort(Some(High))`：档位保存、factory 收到它、接线器模型被重建、输出含 `effort: high`。
    #[test]
    fn set_effort_persists_and_rebuilds_model() {
        use std::sync::{Arc, Mutex};

        let (mut config, dir) = test_config();
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-test".into());
        config.provider = Some("deepseek".into());
        config.model = "deepseek-chat".into();

        let factory_saw: Arc<Mutex<Vec<Option<EffortLevel>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = factory_saw.clone();
        config.set_model_factory(move |cfg| {
            seen.lock().unwrap().push(cfg.effort);
            Some(Box::new(DummyModel))
        });

        // 接线器里先放一个旧实例，确认它被替换（而不是「本来就为空」）。
        let mut wiring =
            Wiring::ephemeral(Some(Box::new(DummyModel)), Box::new(CollectingSink::new()));

        let out = set_effort(&mut config, &mut wiring, Some(EffortLevel::High));

        assert_eq!(config.effort, Some(EffortLevel::High));
        assert_eq!(
            *factory_saw.lock().unwrap(),
            vec![Some(EffortLevel::High)],
            "重建时必须传入新档位"
        );
        assert_eq!(wiring.model_id(), Some("dummy"), "接线器应拿到新模型");
        assert!(out.iter().any(|l| l == "effort: high"), "{out:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `set_effort(None)` ⇒ 清除覆盖，输出**实际生效**的配置默认 `high`（清除同样重建）。
    #[test]
    fn set_effort_none_shows_default() {
        let (mut config, dir) = test_config();
        config.api_base = Some("https://api.deepseek.com".into());
        config.api_key = Some("sk-test".into());
        config.effort = Some(EffortLevel::Low);
        let mut wiring = test_wiring();

        let out = set_effort(&mut config, &mut wiring, None);

        assert_eq!(config.effort, None);
        assert!(out.iter().any(|l| l == "effort: high"), "{out:?}");
        assert_eq!(wiring.model_id(), Some("dummy"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 无凭证 ⇒ 设置仍保存，但接线器的 model **被清空**（不得留下与 config 不一致的旧实例）。
    #[test]
    fn set_effort_without_credentials_clears_wiring_model() {
        let (mut config, dir) = test_config();
        config.api_base = None;
        config.api_key = None;
        let mut wiring =
            Wiring::ephemeral(Some(Box::new(DummyModel)), Box::new(CollectingSink::new()));
        assert_eq!(wiring.model_id(), Some("dummy"), "测试前提");

        let out = set_effort(&mut config, &mut wiring, Some(EffortLevel::High));

        assert_eq!(config.effort, Some(EffortLevel::High), "设置照常保存");
        assert_eq!(wiring.model_id(), None, "无凭证 ⇒ 必须清空：{out:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 不支持的 provider（`minimax` 方言为 `None`）⇒ 多一条 warning，但**设置照常保存**（切到支持的 provider 后立刻生效）。
    #[test]
    fn set_effort_warns_when_provider_ignores_it() {
        let (mut config, dir) = test_config();
        config.api_base = Some("https://api.minimax.chat/v1".into());
        config.api_key = Some("sk-mm".into());
        config.provider = Some("minimax".into());
        config.model = "MiniMax-M3".into();
        let mut wiring = test_wiring();

        let out = set_effort(&mut config, &mut wiring, Some(EffortLevel::High));

        assert_eq!(
            config.effort,
            Some(EffortLevel::High),
            "不支持也必须保存设置"
        );
        assert!(
            out.iter().any(|l| l.contains("warning: provider minimax")),
            "应提示该 provider 不会发送思考字段：{out:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同一 provider 上的**模型级**差异：`glm` 认该字段，但 id 解析不出 GLM 代际的模型一律 fail-closed ⇒ 必须有 warning 且设置照常保存；提示要同时报 provider 与 model。
    #[test]
    fn set_effort_warns_when_model_rejects_effort() {
        // `glm` + 无法解析的 id：provider 认字段，模型级 fail-closed ⇒ warning，但设置仍保存。
        let (mut config, dir) = test_config();
        config.api_base = Some("https://open.bigmodel.cn/api/paas/v4".into());
        config.api_key = Some("sk-glm".into());
        config.provider = Some("glm".into());
        config.model = "some-unknown-id".into();
        let mut wiring = test_wiring();

        let out = set_effort(&mut config, &mut wiring, Some(EffortLevel::High));

        assert_eq!(
            config.effort,
            Some(EffortLevel::High),
            "模型不接受也必须保存设置"
        );
        assert!(
            out.iter()
                .any(|l| l.contains("warning: provider glm / model some-unknown-id")),
            "应同时指出 provider 与模型：{out:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // `glm-5.3`：同一 provider 的受支持模型 ⇒ 无 warning。
        let (mut config, dir) = test_config();
        config.api_base = Some("https://open.bigmodel.cn/api/paas/v4".into());
        config.api_key = Some("sk-glm".into());
        config.provider = Some("glm".into());
        config.model = "glm-5.3".into();
        let mut wiring = test_wiring();

        let out = set_effort(&mut config, &mut wiring, Some(EffortLevel::High));
        assert!(
            !out.iter().any(|l| l.starts_with("warning:")),
            "受支持的模型不得有 warning：{out:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // `glm-5.2`：同样受支持 ⇒ 无 warning（按代际阈值门控会在这里误报）。
        let (mut config, dir) = test_config();
        config.api_base = Some("https://open.bigmodel.cn/api/paas/v4".into());
        config.api_key = Some("sk-glm".into());
        config.provider = Some("glm".into());
        config.model = "glm-5.2".into();
        let mut wiring = test_wiring();

        let out = set_effort(&mut config, &mut wiring, Some(EffortLevel::High));
        assert!(
            !out.iter().any(|l| l.starts_with("warning:")),
            "glm-5.2 接受该字段，不得有 warning：{out:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // `opencode-go`：`Verbatim` 方言，档位原样透传 ⇒ 无 warning。
        let (mut config, dir) = test_config();
        config.api_base = Some("https://opencode.ai/zen/go/v1".into());
        config.api_key = Some("sk-oc".into());
        config.provider = Some("opencode-go".into());
        config.model = "any-model".into();
        let mut wiring = test_wiring();

        let out = set_effort(&mut config, &mut wiring, Some(EffortLevel::High));
        assert!(
            !out.iter().any(|l| l.starts_with("warning:")),
            "opencode-go 不得有 warning：{out:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/resume` 还原目标会话的档位：meta 里 `effort = Some(Max)` ⇒ 成功后 `cfg.effort == Some(Max)`。
    #[tokio::test]
    async fn resume_session_restores_effort_from_meta() {
        let dir = temp_dir("resume_effort");

        let target_path = dir.join("target.jsonl");
        let mut meta = SessionMeta::new(0);
        meta.provider = Some("deepseek".into());
        meta.model = Some("deepseek-chat".into());
        meta.effort = Some(EffortLevel::Max);
        std::fs::write(
            &target_path,
            format!("{}\n", serde_json::to_string(&meta).unwrap()),
        )
        .unwrap();

        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();

        let mut cfg = {
            let _guard = crate::test_env::env_lock();
            Config::blank()
        };
        cfg.provider = Some("deepseek".into());
        cfg.api_base = Some("https://api.deepseek.com".into());
        cfg.api_key = Some("sk-test".into());
        cfg.model = "deepseek-chat".into();
        cfg.effort = Some(EffortLevel::Low); // 旧档位，必须被目标会话覆盖
        // 候选模型必须按**目标会话**档位构建（而非旧档位 / None）。
        let factory_saw: std::sync::Arc<std::sync::Mutex<Vec<Option<EffortLevel>>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = factory_saw.clone();
        cfg.set_model_factory(move |cfg| {
            seen.lock().unwrap().push(cfg.effort);
            if cfg.api_base.is_some() && cfg.api_key.is_some() {
                Some(Box::new(DummyModel) as Box<dyn Model>)
            } else {
                None
            }
        });
        let (state, state_dir) = test_state();

        let (lines, resumed) = resume_session(&mut cfg, &mut wiring, &state, "target").await;

        assert!(resumed.is_some(), "应成功恢复：{lines:?}");
        assert_eq!(
            cfg.effort,
            Some(EffortLevel::Max),
            "档位应随目标会话 meta 恢复"
        );
        assert_eq!(wiring.model_id(), Some("dummy"), "应已重建模型");
        assert_eq!(
            *factory_saw.lock().unwrap(),
            vec![Some(EffortLevel::Max)],
            "候选模型必须在目标档位下构建（变异：build_candidate_model 传 None ⇒ 变红）"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// **零拷贝**：运行期 `/resume` 交给 `SessionResumed` 的 history 必须是会话历史的**同一份 Arc**（复制整份历史会使本用例变红）。
    #[tokio::test]
    async fn resume_session_history_shares_session_arc() {
        let dir = temp_dir("resume_history_arc");

        let target_path = dir.join("target.jsonl");
        let mut meta = SessionMeta::new(0);
        meta.provider = Some("deepseek".into());
        meta.model = Some("deepseek-chat".into());
        let msg = Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "目标会话的一条".into(),
            }],
        };
        std::fs::write(
            &target_path,
            format!(
                "{}\n{}\n",
                serde_json::to_string(&meta).unwrap(),
                serde_json::to_string(&msg).unwrap()
            ),
        )
        .unwrap();

        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();

        let mut cfg = {
            let _guard = crate::test_env::env_lock();
            Config::blank()
        };
        cfg.provider = Some("deepseek".into());
        cfg.api_base = Some("https://api.deepseek.com".into());
        cfg.api_key = Some("sk-test".into());
        cfg.model = "deepseek-chat".into();
        cfg.set_model_factory(|cfg| {
            if cfg.api_base.is_some() && cfg.api_key.is_some() {
                Some(Box::new(DummyModel) as Box<dyn Model>)
            } else {
                None
            }
        });
        let (state, state_dir) = test_state();

        let (lines, resumed) = resume_session(&mut cfg, &mut wiring, &state, "target").await;

        let resumed = resumed.unwrap_or_else(|| panic!("应成功恢复：{lines:?}"));
        assert_eq!(resumed.history.len(), 1, "history 应含目标会话的消息");
        assert!(
            std::sync::Arc::ptr_eq(resumed.history.arc(), &wiring.shared_messages()),
            "运行期 /resume 的 history 必须是会话的同一份 Arc（变异：复制整份历史 ⇒ 变红）"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// 运行期恢复被中断的会话：修复事实带进命令输出，且摘要只能消费一次。
    #[tokio::test]
    async fn resume_session_reports_interrupted_tool_repair_once() {
        let dir = temp_dir("resume_repair");
        let target_path = dir.join("target.jsonl");
        let mut meta = SessionMeta::new(0);
        meta.provider = Some("deepseek".into());
        meta.model = Some("deepseek-chat".into());
        let dangling = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: ys_core::ToolCallId("call-1".into()),
                name: "read".into(),
                arguments: serde_json::json!({"path": "src/lib.rs"}),
            }],
        };
        std::fs::write(
            &target_path,
            format!(
                "{}\n{}\nnot-json\n",
                serde_json::to_string(&meta).unwrap(),
                serde_json::to_string(&dangling).unwrap()
            ),
        )
        .unwrap();

        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        let mut cfg = {
            let _guard = crate::test_env::env_lock();
            Config::blank()
        };
        cfg.provider = Some("deepseek".into());
        cfg.api_base = Some("https://api.deepseek.com".into());
        cfg.api_key = Some("sk-test".into());
        cfg.model = "deepseek-chat".into();
        cfg.set_model_factory(|_| Some(Box::new(DummyModel) as Box<dyn Model>));
        let (state, state_dir) = test_state();

        let (lines, resumed) = resume_session(&mut cfg, &mut wiring, &state, "target").await;
        let resumed = resumed.expect("配置完整时应恢复成功");

        assert_eq!(lines[0], "Resumed session: target");
        assert_eq!(lines.len(), 2, "成功恢复 + 一条修复摘要：{lines:?}");
        assert!(lines[1].contains("1 interrupted tool call"));
        assert!(lines[1].contains("1 corrupt session line"));
        assert_eq!(resumed.history.len(), 2, "悬空调用应补成一条结果消息");
        assert!(matches!(
            &resumed.history[1].content[..],
            [ContentBlock::ToolResult {
                tool_call_id,
                is_error: true,
                ..
            }] if tool_call_id == &ys_core::ToolCallId("call-1".into())
        ));
        assert!(
            wiring.take_recovery().is_none(),
            "同一修复摘要只能交给用户一次"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// 候选构建失败（factory 恒 `None`）⇒ `cfg.effort` 必须还原为构建前的值。
    #[test]
    fn build_candidate_model_failure_restores_effort() {
        let (mut cfg, dir) = test_config();
        cfg.provider = Some("old-provider".into());
        cfg.api_base = Some("https://old.example".into());
        cfg.api_key = Some("old-key".into());
        cfg.model = "old-model".into();
        cfg.effort = Some(EffortLevel::Low);
        // factory 恒返回 None ⇒ 候选构建失败。
        cfg.set_model_factory(|_| None);

        let choice = crate::ModelChoice {
            provider: Some("new-provider".into()),
            api_base: "https://new.example".into(),
            api_key: "new-key".into(),
            model: "new-model".into(),
            preserve: false,
        };
        let built = build_candidate_model(&mut cfg, &choice, Some(EffortLevel::Max));

        assert!(built.is_none(), "factory 恒 None ⇒ 构建失败");
        assert_eq!(cfg.effort, Some(EffortLevel::Low), "构建失败必须还原旧档位");
        assert_eq!(cfg.provider.as_deref(), Some("old-provider"));
        assert_eq!(cfg.api_base.as_deref(), Some("https://old.example"));
        assert_eq!(cfg.api_key.as_deref(), Some("old-key"));
        assert_eq!(cfg.effective_model(), "old-model");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **顺序即不变量**：模型解析失败 ⇒ **会话 / 模型全不变**，只回错误文案（所有可失败步已前置到 `resume_into` 之前）。
    #[tokio::test]
    async fn resume_session_model_failure_leaves_session_untouched() {
        let dir = temp_dir("resume_model_fail");

        // 目标会话文件：**可被 open**（确保失败来自模型解析，而非 open）。
        let target_path = dir.join("target.jsonl");
        let mut meta = SessionMeta::new(0);
        meta.provider = Some("ghost".into()); // 无凭证的 provider
        std::fs::write(
            &target_path,
            format!("{}\n", serde_json::to_string(&meta).unwrap()),
        )
        .unwrap();

        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        let old_path = wiring.session_path().unwrap().to_path_buf();
        let old_model = wiring.model_id().map(str::to_string);

        // 未配置的 cfg（无 env 凭证）+ 空 auth ⇒ `resolve_model_from_meta` 返回 None；env 锁**只圈住这一次 getenv**（`MutexGuard` 非 `Send`，跨 await 会让 future 失去 `Send`）。
        let mut cfg = {
            let _guard = crate::test_env::env_lock();
            Config::blank()
        };
        cfg.api_base = None;
        cfg.api_key = None;
        cfg.provider = None;
        cfg.registry.set_auth_override(dir.join("config.toml"));
        let (state, state_dir) = test_state();

        let (lines, resumed) = resume_session(&mut cfg, &mut wiring, &state, "target").await;

        assert!(resumed.is_none(), "模型解析失败 ⇒ 未切换：{lines:?}");
        assert_eq!(
            wiring.session_path(),
            Some(old_path.as_path()),
            "模型解析失败时必须是**旧**会话（变异：resume_into 前置 ⇒ 本断言变红）"
        );
        assert_eq!(
            wiring.model_id().map(str::to_string),
            old_model,
            "模型解析失败时模型不得变"
        );
        assert_eq!(lines.len(), 1, "应恰回一条错误文案：{lines:?}");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// `/login` 或启动期目录取首条后，模型名住在 `user_model`，`Config.model` 留空；此时 `/resume` 不得把**空的**模型名当结果（否则构建失败、整条恢复被拒）。
    #[tokio::test]
    async fn resume_session_uses_effective_model_not_cfg_model() {
        let dir = temp_dir("resume_effective_model");

        let target_path = dir.join("target.jsonl");
        let mut meta = SessionMeta::new(0);
        meta.provider = Some("deepseek".into());
        meta.model = Some("deepseek-chat".into());
        std::fs::write(
            &target_path,
            format!("{}\n", serde_json::to_string(&meta).unwrap()),
        )
        .unwrap();

        let mut wiring = Wiring::persistent_new(None, Box::new(CollectingSink::new()), dir.clone())
            .await
            .unwrap();
        let mut cfg = {
            let _guard = crate::test_env::env_lock();
            Config::blank()
        };
        cfg.provider = Some("deepseek".into());
        cfg.api_base = Some("https://api.deepseek.com".into());
        cfg.api_key = Some("sk-test".into());
        // 分格形态：用户显式选择的模型只在 `user_model`，`Config.model` 停在上一次的默认值。
        cfg.model = "stale-default".into();
        cfg.user_model = Some("live-model".into());
        let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let seen_factory = seen.clone();
        cfg.set_model_factory(move |cfg| {
            let name = cfg.effective_model();
            seen_factory.lock().unwrap().push(name.clone());
            (!name.is_empty()).then(|| Box::new(DummyModel) as Box<dyn Model>)
        });
        let (state, state_dir) = test_state();

        let (lines, resumed) = resume_session(&mut cfg, &mut wiring, &state, "target").await;

        assert!(
            resumed.is_some(),
            "有效模型名非空 ⇒ 必须能恢复成功：{lines:?}"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["live-model".to_string()],
            "候选模型必须按当前生效的模型构建（变异：读 `cfg.model` ⇒ 构建空名 ⇒ 变红）"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    /// `session_summary` 从 meta 带出 token；无 meta 时为 0。
    #[test]
    fn session_summary_carries_tokens_from_meta() {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "yushan_cap_summary_{}_{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("abc.jsonl");
        std::fs::write(&path, "{}\n").unwrap();

        let mut meta = SessionMeta::new(1);
        meta.title = Some("带用量".into());
        meta.input_tokens = 987;
        meta.output_tokens = 65;
        let s = session_summary(&path, Some(&meta));
        assert_eq!((s.input_tokens, s.output_tokens), (987, 65));
        assert_eq!(s.title, "带用量");
        let s = session_summary(&path, None);
        assert_eq!((s.input_tokens, s.output_tokens), (0, 0));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
