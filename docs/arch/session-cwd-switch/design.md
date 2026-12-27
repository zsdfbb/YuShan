# session-cwd-switch — 架构设计

## 1. 做成什么样子

让**用户**在 TUI 会话里敲 `/cd <目录>` 就地换工作区，**会话历史、角色、模型、todo 全不动** ——
工具表、系统提示词、沙箱写根、记忆作用域四者一起换到新目录。

**做完之后新增三件东西**：一个新的斜杠命令 `/cd`、一个新的协议请求 `Request::SetCwd`、
以及一条 app 侧的公共重建助手（`/resume` 也改用它）。下面就是它们的实际样子。

### 1.1 产物一：命令表新增一行

`crates/ys-tui-coding/src/commands.rs` 的 `COMMANDS`（23 → **24** 条），`cd` 排在 `resume` 之后：

```rust
CommandSpec {
    name: "cd",
    description: "切换当前工作目录（工作区）",
    arg_hint: Some("<dir>"),
},
```

`/help` 与 `/` 补全浮层同源于这张表，故两处自动多出这一行：

```
  /cd <dir>                    切换当前工作目录（工作区）
```

### 1.2 产物二：协议与请求回显

`crates/ys-protocol/src/request.rs` 的 `Request` 新增一个变体：

```rust
/// 切换工作区（`/cd <dir>`）：载荷是用户原话，由 app 侧按当前工作区解析 + 校验。
SetCwd { path: String },
```

**请求**：

```json
{"SetCwd":{"path":"../other-repo"}}
```

**成功回显**（进 transcript，一行）：

```
cwd: /Users/zs/Develop/other-repo
```

**无参**（本地，不发请求）：

```
cwd: /Users/zs/Develop/YuShan
```

**失败回显**（每类都不改任何状态）：

| 情形 | 回显 |
|---|---|
| 目录不存在 | `无法切换到工作区：/nope（No such file or directory (os error 2)），保持当前工作区不变` |
| 不是目录 | `不是目录：/etc/hosts，保持当前工作区不变` |
| 已是当前工作区 | `cwd: /Users/zs/Develop/YuShan（未变）` |

### 1.3 产物三：`/cd` 前后，同一份视图里的四个量

| 量 | `/cd /tmp/scratch` 之前 | 之后 |
|---|---|---|
| `/status` 的 `cwd` 行 | `cwd        /Users/zs/Develop/YuShan` | `cwd        /tmp/scratch` |
| 系统提示头部 | `Current working directory: /Users/zs/Develop/YuShan` | `Current working directory: /tmp/scratch` |
| `bash` / `read` / `write` 的相对路径 | 落在旧目录 | 落在 `/tmp/scratch` |
| 退出行的 `worktree:` 行 | `worktree: YuShan`（若有树绑定） | `worktree: scratch` |

### 1.4 用户看到的一次会话

1. 在 `~/Develop/YuShan` 起 `ys-agent`，做了一段改造，上下文里有 20 轮历史。
2. 要改另一个仓：敲 `/cd ../other-repo`。
3. 看到一行 `cwd: /Users/zs/Develop/other-repo`；状态行与 `/status` 的 cwd 立即变成新目录；
   历史还在，继续问就按新目录的 `AGENTS.md` 与工具工作区回答。
4. 结束后退出：`session:` 行照旧，`worktree:` 行变成 `other-repo`（普通目录也算绑定，见 §4 M3）。
5. 纠错路径：敲错目录 ⇒ 看到 `无法切换到工作区：…，保持当前工作区不变`，一切照旧；`/cd` 无参看当前值。
6. 绕过兜底：不带 `/cd` 时工作区仍是启动目录，真值在 `/status` 的 `cwd` 行与视图快照。

