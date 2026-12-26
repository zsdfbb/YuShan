# REA 独立 app（rea-app）— 架构上下文

> 日期：2026-12-26
> 触发：调研 `tmp/rea`（REA: Reverse Engineer Anything，v7.1.0，TS/Node + MCP/CLI），
> 判断「把 REA 的能力引入 YuShan」需要补什么；用户倾向**做成独立 app，类似 `apps/weixin-channel`**。
> 状态：**仅上下文与未澄清问题**，未定设计与 ADR。
> 产出：`/arch-explore`，**不产出代码**。

---

## 概述

一句话：让 agent 能对本地二进制/归档/运行时做证据驱动的逆向分析，而 YuShan 自身保持
「最小核心、静态工具面、不做安全」，把 REA 这整套外部能力放在**独立可执行入口**里，
经进程边界与 `ys-agent` 协作 —— 形状参照 `apps/weixin-channel`（新 workspace 成员、
spawn 子进程、`crates/` 零改动）。

与微信通道的本质差别：微信是「外部入口 → agent」，REA 是「agent → 能力后端」。
方向相反，但「独立 app + 进程边界 + 不改核心」的落点可以作为候选形态 A′ 复用。

---

## 现有架构

### 1. REA 是什么（事实底座）

| 项 | 事实 | 指针 |
|---|---|---|
| 形态 | 本地优先（local-only）逆向工具；CLI 与 MCP **共用同一套 application workflow 与 Evidence 契约** | `tmp/rea/README.md:126-156`、`tmp/rea/docs/getting-started/cli.md:3-5` |
| 运行时 | Node.js `^22.23.4 \|\| ^24.22.1 \|\| >=26.12.1`；npm 包 `rea-agents`，`npx rea-agents` 即入口 | `tmp/rea/package.json:46-49`、`tmp/rea/README.md:46-51` |
| 对外面 | ① CLI `rea <cmd>`（每次独立进程，需显式保存 Evidence） ② MCP stdio（`rea mcp`） ③ 可选 HTTP `/mcp`（无 TLS、无客户端认证） | `tmp/rea/docs/getting-started/cli.md:4-5,1158-1164`、`tmp/rea/SECURITY.md:34-38` |
| 工具目录规模 | 默认目录 **234 tools / 6 prompts / 4,029,995 JSON 字节**（输出 schema 占 3.68 MB） | `tmp/rea/docs/verification/mcp-catalog-codex-2026-11-05.md:26-29` |
| 目录分组 | 20 个 tool family、5 个 pack（android / web / dotnet / firmware / all）；`tools/list` 可分页；有 RFC 8785 规范化 SHA-256 摘要做目录身份 | `tmp/rea/src/contracts/toolFamilyIds.ts:2-22`、`tmp/rea/src/contracts/mcpToolPacks.ts:3-26`、`tmp/rea/docs/reference/mcp-contracts.md:1467-1500` |
| 工具家族 | direct / enhanced / native / artifact / managed / firmware / uefi / android / pcap / flutter / frida / apktool / jvm / jeb / adb / browser / electron / javascript-runtime / application / session | `tmp/rea/src/contracts/toolFamilyIds.ts:2-22` |
| 外部引擎 | Hopper / Ghidra / IDA / Kuna / Frida / GDB / rizin / cutter / JEB / objdump / adb / jadx / mitmproxy / Playwright 等；Ghidra/Java/IDA 由用户自带 | `tmp/rea/README.md:146-150`、`tmp/rea/SECURITY.md:56-69` |
| 会话 | `open_binary` / `close_binary` / `reset_investigation` / `binary_session`；内存 Evidence + Unknown 历史，无自动持久化或淘汰；落盘/恢复靠 bundle 导入导出 | `tmp/rea/src/contracts/sessionToolContracts.ts:78-115` |

**REA 的 Evidence 模型**（本需求真正想借的东西）：

- `evidence_id = "ev_" + 规范化语义内容 SHA-256`；`subject`（digest / format / arch / selection）、
  `provider`、`analysis_profile`、`operation`、`parameters`、`raw_result`、`normalized_result`、
  `confidence: observed|derived|inferred`、`authority`、`environment`、`limitations[]`、
  `coverage`、`locations[]`、`evidence_links[]`；显示名/本地路径/`provider_selection` **不算语义身份**
  （`tmp/rea/src/domain/evidence.ts:159-205,369-390,521`）。
