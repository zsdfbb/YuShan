# 自定义 Agent 设计 — 架构质量审核（review）

> 对象：[`design.md`](./design.md)（+ [`context.md`](./context.md)、[`../../adr/0079-*.md`](../../adr/0079-custom-agents-role-views-and-prefix-tail.md)）。
> 方法：逐条把设计断言回核到真实代码（当前 HEAD `1caaa75`；设计证据基于 `9106f01`，相差 21 个 commit）。
> 结论：**设计骨架成立、可实施，但有 11 处动手前必须补齐的缺口**，其中 3 条属「照写会产出静默降级 / 破坏既有契约」的级别。
>
> **已闭环（设计 v2）**：G1→D12，G2→§3D 新判据，G3→D13 / D7 分格表，G4→D16 `APPENDED_TOOL_NAMES`，G5→D14 `--agent`，G6→§2 改指 `finalize_turn_meta`，G7→`PromptOutcome::Request`，G8→`None` = 回 `general`，G9→§2 hint 按过滤后派生 + R10，G10→§2 连带面，G11→文头「以符号名为准」；§3 次要项→D15 + 测试矩阵。ADR-0079 决策 10–14 已同步。**本报告保留作决策依据**。

---

## 1. 各维度判断

| 维度 | 判断 | 要点 |
|---|---|---|
| 可行性 | 🟡 | 骨架与现有机制对得上（单装配接缝 `build_tools`、`apply_resumed_workspace` 重建先例、`Scope`/`parse_frontmatter` 复用）；两处签名变更未写全（`ModelFactoryFor`、`finalize_turn_meta`） |
| 可维护性 | 🟡 | 定义/视图/工具表三份真值都收敛到 `roles.rs` + `build_role`；但追加段名字清单**无生产常量**，设计把它当现有真值引用了 |
| 可理解性 | 🟢 | 不变量 M1–M10 与变异靶明确、成本基线分项有实测来源；每个「否决」都给了可观察到的事实 |
| 简洁性 / 反过度设计 | 🟢 | 否决了「预建 N 张表 + 缓存」「`ToolSpec` 放清单」「`role_model` 同格」三处真实复杂度；净新增只有一个模块 + 两个尾插段 |
| 性能与可靠性 | 🟡 | 前缀尾插论证正确；但 `build_tools_filtered` 的降级 `hint` 与过滤后的表会不一致（见 G9） |

---

## 2. 必须回设计补齐的缺口（按严重度）

### 🔴 G1 `SYSTEM.md` 自定义 prompt 短路会把 `<role>` 段一起吃掉（§1.5 D4 / §3A 未处置）

`build_base_prompt` 命中 `.yushan/SYSTEM.md` 时**整体短路直接 return**（`apps/coding-agent/src/prompt.rs:37-40`、`:285-299`），后续 `<project_context>` / `<available_skills>` 一律不渲染。设计的新段序把 `<role>` 尾插在 `head` 之后 ⇒ 同一短路路径下 **`<role>` 段也消失**，模型拿到 reviewer 的 5 元工具表 + 一段无关的 SYSTEM.md。

- 这属于本仓明确拒绝的静默降级：模型看到的能力声明（工具表）与实际指令（SYSTEM.md）互相矛盾。
- `context.md` D3 表里已把它标成「谁优先」的未定项（`context.md:151`），但 `design.md` 没有裁定，§9「明确不做」也没列。
- 需裁定：短路后**仍追加** `<role>`（推荐，与「尾插」论点一致）／或「有 SYSTEM.md 时角色失效 + 启动期诊断」。

### 🔴 G2 `apply_resumed_workspace` 的早退判据不带角色维度 ⇒ 同工作区切角色静默失效（§3D）

设计 §3D 写 `apply_resumed_workspace → factory.build_role(target, role_from_meta)`。但该函数在「已在目标工作区」时**先 `return None`、根本不重建**（`apps/coding-agent/src/app_loop.rs:1446-1448`）：

