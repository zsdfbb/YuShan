# 0099 — 技能重扫走「字节比对才重建」，人的约定文件加 16 KiB 机制上限

## Status

accepted ｜ 设计：[`docs/arch/knowledge-layers-gaps/design.md`](../arch/knowledge-layers-gaps/design.md) ｜
上下文：[`context.md`](../arch/knowledge-layers-gaps/context.md)

## 背景

顶层设计 `docs/arch/knowledge-layers/design.md` §10 的五个缺口已落地三个（`USER.md` 画像层、
`remember` 必填 `scope`、回合末自学习回路）。剩下两条 + 一条落点取向的连带项：

1. **技能层（L3）只在启动时扫一次** —— 会话中途写的 `SKILL.md` 自己看不见
   （`Config.skills` 启动期写一次，`AgentFactory.catalogue` 是 `&self` 工厂的不可变字段）。
2. **人的约定文件（L1，`AGENTS*.md`）无字节上限** —— `load_project_context` 逐级全收且全量
   `read_to_string` 注入 `<project_context>`。
3. **个人习惯不进项目 git** —— 自学习与 `remember` 的默认落点已改成 `user`（文案层），
   剩「`.gitignore` 要不要加 `.yushan/memory/`」与「写 `project` 时要不要提示会进 git」。

## 决策

1. **技能重扫 = 每回合边界扫盘 + 字节比对，只有渲染字节真的变了才换快照并重装配。**
   不新增 `/skills reload`、不做文件监听、不引入 `notify`/`inotify`（`skills.rs` 模块头写死「零新依赖」）。
   否决「写路径后触发」：`reflect::count_writes` 只数 `remember` 的成功结果（`reflect.rs:185`），
   不覆盖写文件工具，拿它当判据会漏。
   **今天能在会话中写 `SKILL.md` 的只有外部写盘**（编辑器 / 另一个终端 / `bash` 工具）：
   复盘回合的工具白名单是 `["remember","read","grep","find","ls"]`（`reflect.rs:26`）——
   **没有 `write`**，本 ADR 也不放开它（那是自学习权限扩大的独立决策）。
   扫盘成本实测可接受：本机 39 个条目（项目根不存在）⇒ 目录段 5984 B / 1496 est token，
   IO ≤ 140 KiB、0 token。
2. **抽一个 `rebuild_agent(factory, .., cwd, role, reason)` 供 `/cd`、`/resume`、技能重扫三方共用**
   （`install_agent` 变成它的薄包装）。
   `limits.fixed_prompt_tokens` 在装配期算出（`assembly.rs:323`）并被压缩触发判据消费
   （`main.rs:1403`），只换快照不重算会让压缩触发点漂移。**否决直调 `install_agent`**：
   它无条件执行 `config.cwd = target_path`（`app_loop.rs:1878`）、失败时报「无法切换到工作区」
   （`:1873`）——重扫时用户没切工作区。**不给 `Agent` 加 `set_system_prompt`**：它是构造期固定
   字段（`crates/ys-runtime/src/agent.rs:59`），加 setter 就破了「Agent 无状态执行器」的边界。
3. **`AgentFactory.catalogue` 变成 `CatalogueCell`（`Mutex<Arc<Catalogue>>`；`snapshot() -> Arc<Catalogue>` /
   `swap_if_changed()`）**，四个读者（`assembly.rs:286/316/415/431`）改成 `&self.catalogue.snapshot()`——
   `&Arc<T>` 自动 deref 成 `&T`，读者侧零签名变化。返回 `Arc` 而不 clone 内容，否则每读一次复制 35 个条目。
   否决 `Arc<RwLock<Catalogue>>`（4 个读者各自处理锁）；否决候选 B 的 `LayerSource`/`LayerStore`
   抽象（为「将来加记忆重扫」付今天的钱，而记忆重扫不在需求内）。
4. **人的约定文件：总量 `PROJECT_CONTEXT_BUDGET_BYTES = 16 * 1024`（单文件不另设限），
   超限整份跳过 + 一条可见诊断（不截断）；诊断绝不进提示词。**
   16 KiB = 技能整表预算 32 KiB 的一半 —— 位置更靠前的段不该比靠后的贵（`design.md` §2.3）。
   实测本仓 `AGENTS.md` 13735 B ⇒ 零触发、现有提示词逐字节不变；`docs/architecture.md`
   （54674 B）不在封闭名单（`prompt.rs:344`），本就未注入。
   否决截断（Codex `project_doc_max_bytes` 的做法，被社区批评「静默」）：`design.md` §5.4 的口径是
   「超了就拒绝、不静默截断」，L1 是人写的（不能拒写）⇒ 读侧唯一等价的「拒绝」是整份不注入。
   上限是**机制**不是配置项（§8 ③）⇒ 不进 `config.toml`。
5. **顺带修正 `<project_context>` 的注入顺序**（`design.md` D4b，独立一条）：`prompt.rs:344`
   的文档说「全局排在最前」，但代码先 push 全局再走 cwd→根、最后 `files.reverse()`（`:371`）
   ⇒ 全局实际落在**最后**。改成 `[全局, 远祖先, …, cwd]`（cwd 最末，与 §2.3 一致）。
   **代价**：会改一次提示词字节（每个用户升级后首轮全价，同 `design-learning.md:362` 的先例）——
   这条与预算本身无关（预算在本仓零字节变化）。
6. **落点提示只进结果文本**：`remember(scope=project)` 的结果追加一句「会进 git」，
   `scope=user` 不变。**不改工具 spec**（spec JSON 是请求第一段，改一次全员缓存作废 ——
   `design-learning.md:362` 已有先例）。`.gitignore` 不加 `.yushan/memory/`：那是既有口径
   （`persistent-memory/design.md:395` + `context.md` S6）——「换个仓库就不成立、但同仓其他人
   也该看到」就是 `project` 落点的全部语义，不是本 ADR 新定的。
7. **不动协议**：`Outbound` / `AgentEvent` 变体集合不变（可见性走既有 `Outbound::Output` 文本与
   启动期 `startup_hints` 通道）。

## 影响

- 新增一处可变状态（`CatalogueCell`）—— 这是 `design.md` §8 ①「系统提示字节运行期永不改」的
  唯一豁免口，且**只准放 catalogue**；靠 M1/M2/M3 三条不变量 + 既有
  `main_system_prompt_body_is_byte_stable`（`prompt.rs:1680`）一起守。
- 顺带关掉 `docs/arch/session-cwd-switch/design.md` D6 的已知副作用（`/cd` 后新仓技能不可见）。
- `fp_parent` 锚（`toolset.rs:923`）不受影响（工具面一字不改，M11 专门锁这条）。

## 被否决的候选

见 `design.md` §8 的候选表：A（最小复杂度）的触发判据、`install_agent` 直调与 32 KiB 被否，
「重装配要重算 `fixed_prompt_tokens`」这个观察被采纳；
B（可扩展优先）的抽象与 `/skills reload` 被否，「空快照不覆盖旧快照」被采纳；
C（前缀与成本优先）成为主方案。