### 1.5 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 只做用户侧斜杠命令，不做模型可调用的工具 | 项目定位：只提供用户侧能力 |
| **D2** | 载荷是原话 `String`，由 app 侧解析 | 相对路径的基准是**当前工作区**（`config.cwd`），TUI 不持 `Config` |
| **D3** | 成功 = 走 `factory.build_role_with_plugins` 整体重建 | 工具表 / 提示词 / `exec` 写根 / 记忆作用域必须一起换；`ToolRegistry` 不 `Clone` |
| **D4** | 抽出 `install_agent` 供 `/resume` 与 `/cd` 共用 | 两处内联同一段重建必然漂移 |
| **D5** | `WorktreeHandle` 照记（等于共享工作区则记 `None`） | 它是退出行与 `SessionMeta.workspace` 的唯一来源 |
| **D6** | skill 目录**不**重扫 | 与 `/resume` 换工作区一致；`Catalogue` 是工厂的不可变字段 |
| **D7** | 在飞的后台命令与子 agent 不杀、不迁移 | 与 `/resume` 同规格；子 agent 在旧目录跑完是正确行为 |
| **D8** | `/new` 沿用 cd 后的工作区 | `/new` 只换会话文件，不碰工作区 |
| **D9** | `/cd` 前先把旧 cwd 钉进 `SessionMeta.cwd`（若还空着） | 否则 `meta.cwd` 被写成新目录，违反「启动 cwd」的既定语 |

## 2. 模块划分与落点

```mermaid
graph TD
  UI["ys-tui-coding: parse('/cd x')"] -->|Request::SetCwd| APP["apps/ys-agent: handle_set_cwd"]
  APP -->|canonicalize + is_dir| V["校验"]
  V -->|Ok| INS["install_agent（与 /resume 共用）"]
  INS --> FAC["AgentFactory::build_role_with_plugins"]
  INS --> W["agent / subagent / exec / config.cwd"]
  INS --> H["WorktreeHandle（退出行 + meta.workspace）"]
```

| 模块 | 职责 | 新/改 | 落点 |
|------|------|-------|------|
| `ys-protocol` | `Request::SetCwd { path: String }` + roundtrip 测试 | 改 | `crates/ys-protocol/src/request.rs:47-106` |
| `ys-tui-coding` | 命令表 + 解析 + `LocalAction::Cwd` + 断言 | 改 | `crates/ys-tui-coding/src/commands.rs:40,171,234,1057,1329,1887` |
| `ys-agent` | `handle_set_cwd` / `install_agent` / 抽取 `/resume` 的重建段 | 改 | `apps/ys-agent/src/app_loop.rs:625,1674` |
| 文档 | 命令计数 23 → 24、命令表补一行 | 改 | `docs/architecture.md:810,845`、`docs/design-final/coding-agent-tui.md`、`scripts/doc-consistency.sh:51` |

**依赖方向不变**：`ys-protocol` 不认识 `ys-agent`；重建全部发生在 app 侧。

## 3. 关键数据流

```
TUI: "/cd  ../other-repo"
  → parse：有参 ⇒ Action::Request(Request::SetCwd { path: "../other-repo" })
            无参 ⇒ Action::Local(LocalAction::Cwd)（打印 view.cwd，不发请求）
  → app: handle_set_cwd(path)
      1. 解析：相对路径 × config.cwd ⇒ 绝对路径
      2. 校验：canonicalize ⇒ NotFound / PermissionDenied ⇒ 一行提示，返回（状态全不动）
                is_dir() == false ⇒ 「不是目录：…」，返回
      3. 幂等：same_dir(target, config.cwd) ⇒ 「cwd: …（未变）」，返回
      4. 钉旧值：wiring.update_meta：meta.cwd 还空着就写当前 config.cwd（D9）
      5. 重建：install_agent(…, target, 当前角色)
             ↘ 失败（BuildError）：一行警告，返回；此时**尚未**改任何字段
      6. 记账：config.cwd = target；worktree.record(同共享 ⇒ None，否则 from_path(target))
  → finish_request：push_view ⇒ CodingView.cwd = config.cwd（TUI 立即看到新目录）
```

**原子性**：1–4 全是只读校验；第 5 步是唯一可能失败的地方，且它在**替换任何字段之前**完成。
⇒ 要么全换，要么全不改。