```rust
if crate::same_dir(&current_path, &target_path) {
    return None; // 已在目标工作区（含「都在共享工作区」）⇒ 不重建。
}
```

⇒ `--resume` 到一个**同工作区、不同角色**的会话时，角色恢复完全不发生。判据必须扩成「工作区变 **或** 角色变」，否则 §7 的集成用例（`--resume` 到已删除角色 ⇒ 提示 + 回退）在同工作区场景下根本走不到。

### 🔴 G3 `role_model` / `role_effort` 与「用户显式设置」的真值载体没有定义（§1.5 D7 / §2）

D7 要求优先级「用户 `/model` `/effort` > 角色 > 配置」，但真实字段状态：

- `Config.model: String`（`config.rs:219`）是**非空字符串、没有「未设」态**；`capabilities::set_model` 直接改它（`capabilities.rs:196`），`main.rs:1593` / `:2875` 也写它。⇒ 「用户显式敲过 `/model`」与「配置默认值」在字段里**区分不出来**。设计说新增 `role_model`，但没写「用户那一格」是哪一格、怎么判它被设过。（可约定 `config.model` 空串 = 未设，但设计没写，实施者会各自发挥。）
- `effort` 有 `Option<EffortLevel>`（`config.rs:223`）天然三态，**但读它的不止 `effective_reasoning_effort`**：`effective_effort_level`（`config.rs:459-464`）与 `disable_thinking`（`config.rs:466`）也读 `self.effort`。设计 §2 只列了「`effective_reasoning_effort()` 改优先级」，漏了这两处 + `accepts_reasoning_effort` 的调用链 ⇒ 两个口径。
- `/effort` 强制重建 model（`capabilities.rs:275-298`）；切角色同理必须重建，设计 §3B 写了「只有 def 指定了 model 才重建」——但**只改 effort 不写 model** 的角色也必须重建（`capabilities.rs:294` 的既有做法就是 `build_model()`），这句要放宽成「def 指定了 model **或** effort」。

### 🟠 G4 追加段名字清单在代码里**不是生产常量**

§1.1 表格写「`bash_bg` / `subagent_async` / … 一律拒绝 + 诊断 —— 结构保证（`toolset.rs:584-588` 的追加段清单即真值）」。实则 `toolset.rs:584-606` 与 `assembly.rs:400-489` 的清单都是**测试里的字面量数组**；生产侧只有 `assembly.rs:157-184` 的 `tools.push(...)` 序列。`roles.rs` 要校验就得**新加一份生产常量**并让 `assembly.rs` 与它同源（否则三份真值漂移）。设计漏了这一条。

### 🟠 G5 `--agent` 启动参数 / 无头路径是否支持角色 —— 设计里完全没出现

`context.md` Q13 已把 `--agent <name>` 定为 `-p` / `--json` 的唯一入口（`context.md:403`），但 `design.md` 全文 `rg '--agent'` **零命中**，只有 §3A 一处含糊的 `role_from_meta_or_flag`。三种模式都走 `agent_roots`（§3A），而 `-p` / `--json`（`main.rs:3029` 的 `factory.build`）没有交互面 ⇒ 不加 `--agent` 则需求②（可作主 agent）在无头路径落空。必须二选一写清：纳入 MVP（写进 §2 落点表 + §1.3 回显表），或显式记为已知缺口。

### 🟠 G6 `SessionMeta.agent` 的写穿点写错（§2 说 `app_loop.rs:1298` 附近）

meta 的唯一生产写入入口是 `finalize_turn_meta`（`apps/coding-agent/src/main.rs:1276`，由 `app_loop.rs:1671` 调），`app_loop.rs:1298` 是 `/resume` 分支的视图刷新处、**不写 meta**。⇒ `SessionMeta.agent` 要作为 `finalize_turn_meta` 的**新参数**加进去（照 `effort` 三态写法，`main.rs:1306-1308`）。不改则切角色后落盘不生效、`--resume` 还原丢失。

### 🟠 G7 `PromptKind::PickAgent` 的 `PromptOutcome` 形态未写