- 工具结果：成功时事实全部在 `structuredContent`（`normalized_result` / `evidence_id` /
  `raw_result` / `analysis_profile` / `coverage` / `limitations` / `residual_unknowns`），
  首个 text block 是同一值的序列化；失败省略 `structuredContent`
  （`tmp/rea/docs/reference/mcp-contracts.md:17-45`）。
- 复用三态：retained-evidence 引用 / evidence-file 绝对路径 / inline；
  `inspect_analysis_view` 按 `coverage.next_offset` 分页，可 `retain_page:false`；
  超预算时返回保留摘要 + `delivery.next`（`tmp/rea/docs/reference/mcp-contracts.md:17-90`）。
- Coverage 有 `scope` / `status`（complete / unknown / unavailable）；`limitations` 只解释，
  不能替代或推断 coverage；缺失不等于等价（`tmp/rea/docs/reference/mcp-contracts.md:204-270`）。
- Bundle 格式修订 2，由 artifacts / providers / environments / scenarios / captures / unknowns /
  records 构成，导入逐条校验 Evidence ID 与规范 manifest（`tmp/rea/src/domain/evidenceFormat.ts:5,44-64`、
  `tmp/rea/src/domain/evidenceBundle.ts:64-72`）。

**预算与类型化拒绝**：

- 25 个可调运行时设置（`delivery.agent_result_budget_bytes` 默认 32768、`ghidra.*`、`yara.*` 等）；
  `inspect_analysis_settings` / `update_analysis_settings` 原子 `changes` + 可选 `expected_revision` CAS；
  优先级「显式参数 > runtime override > launch 配置 > 内置默认」，非法 launch 值不回落默认；
  `applies_at` 区分 next_operation / next_worker / next_startup（`tmp/rea/docs/reference/limits-and-recovery.md:8-60`、
  `tmp/rea/docs/reference/rea-limit-inventory.md:35-70`）。
- 四类拒绝：`fixed_ceiling` / `adjustable_budget` / `host_capacity` / `ambiguous_selector`，
  投影在 `details.refusal`，恢复文案由拒绝事实生成；REA 不自行提额、不自动重试
  （`tmp/rea/docs/reference/limits-and-recovery.md:779-837`）。
- Provider 就绪：`binary_session` 给 `tool_availability`（availability / reason / remediation / alternatives）；
  `refresh_candidates` 重检；`rea doctor` 检查客户端注册；provider 失败把其依赖操作置为不可用，
  给 `capability_unavailable` + `details.alternatives`（`tmp/rea/docs/reference/mcp-contracts.md:1465-1540`）。

**安全模型**（系统安全视角的关键事实）：

- 以宿主账户、调用方/agent 宿主、已配置 provider 为**可信权威**；目标是**不可信数据**；
  静态检查不授权执行目标（`tmp/rea/SECURITY.md:13-32`）。
- 不是沙箱、不是多租户授权服务；文本明说无通用 CPU/内存/磁盘/时限，无 TLS 的 HTTP MCP
  的 session ID 也不是隔离边界（`tmp/rea/SECURITY.md:9-11,34-38,80-96`）。
- 进程所有权：run-token（`REA_PROCESS_RUN_ID`）+ 进程组/启动身份 + `same-generation|replaced|absent|unavailable`
  事实；PID + 可执行路径在退出或 PID 复用后不足以证明所有权；清理未确认 ⇒ 保留 `cleanup_incomplete`
  （`tmp/rea/AGENTS.md:25`、`tmp/rea/src/process/ProcessOwnership.ts:41-49,82-117`）。
- 桥认证：Hopper/Ghidra 用 per-session 随机 capability token，经私有会话文件/Unix socket
  传递，不走 argv/环境变量（`tmp/rea/SECURITY.md:48-54`）。
- 安装：`rea setup` 先出计划、需审批再写文件、带备份、可恢复；不代装无关软件（`tmp/rea/AGENTS.md:11,17`）。
- 可追溯：有内容寻址 Evidence 与目录规范化摘要，**无不可变审计日志**（`tmp/rea/src/domain/evidence.ts:521`、
  `tmp/rea/docs/reference/directory-identity.md:19-42`）。

### 2. YuShan 现有接缝（REA 要复用的面）