## 4. 有界性与可测不变量

- **M1 · 四者同源**：`/cd` 成功后，`config.cwd` 与 agent 的 `working_dir`、`exec` 的写根、
  系统提示里的 `Current working directory` 行、`CodingView.cwd` 指向同一目录。
  变异靶：删掉 `install_agent` 里的 `*agent = built.agent` ⇒ 视图 cwd 变了、工具仍写旧目录，用例必红。
- **M2 · 失败零副作用**：目录不存在 / 不是目录 ⇒ `config.cwd`、`agent`、`exec`、`worktree` 全不变。
  变异靶：去掉 `is_dir` 校验 ⇒ 用例（写向文件路径）必红。
- **M3 · 句柄同步**：`/cd` 成功后 `worktree.get()` 指向新目录（等于 `default_workspace` 时为 `None`）；
  回合末 `SessionMeta.workspace` 随之更新。
  变异靶：删掉 `worktree.record(...)` ⇒ 退出行与 meta 仍指旧目录，用例必红。
- **M4 · 幂等**：目标等于当前工作区 ⇒ 不重建（`agent` 未换、无插件折表）且回显 `（未变）`。
  变异靶：删掉 `same_dir` 短路 ⇒ 幂等用例必红。
- **M5 · `meta.cwd` 是启动值**：`/cd` 之前没有回合时，回合末 `SessionMeta.cwd` 仍是**旧**目录。
  变异靶：删掉 D9 的钉值 ⇒ meta.cwd 被写成新目录，用例必红。
- **M6 · 命令表三处同源**：`all_commands()` 含 `cd`（24 条）、`/help` 列 `/cd <dir>`、`parse("/cd x")` 产 `SetCwd`。

## 5. 成本基线

| 形态 | 每会话 | 每轮 | 依据 |
|---|---|---|---|
| `/cd` 不进模型可见面 | — | 0 token | 斜杠命令不进工具表、不改系统提示长度（只换目录字符串本身） |
| 一次 `/cd` 的重建 | 一次 `build_role_with_plugins` | — | 与 `/resume` 换工作区同量级（`probe_cache` 按 `(workspace, 策略)` 缓存） |
| `meta.cwd` 钉值 | 一次 `update_meta`（仅首次） | — | 与回合末写 meta 同一个调用 |

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| 只改 `config.cwd` 不重建 | 提示词说新目录、工具写旧目录 | 漏接重建 | M1 用例 + 变异 |
| `WorktreeHandle` 没同步 | 退出行 / meta / 下次 `/resume` 指旧目录 | 漏 `record` | M3 用例 + 变异 |
| `Catalogue` 仍从旧根 | 新项目的 `.yushan/skills` 不可见 | 换到另一仓 | **接受**（与 `/resume` 同），记在 §8 |
| 在飞子 agent 在旧目录跑完 | 结果落在旧树 | 切目录前有子 agent 在跑 | **接受**（与 `/resume` 同） |
| 退出行 `worktree: <普通目录名>` 字面不准 | 只是文案 | `/cd` 到普通目录 | **接受**，不新增行 |

**动手前必须先验证**：`install_agent` 是否真在替换字段前完成全部可能失败的步骤（`fold_plugins` + `build`）。

## 7. 测试矩阵

| 层 | 用例 | 变异靶 |
|---|---|---|
| 协议 | `SetCwd` roundtrip（`request.rs`） | — |
| TUI | `parse("/cd x")` → `SetCwd`；`parse("/cd")` → `LocalAction::Cwd`；命令表 24 条与逐条列名 | M6 |
| TUI | `/help` 含 `/cd <dir>`；`apply_local(Cwd)` 打印 `view.cwd` | M6 |
| app | `/cd` 成功后 `view.cwd` / `worktree.get()` / meta.workspace 一致，且模型写相对路径落进新目录 | M1、M3 |
| app | 目录不存在 / 不是目录 ⇒ 全状态不变 | M2 |
| app | 幂等：同一目录 ⇒ `（未变）` | M4 |
| app | `/cd` 前无回合 ⇒ 回合末 `meta.cwd` 仍是旧目录 | M5 |
| 文档 | `doc-consistency.sh`：架构文档含 `/cd` 且计数为 24 条 | — |

