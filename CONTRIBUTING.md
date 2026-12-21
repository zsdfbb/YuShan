# 如何贡献

> 本项目是单人主导的开源项目（`v0.0.1`，接口还会动）。下面是实际的规矩，
> 不是模板话——每一条背后都能追溯到 [`AGENTS.md`](AGENTS.md) 或 `docs/` 里的具体文档。

三条总纲，后文都在展开它们：

1. **先归类，再动手** —— 想法落在 Event / Tool / Follow-up / Hook 哪个桶，决定了它该不该做。
2. **用本项目自己开发** —— 开发用 skill 来自 `JackCC/claude/skills`，软链到 `~/.yushan/skills` 即可；它们不是装饰。
3. **文档是事实来源** —— 代码改动必须同步 `docs/`，否则下次谁都不知道现在是什么状态。

## 目录

- [开始之前：确认边界](#开始之前确认边界)
- [用本项目自己开发](#用本项目自己开发)
- [环境](#环境)
- [动手之前：先归类](#动手之前先归类)
- [硬性约束](#硬性约束)
- [代码约定](#代码约定)
- [测试](#测试)
- [提交与 PR](#提交与-pr)
- [改动的文档要求](#改动的文档要求)
- [问题排查与方向](#问题排查与方向)
- [附录：加一个工具](#附录加一个工具)

## 开始之前：确认边界

**先确认你要动的东西归谁管。** 本项目的定位是「只做骨架」：

| 归这里管 | 不归这里管 |
|---|---|
| 模型调用、消息状态、工具调用循环、事件流 | 沙箱、隔离、权限、审批、多租户安全 |
| Agent 运行时本身 | 业务级工作流 |

安全相关的需求请去 [seabox](https://github.com/zsdfbb/seabox)。
在这里提「加个权限拦截」会被拒绝——不是不欢迎，是定位冲突（见 [`docs/CONTEXT.md`](docs/CONTEXT.md)）。

## 用本项目自己开发

仓库不内置 skill：skill 的**单一来源是 `JackCC/claude/skills`**。
开发用 skill（`arch-*` / `diagnose` / `sequential-workflow` / `pdf-analysis` 等）从那里软链到
`~/.yushan/skills` 即可——这个项目日常就是这样迭代的。

### 装一次

```console
$ ./scripts/cargo-build.sh build --release   # 先有二进制
$ ln -sfn ~/Develop/JackCC/claude/skills/<name> ~/.yushan/skills/<name>   # 逐个软链
$ ./target/release/ys-agent           # 重启后生效：skill 目录只在启动期扫一次
```

软链而非复制：上游改了立刻生效，不用重跑。
扫描根恒为 `<cwd>/.yushan/skills` 与 `~/.yushan/skills`，**顺序即优先级**（项目级胜出）。
没有环境变量可配——这是 ADR-0019 的 D2′。

### 哪个 skill 配哪个任务

| 你要做的事 | skill | 落在哪 |
|---|---|---|
| 不熟一块代码、需求还糊 | `arch-explore` | `docs/arch/<需求>/context.md` |
| 有几个方案要比较 | `arch-design` | `docs/arch/<需求>/design.md` + `adr-<slug>.md` |
| review 一个设计或已有代码 | `arch-validate` | `docs/arch/<需求>/review.md` |
| 有个难查的 bug / 性能回退 | `diagnose` | 修复 + 回归测试 + 回写 `docs/design-final/` |
| 端到端做一个功能（设计 → 实现 → 归档） | `sequential-workflow` | design-plan / exec-plan / report + 回写 `design-final/` |
| 读论文、合同、扫描件 | `pdf-analysis` | 提取结果（分页落盘，`read` 续读） |

命令名 = 目录名，在 TUI 里直接 `/arch-explore`、`/sequential-workflow` 触发；
在 `-p` / `--json` 模式下同样可用。

### 常见任务走哪条路

| 场景 | 起手 | 收尾 |
|---|---|---|
| 修一个明确的 bug | `diagnose` | 回归测试 + 回写 `docs/design-final/`，需要时补 `docs/reports/<日期>-<主题>-report.md` |
| 小改动（≤3 文件） | `sequential-workflow` 的 `quick` 方案 | 回写 `docs/design-final/` |
| 完整功能（多文件 / 跨 crate） | `arch-*` → `sequential-workflow` 的 `full` 方案 | plan 归档到 `completed/` + 回写 `design-final/` |
| 纯文档订正 | 直接改 | 无（但别与代码打架） |

`sequential-workflow` 的硬要求值得先知道：**orchestrator 负责协调/审阅/决策，能并行（≥2 互不相交单元）或有独立视角需求时才派 subagent，其余（元文档、脚本、单单元实现）自己做**；实现前先建字节级基线（`scripts/baseline.sh`），
review 靠 `git diff <baseline>` 拿证据，而不是看返回消息。

### ⚠️ skill 正文里的 Claude Code 术语

skill 是从 Claude Code 生态里搬来并改造过的。正文里出现的 **plan mode、
`EnterPlanMode` / `ExitPlanMode`、Explore agent** 指的是 Claude Code 的机制；
**本 runtime 没有 plan mode**（系统提示里明确写了 "no plan mode"，
见 `apps/ys-agent/src/prompt.rs`）。

遇到这类指令时的等价做法：

- 「Phase 1 处于 plan mode，只读」→ 就是**先读后写**：这一阶段只用 `read` / `grep` / `find` / `ls`，
  不改文件、不跑有副作用的命令。约束来自你自己守规矩，不是来自平台。
- 「`ExitPlanMode` 后进入 Phase 2」→ 读完、核完、跟用户确认完，再开始写。
- 「派 Explore agent 搜索」→ 本 runtime 有 `subagent` / `subagent_async`，直接派即可
  （子 agent 的工具表和父 agent 一样，别指望它有额外能力）。

skill 里提到的 `docs/arch/`、`docs/design-plans/`、`docs/exec-plans/`、`docs/reports/`
**都是本仓库真实存在的目录**，产物直接落进去，不需要另建结构。

## 环境

```console
$ git clone https://github.com/zsdfbb/YuShan.git && cd YuShan
$ ./scripts/cargo-build.sh build --release
```

- **Rust 1.88+**（edition 2024，见 `Cargo.toml` 的 `rust-version`）。
- **必须用 `./scripts/cargo-build.sh`，不要直接 `cargo build`**。rustc 的增量编译从不删旧的
  `.rcgu.o`，改 `ys-core` 每次涨 6,247 个文件；堆到 92 万时改底层 crate 的增量编译会从 4 秒变成 163 秒。
  脚本会在条目数超阈值时自动清理（`CARGO_GUARD_LIMIT` 可调）。
- **必须用 `./scripts/par-test.sh` 跑全量测试，不要用 `cargo test --workspace`**。后者串行跑各测试
  二进制（≈34 秒），脚本跨二进制并行（≈7 秒），用例完全相同。直接跑 `cargo test --workspace`
  不算跑过测试。它开跑前先跑函数长度 lint（`scripts/lint-fn-length.py`），超长函数直接拦下；
  只想跑测试可加 `--no-lint`。

本仓库**没有 CI**。合入前的门禁就是下面这几条本地命令，请自己跑完再提 PR
（见「[提交与 PR](#提交与-pr)」）。

## 动手之前：先归类

拿到一个「想让 agent 做 X」的想法，**先判断它落在哪个桶**，再想实现。
判断依据在 [`docs/extension-points.md`](docs/extension-points.md)：

```text
Event      发生了什么      （只观察，不可改流程）
Hook       下一步怎么处理    （可改流程；本项目有意推迟，见 ADR-0014）
Component  谁来提供能力     （Model / Tool / Session / EventSink）
Loop       按什么规则推进
```

一句话动机：**本项目有意不建通用 hook 系统**。绝大多数「看起来要 hook」的需求，
其实是 **Event** 或者 **Tool**。

判断链的核心是三个问题：

1. 只是想知道某事发生了，还是要**改变**流程？ → 前者是 Event 消费者，到此为止
2. 是模型决定何时做，还是无论如何都必然发生？ → 前者是 Tool
3. 发生在回合之内还是回合之间？ → 回合内改工具自己；回合之间是 Follow-up

## 硬性约束

这些是 [`docs/design.md`](docs/design.md) 的不变量加历次 ADR 的摘要。
**新增代码违反任何一条都算设计偏离，需要先改设计文档。**

- **依赖方向单向**：`ys-core` ← 组件接口 ← loop/runtime ← 应用适配器
  - `ys-core` / `ys-event` / `ys-protocol` **不含 tokio**（直接与间接皆无）
  - `ys-tui-coding` **不依赖 `ys-runtime`**——渲染层不认识 `Agent`，这条靠 crate 边界强制，不靠自觉
  - **UI 线程必须无 runtime 上下文**（它用 `blocking_send`），这条编译器管不住
- **不跨动态库边界传递 Rust trait object、Tokio 类型或跨库所有权对象**
  - 推论：`ModelEventSink` 必须保持同步 `fn`
- **不做安全**：`ToolRegistry` 只按名字查找工具
- **Agent 无状态**：不持有 session / events / model
- **工具面恒定**：工具不能按登录态或配置增减。工具一旦消失，模型会把「工具没了」
  误读成「我记错了」。降级一律发生在**调用期**（返回明确错误）
- **取消即消息**：每回合必须新建 `BoundarySource`——`Abort` 的标记永久置位，复用会让上一回合的取消立刻取消之后每个回合
- **信道契约**：有界、容量可配；信道满时实现必须内部缓冲，不得返回 `Err`；
  循环内的自由函数 `emit()` 总是走异步路径；`-p` / `--json` 的消费必须与 turn 并发
- **`capabilities.rs` 绝不 print**：一切输出走 `Outbound::Output` → transcript

新增第三方 crate 之前先问一句「标准库或现有依赖能不能做」：本项目长期保持
**零新依赖**完成特性（例如 skills 的 frontmatter 就是自写子集解析，而不是引入 YAML 库）。
需要新增时，在 PR 描述里写清楚为什么。

## 代码约定

- **文档、注释、讨论、commit message、PR 描述用中文**；代码标识符用英文（专名可夹英文）
- **注释最多一行**（`//` / `///` / `//!` 同此上限，`src/lib.rs` 模块头除外）：一行写不完 ⇒ **只保留最重要的
  那一句，其余不写**。只写读代码读不出来的东西（不变量、外部契约、踩过的坑）。
  **唯一例外：`src/lib.rs` 的 `//!` 模块头不限行数**（crate 级契约的唯一落点）。
  禁止连续 `//` 块 > 1 行、无主 `// TODO`、被注释掉的代码。
  审计口径：`python3 scripts/audit.py comments`（只读，支持 `--paths` / `--json`）。
- **函数不超过 100 代码行**（排除空行与注释行）：超了就拆出具名辅助函数，不得用
  `#[allow(clippy::too_many_lines)]` 绕过。`./scripts/par-test.sh` 每次测试前自动跑这条 lint；
  单独跑用 `python3 scripts/lint-fn-length.py`（`--max` / `--paths` / `--json` / `--self-test`）。
- **注释只写当前设计**——不写变更叙事（「以前是…」「修过…」），不拿别的产品当理由。
  设计的 why 进 `docs/adr/`，变更过程进 `git log`
- **测试隔离**（踩过坑）：临时目录名必须含进程内原子序号 + `process::id()`；
  进程级 env 改写必须走 `crate::test_env::env_lock()` + `EnvRestore`（RAII 恢复）
- **流式 / 字节路径注意 UTF-8 边界**：缓冲是字节级，只在完整行上解码
- `tmp/` 已被 `.gitignore` 忽略，别把正式内容放进去

## 测试

改动要能对应上 [`docs/design.md`](docs/design.md) §12 的测试矩阵条目。三个层次：

| 层次 | 位置 | 怎么跑 |
|---|---|---|
| 单元 | 各 crate 的 `#[cfg(test)]` | `./scripts/par-test.sh` |
| 集成 | `apps/ys-agent/tests/*.rs`（子进程、无凭证） | 同上 |
| 端到端 | `tests/e2e*.rs`（`#[ignore]`，要真凭证） | `cargo test -p ys-agent e2e -- --ignored --nocapture` |

端到端与基准需要 `YUSHAN_API_BASE` + `YUSHAN_API_KEY`：

```console
$ cargo test -p ys-agent --test e2e_bench -- --ignored --nocapture   # 轮数 / 墙钟 / ttft·gen·tools 切分
$ cargo test -p ys-agent --test e2e_skills -- --ignored --nocapture  # skill 目录段的真实 token 成本
```

**关键逻辑要做变异测试**：注入 bug 验证测试能抓到。本项目多个真 bug（死锁、UTF-8 损坏、
`/new` 失效、单击冻结视窗）都是「测试全绿时依然存在」，靠变异测试与端到端复现才暴露。
仓库里现成的变异入口（跑完给汇总表，并保证还原）：

```console
$ python3 scripts/mutation.py              # 全部 83 条，8 组
$ python3 scripts/mutation.py --list       # 只列清单
$ python3 scripts/mutation.py wheel        # 只跑一组（cancellation / goal / selection / theme / vision / wheel）
$ python3 scripts/mutation.py cancellation 3 7   # 只跑该组指定编号
$ python3 scripts/mutation.py --check-anchors    # 只做锚点自检（不编译、不改文件）
```

PR 里请写明：跑了哪些测试、多少条通过、做过哪些变异注入。**不要为了让测试变绿去放宽断言**——
那等于把 bug 焊死。

## 提交与 PR

### commit message

`conventional commits` 前缀 + 中文一句话结论；正文写**为什么**和**验证**，不写「改了什么」
（`git diff` 已经说了）。仓库里既有提交就是这个风格：

```
feat(tui): 输入框选区 + 复制落到系统剪贴板 + /keybind

复制「不好用」的根因不在选区逻辑，而在写出去的那一步只有 OSC 52：
VS Code 集成终端的 xterm.js 不实现它，而那正是主要使用场景。

- 剪贴板写入改为双发：本机工具 + OSC 52（保留给 SSH / 容器 / tmux）。

验证：ys-tui-coding 497 passed；17 处变异注入全部被抓到；fmt/clippy 干净。

ADR: docs/adr/0057-input-selection-and-system-clipboard.md
```

要点：

- 常见前缀：`feat` / `fix` / `docs` / `test` / `refactor` / `perf` / `chore`，scope 用模块名
  （`tui` / `subagent` / `skills` / `readme`…）
- 决策类改动**必须**在末行给出 `ADR: <路径>`；没有 ADR 就说明只是实现细节
- 验证段写实测数字（用例数、注入数、耗时），不写「测试通过」四个字

### 提 Issue / PR

- **Bug**：附复现步骤、`--json` 输出或 debug 日志片段（`~/.yushan/logs/debug-*.jsonl`，
  `YUSHAN_LOG_DIR` 可改目录）
- **新功能**：先开 Issue 说清楚「它落在哪个桶」（见[上文归类](#动手之前先归类)），
  比直接提 PR 更容易推进；想要设计先行，直接跑 `arch-explore` 把 `context.md` 附上
- **PR**：小而聚焦，一个 PR 做一件事。描述里包含：

  ```text
  - 为什么：对齐哪条 ADR / 解决什么问题（没有就说明是纯实现细节）
  - 怎么验的：命令 + 实测结果（用例数 / 注入数）
  - 文档同步：改了哪些 docs / ADR / AGENTS.md（对照下面的矩阵，写「无」也要写）
  ```

### 提交前自查

**先装一次钩子**（git 不从仓库自动加载钩子，clone 后必须手动跑一次）：

```console
$ ./scripts/install.sh hooks          # core.hooksPath = scripts/git-hooks
$ ./scripts/install.sh hooks --status # 确认已装
```

装好后 `git push` 会自动跑 `./scripts/verify.sh --tests-only`（约 10–12s）。**只跑测试，
不跑变异测试** —— 后者每个变异体都要重编，全套数分钟，作为 pre-push 太慢；
慢的钩子会被 `--no-verify` 绕过，那时连测试都拦不住。

手动自查（钩子只覆盖推送，且测试跑的是**工作区**而非待推送的提交）：

```console
$ ./scripts/verify.sh                         # 完整门：测试 + 4 个变异脚本
$ ./scripts/verify.sh --tests-only            # 只跑测试（与钩子相同）
$ cargo clippy --all-targets && cargo fmt     # 无告警、格式干净
$ bash scripts/doc-consistency.sh             # 文档对账（改过文档时）
```

**完整门 `./scripts/verify.sh` 仍是发版 / 改关键逻辑前必须跑过一次的** —— 钩子只挡住
「测试失败」，挡不住「测试恰好把 bug 写成了契约」。上一轮拖选就是这么失效的：
测试全绿、功能全坏，只有变异测试能发现。

跳过钩子：`git push --no-verify`（工作区有无关改动、急发版等场景）。

> 钩子与 [ADR-0014](docs/adr/0014-follow-up-without-hook-system.md) /
> [ADR-0021](docs/adr/0021-plugin-seam-without-hook-system.md) **无关**：那两条说的是
> 运行时**Agent 不建通用 hook 系统**（`AgentEvent` vs Hook 的边界），与本处的 git 钩子
> 是两回事。

## 改动的文档要求

**代码改动必须伴随文档**，因为本项目的文档是事实来源：

| 你改了什么 | 需要同步 |
|---|---|
| 新增 / 修改模块或接口 | [`docs/design.md`](docs/design.md) §12 测试矩阵要有对应条目 |
| 任何设计决策（取舍、否决某方案） | 新增 [`docs/adr/`](docs/adr/) 记录 why |
| 已实现的功能 | [`docs/design-final/`](docs/design-final/) 更新 as-built（**含实现与设计的分歧**） |
| 走了一遍完整设计流程 | `docs/arch/<需求>/` 的 context / design / review 留在原地，plan 归档到 `docs/design-plans/completed/`、`docs/exec-plans/completed/` |
| 做完了一件 TODO | 从 [`docs/TODO.md`](docs/TODO.md) **删掉条目**（不是标「已完成」） |
| 改了目录结构 / 命令 / 环境变量 | 同步 [`AGENTS.md`](AGENTS.md) |
| 改了贡献流程本身 | 同步本文件 + [`README.md`](README.md) 的入口 |

**指针纪律**：任何「X 当前是 Y 状态」的静态断言，必须引用 `code/` 或带标记的
`docs/design-final/`。旧 ADR 和旧设计计划只记 **why**，不能用来佐证 **now**。

## 问题排查与方向

找不到方向时看 [`docs/TODO.md`](docs/TODO.md)——那是跨轮次的工作台账，每条都标了还差什么、
凭什么说它还没做。里面有明确欢迎认领的方向（比如子 agent 多角色、跨会话输入历史），
也有**有意不做**的（PTC、动态插件热插拔），后者别浪费时间。

遇到疑难 bug 不要硬猜，先跑 `diagnose`：它的第一步是**建立反馈回路**（能稳定复现的命令），
没有回路之前的所有推理都不可信。

## 附录：加一个工具

以 `ls` 为例，实际要碰三个地方：

```
adapters/tools-basic/src/ls.rs       实现 Tool，含 spec() 与执行
adapters/tools-basic/src/lib.rs      pub use
apps/ys-agent/src/toolset.rs     builtin_plugins() 里声明 ToolPlugin，order 即顺序
```

⚠️ **工具面恒定**是硬约束（见「硬性约束」）。另有四处连带影响：

- **顺序的唯一声明处是 `builtin_plugins()` 里各插件的 `order`**（经 `sort_plugins` 升序折表）。
  测试侧另有一份**独立的** `EXPECTED_ORDER_FOR_TESTS` 字面量对账 —— 两边都改才能保持绿，
  这正是它要拦的漂移。
- `order` **必须唯一**（`sort_plugins` 校验）：重复会让工具序退化为「声明先后」，
  与「序必须是显式常量」相违。
- **工具描述与 guideline 声明在 `apps/ys-agent/src/tool_prompts.rs`**，按工具名索引
  （`prompt_for(name)`）。新工具没在那里声明 ⇒ 系统提示词里该工具的描述退化为兑底文案，
  编译与既有测试全绿。
- 工具表的**顺序即契约**：子表 JSON 必须是父表的字节前缀，这样 prompt cache 才命中。
  父表追加段（`bash_bg` + `subagent_async` + `subagent_send` + `todo`）的顺序不能重排。
  改之前读 [`docs/design-final/coding-agent-tui.md`](docs/design-final/coding-agent-tui.md) §13.1（装配形态在 :723 起）。

---

不确定某件事该不该做？直接开 Issue 问。**问错比做错便宜。**