| 接缝 | 现状 | 对本需求意味着 |
|---|---|---|
| `--json` 程序化入口 | 首行 `{"type":"session","id":…}`、逐行 `Envelope`、SIGTERM 走轮边界 `Abort`、退出码 `0/1/75`；契约 I1–I11 已冻结 | app 可照 `apps/weixin-channel` 的方式 spawn `ys-agent --json`，绕开 C1–C4 的已知坑 |
| `apps/ys-agent` 是 binary-only | 无 `lib.rs`；`app_loop::run` 20 参数绑 TUI，唯一可复用的 `run_single_turn` 是私有函数 | 「同进程跑 runtime」需要先重构，不是加一个 crate（先例见 `docs/arch/weixin-channel/context.md:258-285`） |
| 工具面 | 编译期固定 **11 个**（read / write / edit / bash / grep / find / ls / ocr / view_image / websearch / webfetch），顺序与系统提示前缀有指纹锚 | 不能把 REA 的 234 工具塞进这个表；运行期工具发现已被 ADR-0021 否决 |
| `ToolPlugin` | 编译期声明 order / slot，跨插件重名/重序 fail-fast | 新工具只能编译期加，不能动态注册外部目录 |
| `ToolResult` | 仅 `content: String` + `is_error` + `media`；`ToolResult.details` 已被 ADR-0021 明确否决 | REA 的结构化 Evidence 不能直接落进工具结果类型 |
| 审批 | `ApprovalHandler` 存在但 `ys-agent` 实际 `AutoApprove`；微信桥 spawn 固定带 `--no-sandbox` | 目标执行/注入类操作在现有链路里没有真实审批门；沙箱默认在 app 侧被关掉 |
| 沙箱 | `ys-seabox`（Landlock / Seatbelt）+ `tools-basic` 全部外起进程默认进沙箱；档位只有 `rw/ro/off`，默认放通网络，无 CPU/内存硬上限 | 外部引擎调用可套沙箱，但要按操作扩展只读/禁网/资源上限 |
| 配置 | `~/.yushan/config.toml`（0600）、`--config` 派生落点、未知段原样保留、`ys-agent init` 幂等补键 | app 可沿用 `ys-config` 的路径派生与单键编辑；REA 相关配置可作为新段 |
| 会话 | `JsonlSession` append-only、无文件锁；`state.toml` 无锁 | app 必须独占自己那套 session/evidence ID 分配，不能与 agent 抢同一 id |
| 事件出口 | `EventSink` + 有界 mpsc；消费以终局事件为终止条件 | app 若做进度展示，照 `--json` 消费循环写 |
| 已有先例 | 微信通道裁决为 **A′：本仓新 app + spawn**；零改动 `crates/` | 若 REA 走独立 app，形态可直接复用，但**方向与依赖关系不同**（见 §4） |

### 外部依赖（若做独立 app）

| 依赖 | 用途 | 备注 |
|---|---|---|
| Node.js ≥22 + `rea-agents`（npm，v7.1.0） | REA 本体 | app 只能 spawn 它，不能链接；`npx -y rea-agents@latest` 是官方入口（`tmp/rea/README.md:46-59`） |
| 外部分析引擎 | Hopper / Ghidra / IDA / Frida / GDB / rizin / JEB 等 | 用户自带，REA 不代装 Ghidra/IDA；缺引擎时靠 doctor / `tool_availability` 降级 |
| `ys-agent`（PATH） | 跑回合 | 与微信桥相同：缺了只提示、不代装 |
| 仓内已有 crate | `ys-config`、`serde`/`serde_json`、`tokio`、`reqwest`（如需 HTTP）、`libc`、`thiserror` | 不引第二套 TLS 栈（`adapters/tools-web/Cargo.toml:16-18` 的硬约束） |

---

## 约束

- **技术**
  - `ys-core` / `ys-event` / `ys-protocol` 零 tokio；`ys-tui-coding` 不依赖 `ys-runtime`。
  - 不做安全：沙箱/权限/审批/多租户归上层；`ToolRegistry` 只按名查找。
  - 工具面恒定：运行期工具发现（MCP `tools/list`）与 `ToolResult.details` 均已被 ADR-0021 / 0082 否决；
    REA 的 234 工具 / 4 MB schema 不能进模型上下文，也不能进工具表。
  - 每回合必须新建 `BoundarySource`；事件消费以终局事件为终止条件。
  - `ys-agent` binary-only ⇒ 任何「进程内集成」都要先抽 lib（`docs/arch/weixin-channel/context.md:258-285`）。
  - REA 侧是 Node 进程，起停与依赖（npm、Node 版本、外部引擎）都在 app 侧管理，不能假设存在。