`resolve_prompt`（`crates/ys-tui-coding/src/prompter.rs:73`）对 `/skills` 回 `PromptOutcome::Prefill`（回填 `/command ` 还要再回车），对 `/model` 回 `Request`。`/agent` 是「选完立刻切」的语义（§1.4 第 3 条）⇒ 必须回 `PromptOutcome::Request(Request::SetAgent{..})`。设计没写（照 `PickSkill` 抄会变成要按两次回车）。

### 🟠 G8 `Request::SetAgent { name: Option<String> }` 的 `Option` 语义未定义

§2 表写了 `Option<String>`，但 §1.3 的成功/失败回显全是具名的。「`None`」代表什么？回到 `general`？还是「无参浮层」（而浮层本就不发请求）？需一句裁定，否则 `app_loop` 的匹配臂要现场猜。

### 🟠 G9 `build_tools_filtered` 的降级 `hint` 与过滤后的表不一致

`build_tools` 会把 `SearchBackends::detect()` 与 `WebConfig` 的降级提示合并返回（`toolset.rs:85-87`、`:93-104`）。按允许集过滤掉 `websearch` / `webfetch` 之后，hint 仍会照报「搜索后端降级」⇒ 启动期给一个**没有搜索工具**的角色报无关提示。设计 §2 只说「按名 retain」，没提 hint 要随过滤结果收敛。

### 🟡 G10 `ModelFactoryFor` 类型别名要跟着 `build_model_for(name, effort)` 改

§2 写 `build_model_for(name, effort)`，但 `ModelFactoryFor = Box<dyn Fn(&Config, &str) -> …>`（`config.rs:43`）、`set_model_factory_for`（`:618`）与注册闭包（`main.rs:2925`）的签名全都要改。设计没列这条连带落点。

### 🟡 G11 全部行号锚点基于旧 commit `9106f01`，已偏移

实施前需机械重定位（例如 `Config` 字段 216-247 而非 design 的 203-226；`effective_reasoning_effort` 451 而非 421；`build_model` 613 而非 516；`build_model_for` 626 而非 529；`child_tools` 的 9 元断言 2386-2388 而非 2265-2281；`AgentFactory::build` 129 而非 120）。**符号名全部存在**，只是行号要重取。

---

## 3. 次要问题（补写即可）

- **单角色时 Tab 空输入是否发 `SetAgent`**：M10 要求空输入 Tab 轮转，但只有 `general` 一个角色时若仍发一条 `SetAgent{general}` 会破 M1 零漂移的「输出逐字节相同」；应明确「无可轮转目标 ⇒ 不发请求」。
- **`/new` 不重建 agent（`context.md:128` 的说法与代码不符）**：`Request::NewSession` 分支（`app_loop.rs:1058-1090`）只换 `Wiring` 会话、不调 `factory.build`，`agent` / `subagent` 原样保留。⇒ 新会话**仍是当前角色**（还是 reviewer 的提示与 5 元表），`role_model` / `role_effort` 也留着。要么裁定「`/new` 也回 `general` + 重建」，要么如实记为「角色是会话级的，`/new` 不清」——设计对 `/new` 一字未提，实施者会各按一半做。
- **`SubagentMode` 由 `Copy` → `Clone` 的连带**：`ChildTask.mode`（`subagent.rs:1234`）在 `execute` 里会被多次借用，改 `Clone` 后需要显式 clone；设计写「约 20 处按值使用改成按引用」偏乐观但量级可接受。
- **`build_role` 是否重建 explore 表**：设计没说 `build_role` 是「只换父表 + 父提示」还是「走完整 `build` 全量」。若全量，每次切换都会重复建 explore 提示与其 `fixed_prompt_tokens`（`assembly.rs:140-142`）；按 §5「微秒级到毫秒级」可接受，但应写清。
- **`<available_agents>` 的渲染条件**：§1.2 说「`general` 且无自定义角色时两段都不渲染」—— 反过来说「有自定义角色而当前是 general」时仍要渲染 `<available_agents>`（否则模型不知道能派发）。设计隐含覆盖，但字面只给了「都不渲染」那半边，建议补全。