## 8. 决策与否决理由

**D1 · 只做用户侧。** YuShan 只提供用户侧能力；模型侧（`bash` 的 `cwd` 参数、持久 shell 等）不进入
方案空间（`context.md` 附录 A 已记那一路的既有结论）。

**D2 · 载荷是原话。** 相对路径的基准取 `config.cwd`（当前工作区），不是进程 cwd —— 用户眼里只有工作区，
`same_dir` 与工具路径也都以它为基准；TUI 不持 `Config`，故解析必须放 app 侧。

**D3 · 整体重建，不做热改。** `Agent` 冻结持有 `registry` / `cwd` / `system_prompt`，
`ToolRegistry` 不 `Clone`（ADR-0034）⇒ 换工作区只能重建。沙箱写根 `exec` 必须一起换，
否则 `! command` 与 `bash` 沿旧写根（`app_loop.rs:1738` 已有这条注释）。

**D4 · 抽 `install_agent` 共用。** `/resume` 现在内联了「fold_plugins → build → 换四样 → 设 cwd」；
`/cd` 若再抄一份，`subagent` / `exec` 这些容易漏。两条路径只在**判定**上不同：`/resume` 是四情形
（记录树在 / 记录失效 / 无记录且在工作树 / 无记录且共享），`/cd` 就是用户给的路径，无需判定。
`/agent`（切角色）不接入 —— 它不换工作区，改动面收益不抵风险。

**D5 · `WorktreeHandle` 照记。** 它喂两处：退出行 `worktree: <name>` 与回合末 `SessionMeta.workspace`
（`app_loop.rs:2073-2088`）。不记的话 `/cd` 之后 `/resume` 会回到旧目录。
与共享工作区相同 ⇒ 记 `None`（与启动期无显式绑定的形态一致）。

**D6 · skill 目录不重扫。** `AgentFactory.catalogue` 是不可变字段；`/resume` 换工作区也不重扫
（既定口径）。重扫要把它与 `config.skills` / `config.skills_omitted` 一起变成可变，本需求不付这个代价。
副作用已知：`/cd` 到另一仓后，新仓的 `.yushan/skills` 与 `<cwd>/.yushan/agents` 不可见。

**D7 · 在飞的不管。** 后台命令注册表、`subagent_live`、`subagent_results` 都是进程级 `Arc`，
跨重建共享；旧工作区跑完是正确结果。杀进程会丢正在产出的结果。

**D8 · `/new` 沿用。** `handle_new_session` 本来就不碰 `config.cwd` 与 `worktree`（`app_loop.rs:1174-1191`）。

**D9 · 先钉 `meta.cwd`。** `finalize_turn_meta` 用 `config.cwd` 填 `SessionMeta.cwd`（只在还空着时写，
`main.rs:1542-1546`）。`/cd` 之后首个回合末就会把**新**目录写进去，与「`cwd` 是会话归属目录、首次写一次、
读取方绝不可据它切工作区」（`meta.rs:51-52`）冲突。最小修法：`/cd` 成功前把**旧**值写进空槽
（`update_meta`，只在 `is_none()` 时）—— 不新增参数、不碰 23 个参数的 `run_turn_chain`。

**否决的候选**：
- **`bash` 加 `cwd` 参数 / 持久 shell**：模型侧，不入方案空间。
- **无参 `/cd` 回共享工作区**（候选 B）：多一个语义要解释；用户可直接 `/cd <路径>`，无参给当前值更顺手。
- **`~` 展开**：只在 shell 才有的事；`/cd` 只认绝对路径或相对当前工作区，回显里说明。
- **`/agent` 也接入 `install_agent`**：它不换工作区，收益不抵改动风险（保留原实现）。
- **skill 根重扫**：见 D6。