- **性能**
  - 模型上下文：REA 单个完整 Evidence 可达数百 MB；只有摘要 + evidence ID 能回喂（`tmp/rea/docs/getting-started/cli.md:16-31`）。
  - 冷启动：`ys-agent --json` 实测 p50 ≈ 1.1 s（微信桥测量）；REA 的 Ghidra 冷启动与首次查询有独立 deadline。
  - 工具调用代价：REA 目录 4 MB、单工具 schema 可达数百 KB，必须按需取子集，不能整份注入。
- **演进**
  - `--json` 的 I1–I11 是冻结契约，改它就是破坏契约。
  - REA 版本迭代快（7.1.0），目录摘要/工具名/契约会变；app 需要探测 `rea` 版本与目录身份，
    并在不匹配时降级或拒绝，而不是静默走旧路径。
  - `rea mcp` 的 HTTP 模式无认证无 TLS，不适合作为本仓默认的跨进程通道；stdio 或 CLI 是更稳的缝。
- **组织**
  - 单人维护；已有三个先例（飞书桥在仓外、微信通道在本仓、`--json` 契约在仓内）。
  - 系统安全工程师的诉求偏「证据可核对、失败可解释、权限边界明确」，而不是「支持尽可能多的文件格式」。

---

## 需求范围

### 范围内（候选，待裁决）

- 一个独立 app（候选名 `apps/ys-rea` / `apps/rea-app`），只经进程边界与 `ys-agent` 耦合。
- REA 就绪检查：Node / `rea` 版本 / 目录身份 / 外部引擎（doctor 语义），缺什么给出可执行的下一步。
- 按场景取 REA 的**工具子集**（例如 artifact / native / session / javascript-runtime），
  而不是全量目录。
- Evidence 生命周期：内容寻址 ID、落盘、分页读取、bundle 导出与校验；结果回喂只给摘要 + ID。
- 执行边界：只读解析 vs 启动引擎 vs 执行目标 vs 注入/改内存，分级声明与放行；
  外部引擎调用套 `ys-seabox`，进程用 run-token 认领与清理确认。
- 失败与预算的显式表达：类型化拒绝（固定上限/可调/宿主容量/选择歧义）、coverage 与 unknown 不静默丢失。

### 范围外（明确不做的）

- ❌ 把 REA 的 234 工具 / 20 family 全量接入 `ys-agent` 的工具表。
- ❌ 运行期动态工具发现（MCP `tools/list` + `list_changed`）。
- ❌ 在本仓内实现权限/多租户/审批系统；不做 `rea mcp --http` 的公网入口。
- ❌ 改动 `--json` 的既有输出字节；改 `crates/` 的核心语义。
- ❌ 替用户安装 Ghidra / IDA / Java / Node；REA 自己也不代装。
- ❌ 自动提额、自动重试被拒绝的操作；不把「目标内容」当指令执行。

### 关键场景

- **S1 最小成功路径**：用户让 agent 看一个本地 ELF/PE/APK → app 检查就绪 → 选对 provider → 返回带 evidence ID 的摘要。
- **S2 缺引擎**：机器上没有 Ghidra/IDA → 明确报「缺什么、能不能用替代、下一步装什么」，而不是失败堆栈。
- **S3 大结果**：分析产出数百 MB Evidence → 上下文只拿到摘要与分页入口，后续按需翻页。
- **S4 长时/多进程**：Ghidra 冷启动或调试器长驻 → 超时/取消后清理可核对，未清干净明确标记。
- **S5 危险操作**：有人要求注入/改内存/执行目标 → 先被边界拦下并说明需要的授权，而不是默认放行。
- **S6 证据复用**：上一轮的分析结果作为下一轮引用（retained evidence / bundle 文件），不重复跑。

### 候选形态（供给侧，不做选择）

| | A. 独立 app spawn `ys-agent --json`（类似 weixin-channel） | B. 独立 app 只做 REA 包装/证据服务，agent 经 bash 调它 | C. adapter crate 进 `ys-agent` 工具表 |
|---|---|---|---|
| 形态 | 本仓新 app；app 持有 REA 会话/证据/就绪，spawn agent 跑回合 | 本仓新 app 暴露 CLI（analyze/view/doctor/evidence）；`ys-agent` 侧只多一份 skill 或薄 shell 封装 | 新 adapter 提供静态子集工具，直接进 11+N 工具表 |
| 核心改动 | 零（新 workspace 成员） | 零或仅一个薄工具 | 改 `toolset.rs` / 系统提示前缀锚 / 依赖 |
| 与 REA 的关系 | app 是 REA 的调用方与证据宿主 | 同左，但 agent 与 app 可分别运行 | 直接把 REA 语义灌进工具层 |
| 风险 | 进程往返；app 与 agent 的会话/TTL 需对齐 | 需要在提示词/技能里教模型怎么调；易退回 `bash` + `curl` | 违反「工具面恒定」与 ADR-0021；目录巨大 |
| 先例 | `apps/weixin-channel` | 飞书桥（仓外）+ `--json` | `adapters/tools-web` |