---

## 4. 风险排序（影响 × 可能性）

| 排序 | 风险 | 影响 | 处置 |
|---|---|---|---|
| 1 | G1 SYSTEM.md 短路吃掉 `<role>` | 角色指令整个消失、工具表与指令矛盾 | 回设计裁定（§1.5 D4） |
| 2 | G2 同工作区 `--resume` 不重建角色 | 静默不生效、§7 集成用例失效 | 判据扩成「工作区或角色变」 |
| 3 | G3 优先级真值载体缺失 | `/model` 与角色 model 静默互吞（D7 的整个立论） | 明确「用户设过的」判据 |
| 4 | G6 meta 写穿点写错 | 切角色不落盘、`--resume` 不还原 | `finalize_turn_meta` 加参数 |
| 5 | G5 无头路径无入口 | 需求②在 `-p` / `--json` 落空 | 裁定 `--agent` |
| 6 | G4 追加段名字无生产常量 | 校验收紧可能漂移 | 新增生产常量并同源 |
| 6b | `/new` 不重建、不回首角色 | 新会话仍带旧角色，行为与 `/resume` 不对称 | 裁定 `/new` 语义 |
| 7 | G9 降级 hint 误报 | 无搜索工具的角色报搜索降级 | 过滤后收敛 hint |
| 8 | G7 / G8 浮层与 `Option` 语义未定 | 实现时各自发挥 | 一句裁定 |

---

## 5. 建议（分层）

**易修复（补写一句/一行）**：G7、G8、G9、G10、G11、§3 全部次要问题（含 `/new` 语义裁定）。

**需讨论（回设计补一节）**：G1（短路优先级）、G2（早退判据）、G3（优先级真值载体 + `effective_effort_level` / `disable_thinking` 同步点）、G4（追加段常量）、G5（`--agent` 是否 MVP）、G6（meta 写穿点改 `finalize_turn_meta`）。

**架构级**：无 —— 本设计在依赖方向、零漂移不变量、不驻留取舍三件大事上判断正确，不需要改方案。

---

## 6. 审核依据（关键代码行）

| 设计断言 | 回核结果 |
|---|---|
| 单装配接缝 `build_tools`、追加段在 `assembly` push | ✅ `toolset.rs:78-104`、`assembly.rs:157-184` |
| 两个指纹锚 `0xf017256b30c9d6f7` / `0x746521a6e1f6d434` | ✅ `toolset.rs:648-653` |
| `SubagentMode::{General, Explore}` 为 `Copy` | ✅ `ys-tool/src/subagent.rs:6-14` |
| `explore` 9 元表、16 轮/300 s 有测试钉住 | ✅ `subagent.rs:2386-2388`、`:1185-1195`、`:3899` |
| `AgentFactory::new` 现 7 参数（加 roles = 8） | ✅ `assembly.rs:73-96` |
| `effective_reasoning_effort` 只有 `/effort`→配置两级 | ✅ `config.rs:451-457`（但还有 `:459`/`:466` 两个同源读者被漏） |
| `finalize_turn_meta` 是 meta 写穿唯一入口 | ✅ `main.rs:1276` ← `app_loop.rs:1671`（设计指错了落点） |
| `apply_resumed_workspace` 同目录早退 | ✅ `app_loop.rs:1446-1448`（设计未覆盖） |
| 自定义 prompt 短路整体 return | ✅ `prompt.rs:37-40`、`:285-299`（设计未对接） |
| 复用 `Scope` / `parse_frontmatter` / `load_body` / `read_head` | ✅ `skills.rs:19`、`:493`、`:323`、`:180` |
| `sys-tui-coding` 不依赖 `ys-runtime`（编译器强制） | ✅ `Cargo.toml` 检查（设计引用的依据成立） |
| `--agent` 在设计中 | ❌ 零命中 |

---

**状态：有风险（需回设计补 3 条 🔴 与 3 条 🟠 后放行实施）。**