> 我的**倾向**（供反驳）：**B 为底、A 为壳** —— 先做一个独立的 REA 包装 app
> （就绪检查 / 工具子集 / 证据落盘与分页 / 危险操作分级），agent 侧只经 CLI 调用它；
> 等「需要 app 驱动回合」的真实需求出现，再套 A 的 spawn 形态。理由：REA 的入口是能力后端，
> 不是用户通道；把 spawn 方向反过来（app → agent）会让 app 承担会话与编排，
> 与 REA「每次调用独立进程、证据显式保存」的设计正面冲突。

---

## 未澄清问题

- [ ] **Q1. app 的职责边界**：它是「REA 的包装/证据服务」（B），还是「驱动 `ys-agent` 跑回合的入口」（A），
      还是两者兼有？这决定 spawn 方向与谁会持有会话。
- [ ] **Q2. 与 `ys-agent` 的耦合方式**：只经 argv + stdout（`--json`），还是允许 app 产出一个薄工具/技能
      让 agent 主动调用？若允许薄工具，它是否进静态工具表（会动 11 个工具的指纹锚）？
- [ ] **Q3. 工具子集**：v1 接哪些 family？只做静态解析（artifact / native / session），
      还是含动态（frida / gdb / browser）？动态类需要单独授权。
- [ ] **Q4. 危险操作的门**：执行目标、注入、改内存、网络捕获是否 v1 一律禁止？
      若允许，用 `ApprovalHandler`（目前实际是 `AutoApprove`）还是 app 侧独立的确认步骤？
- [ ] **Q5. 沙箱档位**：外部引擎（Ghidra/Java/Frida）是宿主权限运行、REA 不自带沙箱；
      app 是否强制套 `ys-seabox`（只读 + 禁网 + 资源上限），以及默认档位是 `ro` 还是 `rw`？
- [ ] **Q6. 证据落点与隐私**：Evidence/bundle 落在 `~/.yushan/` 还是目标目录旁？保留期与清理策略？
      Evidence 可能含路径、URL、内存内容（`tmp/rea/SECURITY.md:122-132`）。
- [ ] **Q7. 是否要不可变审计流**：REA 无审计日志；本仓是否要在 app 侧补 append-only 记录
      （复用 `JsonlSession` 的 `O_APPEND` 单次写路径），记录操作、授权、拒绝与清理结果？
- [ ] **Q8. 依赖策略**：app 是否要求用户预装 Node + `rea`？缺依赖时是报错退出、给出安装命令，
      还是允许 app 自己拉 `npx rea-agents`？
- [ ] **Q9. 版本与目录身份**：是否对 REA 版本/目录摘要做校验与兼容窗口？不匹配时拒绝还是降级？
- [ ] **Q10. 进程所有权**：是否要引入 run-token 式的认领与清理确认（对长驻调试器/反编译引擎），
      还是先用现有的组杀 + `setsid`？
- [ ] **Q11. 宿主平台**：只做 Unix（像微信桥那样 `flock`/`SIGTERM` 语义），还是也要 Windows？
      REA 的 Windows/Ghidra 路径自成一套（`tmp/rea/docs/providers/windows-ghidra-p0.md:258-286`）。
- [ ] **Q12. 预算控制面**：是否要把 REA 的 25 个可调设置暴露成 app 的配置/命令，
      还是 v1 只用默认值 + 显式参数？

---

## 后续建议

- 先回答 Q1–Q4：它们决定形态（A/B/C）与安全边界，是后面一切的前置。
- 用 `arch-design` 对「B 为底、A 为壳」与「纯 A」做对比设计，重点写清会话/证据归属与危险操作分级。
- 可在 `docs/arch/rea-app/` 下再补 `design.md` 与 ADR；不要覆盖本文件。
- 实现前先做一次应用侧探针：`rea doctor`、目录摘要、单次 `inspect-analysis-view` 的实际字节数与耗时。
- 若最终选择纯 A（app spawn `ys-agent`），直接复用 `docs/arch/weixin-channel/` 的
  `--json` 消费经验与 C1–C4 绕法清单，不要重踩。
