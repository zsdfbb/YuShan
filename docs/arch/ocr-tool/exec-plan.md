# 执行计划：OCR 工具

> 对应设计：`docs/design-plans/2026-11-04-ocr-tool.md` / `docs/arch/ocr-tool/design.md`（v2）
> 日期：2026-11-04
> 纪律：**每个 `impl` 与它的 `test` 成对**；同波文件集互不相交；构建与测试入口用
> `./scripts/cargo-build.sh` / `./scripts/par-test.sh`（**不用**裸 `cargo`）。
> 性质：**纯新增能力**，零新增 Rust 依赖、`ys-core` / `ys-tool` 一行不改。

## 波次总览

波次按**依赖深度**编号；同一波内文件集**互不相交**。「串行对」= 一个 `impl` 与其 `test`
改同一批文件，不能并行，但必须**分两个任务**分别 review（`test` 任务要检查断言是否真会变红）。

| 波次 | 串行对 | 文件集 |
|---|---|---|
| **W0（已完成 ✅ 已回查）** | P1 | `adapters/tools-basic/src/ocr/mod.rs`、`ocr/tsv.rs`、`adapters/tools-basic/src/lib.rs`（仅加 `pub mod ocr;`） |
| **W0（已完成 ✅ 已回查）** | P2 | `apps/coding-agent/src/prompt.rs`（加 `ocr` arm）、`assembly.rs`（仅注释）、`docs/design.md` §12 |
| **W1** | [U3 → T3] | `adapters/tools-basic/src/ocr/engine.rs`（新建）、`adapters/tools-basic/src/ocr/vision.swift`（新建）、`adapters/tools-basic/src/exec.rs`（**仅**把 `find_in_path` 从 `fn` 改 `pub(crate) fn`） |
| **W2** | [U4 → T4] | `adapters/tools-basic/src/ocr/mod.rs`（**扩写**：Tool impl + 流水线） |
| **W3** | [U5 → T5] | `apps/coding-agent/src/toolset.rs`（装配 + `EXPECTED_ORDER` + 4 处 `len()` + 2 个指纹锚）、`apps/coding-agent/src/debug_log.rs`（`is_command_tool` 认 `ocr` + `command_fingerprint` 取值键 + `summarize_tool_args` 加臂） |
| **W4** | D1 | `docs/arch/ocr-tool/final.md`（新建）；更新 `docs/design.md` §12 里 ocr 相关条目；`docs/TODO.md` 如条目存在则删 |

### W0 回查结果（2026-11-04 10:58 实测，执行前必读）

两单元均已在工作区落地（未提交）：

- P1 ✅：`adapters/tools-basic/src/lib.rs:10` 有 `pub mod ocr;`；`ocr/tsv.rs` 542 行（`mod tests` 在 `:297`）；
  `ocr/mod.rs` 目前只有一行 `pub mod tsv;`。
- P2 ✅：`prompt.rs:249` 的 `tool_snippet` 已有 `"ocr" => …` arm；`assembly.rs:148-167` 已把 explore
  「7 元」改为「8 元」并写明「新增工具默认进 explore、否决须进排除集」；`docs/design.md` §12 已改
  （含「子表 10 元 / 父表 12 元 = 9 基础 + `bash_bg`」的**既有**收敛与「ocr 落地后 11 / 13 / 9」的前瞻句）。

⇒ **W1 可直接开工**。仍建议开工前跑一次 `./scripts/cargo-build.sh check --all-targets` 确认 W0 绿的基线。

⚠️ 回查时发现的三处行号漂移（本计划所有引用已按实测值写）：

| 位置 | design 写的 | 实测 | 原因 |
|---|---|---|---|
| `assembly.rs` 的 explore 补集推导 | `:152` | **`:167`** | P2 在此处插入了 10 行 ocr 决策注释 |
| `exec.rs::find_in_path` | `:113` | **`:114`** | `lib.rs:10` 一行插入，同 crate 顺延 |
| `toolset.rs` 的 `fp_tools` / `fp_parent` | `~:700` / `~:715` | **`:635`** / **`:677`** | design 的 `~` 估值偏大 |

未漂移且已核实：`toolset.rs:40-50` / `:228` / `:318` / `:495` / `:630`、`prompt.rs:249`、
`debug_log.rs:1084`（`is_command_tool`）/ `:1092`（`command_fingerprint`）/ `:1101`（`summarize_tool_args`）。

## 执行顺序（拓扑序）

```
W0: P1、P2          # 已完成（P2 需回查，见上）
W1: [U3 → T3]       # 依赖 P1（tsv.rs 的列序契约）
W2: [U4 → T4]       # 依赖 U3（engine 的 API 就是 mod.rs 的输入）
W3: [U5 → T5]       # 依赖 U4（要注册的 OcrTool 必须先存在）
W4: D1              # 全绿之后
```

## 全程纪律

- **每个单元的验收是 `./scripts/cargo-build.sh check --all-targets` 全量绿**，不是「本包能编就行」。
  本需求横跨 `adapters/tools-basic` 与 `apps/coding-agent`，单包绿而全量红是常态失败
  （典型：`tool_snippet` 缺 arm、`EXPECTED_ORDER` 与 `vec!` 顺序不一致）。
- **测试用 `./scripts/par-test.sh`**（跨二进制并行，≈7.4s）；需要 cargo 原生输出（`--ignored` e2e）时
  才单独跑 `cargo test`。直接跑 `cargo test --workspace` **不算跑过测试**。
- `./scripts/cargo-build.sh` 的清理阈值只在**改 `ys-core` 类底层 crate** 后才需要留意；本需求不碰
  `ys-core` / `ys-tool`，`target/debug/deps` 增长主要来自 `ys-tools-basic` 与 `ys-coding-agent`，
  正常时长跑不会撞阈值（默认 400,000）。若出现单次增量编译明显变慢，先看阈值再看代码。
- 每个 `impl` 单元的 review 用 `deep`，`test` 单元用 `shallow`（除 T4 —— 流水线含空结果三分与
  字节边界，用 `deep`）。
- 注释纪律：新代码注释只写**当前行为契约**；「为什么这么设计」指回 `docs/arch/ocr-tool/design.md` 的节号。

---

## W0（已完成）

### P1 —— `ocr/tsv.rs` 纯函数层 + 模块挂载

- **type**：`impl`（已完成）
- **目标**：把 TSV → `Vec<OcrLine>` → 三形态渲染做成**纯函数、零 IO、零 tokio**，并用 §1 的
  golden fixture 钉住列序契约。
- **涉及文件**：
  - `/Users/zs/Develop/YuShan/adapters/tools-basic/src/ocr/mod.rs`（当前仅 `pub mod tsv;`）
  - `/Users/zs/Develop/YuShan/adapters/tools-basic/src/ocr/tsv.rs`
  - `/Users/zs/Develop/YuShan/adapters/tools-basic/src/lib.rs`（**仅** `:10` 的 `pub mod ocr;`）
- **依赖**：—
- **验收**：`./scripts/cargo-build.sh check --all-targets` 全绿；`./scripts/par-test.sh -p ys-tools-basic`
  全绿；`cargo test -p ys-tools-basic --lib ocr::tsv` 全绿（解析 / 空 / 畸形列数 / 非 UTF-8 边界 /
  空白与 `width<6` 过滤 / 行级·词级·头行三形态 / 两段 golden fixture）。
- **配对 test**：见 T1′（随 P1 一并完成，写在 `tsv.rs` 的 `mod tests` 内）。
  - **变异点**：头行去掉 `filtered=` ⇒ §3.2 的「全滤 vs 无字」用例变红；过滤条件改成
    `width < 6 || conf == 0` ⇒ golden fixture 变红；列序调换 ⇒ 解析用例变红。

### P2 —— 提示词 arm + explore 注释 + `docs/design.md` §12

- **type**：`impl`（**状态待回查**，见「W0 回查结果」）
- **目标**：工具出现在系统提示的工具清单里，且装配面文档与元数契约同步。
- **涉及文件**：
  - `/Users/zs/Develop/YuShan/apps/coding-agent/src/prompt.rs`（`tool_snippet` 加 `"ocr" => …`）
  - `/Users/zs/Develop/YuShan/apps/coding-agent/src/assembly.rs`（**仅注释**：explore 表「新增工具默认进
    explore，否决须加进 DENY」）
  - `/Users/zs/Develop/YuShan/docs/design.md` §12
- **依赖**：—
- **验收**：`./scripts/cargo-build.sh check --all-targets` 全绿；`grep -c ocr` 在这三个文件上非零。
- **配对 test**：并入 T5（`tool_snippet` 的断言最终在 `toolset.rs` / `prompt.rs` 的测试里；单独为它写
  一个单元不划算）。
  - **变异点**：删掉 `"ocr"` arm ⇒ 回落到 `_ => "Custom tool"`，工具清单里 `ocr` 那一行变成兜底文案；
    断言「清单里 ocr 的描述 != `Custom tool`」即红。

---

## W1

### U3 —— `engine.rs`：注入式探测 + 候选链 + argv + 落盘；`vision.swift` 内嵌

- **type**：`impl`
- **目标**：把「后端细节」全部关进一个模块：`detect_from(PATH)` 纯路径扫描（**不 fork**）、
  `ORDER_MACOS` / `ORDER_OTHER` 候选链、`Kind` 三处穷尽 `match`、`spill` 原子写、
  `swiftc` 源码哈希缓存 —— 对外只暴露 `mod.rs` 需要的少量函数。
- **涉及文件**：
  - `/Users/zs/Develop/YuShan/adapters/tools-basic/src/ocr/engine.rs`（新建）
  - `/Users/zs/Develop/YuShan/adapters/tools-basic/src/ocr/vision.swift`（新建；`include_str!` 内嵌，
    输出**同列序** TSV，坐标换算只在 Swift 侧做一次）
  - `/Users/zs/Develop/YuShan/adapters/tools-basic/src/exec.rs`（**仅**：把 `:114` 的 `fn find_in_path`
    改成 `pub(crate) fn` —— design 写作 `:113`，P1 的 `pub mod ocr;` 一行插入后顺延。
    **本单元不得碰该文件的其他任何内容**）
  - `/Users/zs/Develop/YuShan/adapters/tools-basic/src/ocr/mod.rs`（**仅加 `pub mod engine;` 一行**）
- **依赖**：P1（`tsv.rs::parse_tsv` 的列序就是 `vision.swift` 输出必须满足的契约）
- **要点**：
  - `Kind` + **三条穷尽 `match`**（探测名 / argv / 解析），不建 trait（design §2.1 的判据补精确一条
    写进模块头注释）。
  - 探测**纯路径扫描**、启动期一次、不 fork、不跑 `--version`（ADR-0015）。
  - 落盘：`<temp>/yushan-ocr/`，命名 `<stem>-<fnv1a64(image_bytes ‖ lang ‖ granularity):016x>.txt`，
    唯一 tmp 名（含 `pid` + 进程内原子序号）+ `rename`。**FNV-1a 在本 crate 手写一份**
    （`DefaultHasher` 跨 Rust 版本不保证稳定）。仓里已有 4 份：`tools-web/src/store.rs:244`、
    `apps/coding-agent/src/debug_log.rs:1072`（`pub(crate)`）、`toolset.rs:561` / `prompt.rs:2077`（测试内）。
    `debug_log` 那份**不能复用** —— `adapters/*` 不依赖 `apps/*`。故第 5 份必须与它**逐位相同**
    （落盘名与 `command_fp` 要能互相索引同一输入），由 T5 的跨 crate 断言锚定。
  - `swiftc` 产物 = `<temp>/yushan-ocr/bin/vision-<fnv1a64(源码):016x>`；存在即用，缺则编译到
    唯一 tmp 名后 `rename`；首次编译失败**不换后端**，报 `Execution` 且文案含 `xcode-select --install`。
  - 可测逻辑（路径推导 / 哈希命名 / 「缺则重铺」判定）做成**纯函数**；真编译只留 `#[ignore]` e2e。
  - 时间：内层用 `search::DEADLINE`（60s），**不实现 `Tool::timeout()`**（本单元不涉及 Tool impl，
    但 `engine` 的对外签名不要替调用方兜超时）。
- **验收**：`./scripts/cargo-build.sh check --all-targets` **全量绿**（`exec.rs` 的可见性改动会让
  `SearchBackends` 一侧也被重编，必须确认没连带破坏）；`grep -n "fn find_in_path" exec.rs` 只剩
  一处且为 `pub(crate) fn`。
- **review**：`deep`（新建模块 + 跨文件可见性改动 + 外部进程）

### T3 —— 锚定探测 / 哈希 / 候选链 / 原子写

- **type**：`test`
- **依赖**：U3
- **目标**：让 `engine.rs` 的每个「纯函数判定」都有断言，且断言在注入 bug 时**真的变红**。
- **涉及文件**：`/Users/zs/Develop/YuShan/adapters/tools-basic/src/ocr/engine.rs`（`mod tests`）
- **验收**：`./scripts/par-test.sh -p ys-tools-basic` 全绿；`cargo test -p ys-tools-basic --lib ocr::engine`
  全绿。具体断言：
  - `detect_from(dir)` 指向只含假 `tesseract` 的目录 ⇒ 链 == `[Tesseract]`；只含假 `swift` ⇒
    macOS 下链首为 `Vision`；两者皆无 ⇒ 链空且错误文案同时含两平台安装命令（断言
    `xcode-select --install` 与 tesseract 安装命令**都在**）。
  - `detect_from` **不 fork**：假二进制是一个「被执行就写标记文件」的脚本 ⇒ 断言标记文件不存在。
  - 哈希命名：同图同参两次 ⇒ 同一路径（幂等）；只改 `lang` ⇒ Tesseract 下路径变、**Vision 下不变**
    （§2.3 的承重断言）。
  - 原子写：写完的文件长度 == 全量字节数；目录里不留 `*.tmp` 残留。
  - `swiftc` 命中判定：二进制名 = 源码哈希，改一个字节的源码 ⇒ 名字变。
- **变异点（哪条会红）**：
  1. `detect_from` 里改成 spawn 一次 `--version` ⇒ 「不 fork」用例红（标记文件出现）。
  2. 哈希去掉 `lang` ⇒ 「改 lang ⇒ 路径变」用例红。
  3. Vision 分支保留 `lang` ⇒ 「Vision 下不改路径」用例红。
  4. 落盘先 `rename` 再补齐（写成半文件）⇒ 长度断言红。
  5. 候选链漏填 `Vision` 变体 ⇒ `match` 漏臂**编译不过**（在任务说明里写清「本变异点的红 = 编译失败」）。
- **review**：`shallow`

---

## W2

### U4 —— `ocr/mod.rs` 扩写：`impl Tool for OcrTool` + 五步流水线

- **type**：`impl`
- **目标**：把 design §1 的 3 字段 schema 与 §关键数据流 的 ①②③④⑤ 五步落成一个 `Tool` 实现，
  包括 notice 拼装、空结果三分、8 KiB / 50 KiB 用量控制与落盘路径的「临时性」自述。
- **涉及文件**：`/Users/zs/Develop/YuShan/adapters/tools-basic/src/ocr/mod.rs`（**扩写**；保持
  `pub mod tsv;` / `pub mod engine;` 两行不动）
- **依赖**：U3（`engine` 的探测 / argv / 候选链 / `spill` 就是 `mod.rs` 的输入；`mod.rs` 不得自带
  任何后端细节）
- **要点**：
  - `spec()`：3 字段（`path` 必填 / `lang` 默认 `chi_sim+eng` 且描述写明「Vision 下被忽略」/
    `word_boxes` 默认 `false` 且描述写明「Vision 下退化为行框」）。`--psm` / `--oem` / `dpi` **不暴露**。
  - 校验顺序照 design §关键数据流 ①：扩展名白名单 → `lang` 字符集 `[A-Za-z0-9_+-]{1,64}` →
    存在/是文件/≤20 MB → header 读出的 `w*h` ≤ 40 MP（只读头，不解码）。失败一律 `InvalidInput`（早失败）。
  - **不实现 `Tool::timeout()`**，并写一句注释指回 design §3.1（防止后人「顺手加严」）。
  - `is_concurrency_safe() == true`，spec 旁注明理由（只读输入 + 内容哈希幂等落盘 + 原子写，
    与 `bash_bg` 的 spawn 有副作用不同）。
  - 空结果三分（**不可合并**）：`lines==0 && filtered==0` ⇒ `NoTextDetected`（`is_error=false`）；
    `lines==0 && filtered>0` ⇒ `NoTextDetected` + 「N 行因宽度<6 被滤，可用 `word_boxes=true` 复取」；
    stderr 含 `Failed loading language` ⇒ **成功结果** + `degraded=lang-missing` + 一行安装提示。
    语言包缺失**不缓存到进程状态**（每次调用重复同一句 notice 就是正确语义）。
  - 用量控制：渲染后 < 8 KiB 且非 `word_boxes` ⇒ 内联（`truncate::head` + `head_lines`，文案在
    `mod.rs` 拼）；否则 ⇒ **先写全量文件**再截断回显（头 2000 行 / ≤ 50 KiB）+ 续读提示；
    `word_boxes=true` **恒落盘**。落盘路径必附「临时文件，可能已被系统清理；需要保留请先 `read` 或 `cp`」。
  - 失败分层照 design §3.3：候选全失败 ⇒ `Execution` 且**拼接每个候选的失败原因**；内层 deadline
    到点 ⇒ `Timeout`，文案区分「编译超时」与「OCR 超时」。
- **验收**：`./scripts/cargo-build.sh check --all-targets` **全量绿**。⚠️ 本单元只让 `OcrTool`
  **存在**，不注册进工具表；`EXPECTED_ORDER` 与 4 处 `len()` 仍是 9，因此 `-p ys-tools-basic` 外
  的装配用例**必须仍然全绿**（若变红说明误改了装配面 —— W2 的文件集里没有 `toolset.rs`）。
- **review**：`deep`（对外契约 + 流水线 + 字节边界）

### T4 —— 流水线断言：校验矩阵 / 空结果三分 / 8 KiB 边界 / 落盘全量

- **type**：`test`
- **依赖**：U4
- **涉及文件**：`/Users/zs/Develop/YuShan/adapters/tools-basic/src/ocr/mod.rs`（`mod tests`）
- **验收**：`./scripts/par-test.sh -p ys-tools-basic` 全绿；`cargo test -p ys-tools-basic --lib ocr`
  全绿。假 `tesseract` / 假 `swift` 走 `test_support::fake_bin`（`lib.rs:262` 起）⇒ **开发机不装任何
  引擎也能跑全部用例**。具体断言：
  - 校验矩阵：错误扩展名 / 非法 `lang` 字符集 / 不存在 / 目录 / >20 MB / `w*h > 40 MP` ⇒ 全 `InvalidInput`，
    且**不产生任何子进程**（假二进制标记文件不存在）。
  - 空结果三分各一条用例（含「全滤」那条要断言 notice 里出现 `word_boxes`）。
  - `lang` 在 Vision 下不入哈希（与 T3 同一断言在流水线层复验）。
  - 8 KiB 两侧各一条：`< 8 KiB` ⇒ 结果里没有落盘路径；`> 8 KiB` ⇒ 有路径，且**文件字节数 == 全量**
    （断言「回显被截断」而「文件未截断」）。
  - `> 50 KiB` ⇒ 回显 ≤ 50 KiB / ≤ 2000 行，文件仍是全量。
  - `word_boxes=true` 且结果很小 ⇒ **仍然落盘**。
  - `Tool::timeout()` 断言 `is_none()`（承重）。
- **变异点（哪条会红）**：
  1. 落盘改成「先截断再写」⇒ 「文件是全量」用例红。
  2. 删掉 `filtered=` 或把「全滤」也报成 `lines==0 && filtered==0` ⇒ 空结果三分用例红。
  3. `word_boxes=true` 走内联分支 ⇒ 「恒落盘」用例红。
  4. `Tool::timeout()` 返回 `Some(60s)` ⇒ `timeout().is_none()` 红。
  5. 校验顺序改成先 spawn 后校验 ⇒ 「不产生子进程」用例红。
- **review**：`deep`
- **⚠️ 文件集边界**：若 `test_support::fake_bin` 需要新增能力（例如注入「假 `swift` 首次编译失败」），
  `lib.rs` **不在 W2 的文件集里** ⇒ 不得顺手改。处置：先用现有 `fake_bin` 覆盖；确实不够时把该用例
  降级为 `#[ignore]` e2e 并在本单元留下 TODO，**或**把 `lib.rs` 的扩展并进 W0 重开一个小单元（需显式批准）。

---

## W3

### U5 —— 装配：注册 `ocr` + `EXPECTED_ORDER` + 4 处 `len()` + 2 个指纹锚

- **type**：`impl`
- **目标**：把 `OcrTool` 接进 `base_tools` **段内**（不落入追加段），并把整张表的所有元数/顺序/
  指纹断言一次改齐。
- **涉及文件**：
  - `/Users/zs/Develop/YuShan/apps/coding-agent/src/toolset.rs`
    - `build_tools` 的 `vec!` 里追加 `Box::new(OcrTool::new(...))`，位置在 `LsTool` 之后、
      `WebSearchTool` 之前（保持「带网络的两个工具排在最后」这条不变量）
    - `EXPECTED_ORDER`（`:40-50`）9 元 → 10 元，同序插入 `"ocr"`
    - 4 处 `assert_eq!(…, 9)`：`:228` / `:318` / `:495` / `:630` → `10`
    - `fp_tools` 锚（`:635`）与 `fp_parent` 锚（`:677`）重算 —— design 写的 `~:700` / `~:715` 是估值
    - 文件头「顺序即语义」的 `read, write, …` 文本块同步加 `ocr`
  - `/Users/zs/Develop/YuShan/apps/coding-agent/src/debug_log.rs`
    - `is_command_tool`（`:1084`）加 `"ocr"`（`matches!(…, "bash" | "bash_bg" | "ocr")`）
    - `command_fingerprint`（`:1092`）的取值键对 `ocr` 用 `fnv1a64(path_bytes ‖ lang ‖ granularity)`
      —— **与 `engine::spill` 的落盘名同一哈希**（一个数字同时索引「重复输入」与「落盘产物」）；
      `ocr` 是唯一没有 `command` 键的命令类工具 ⇒ 现有 `redacted_args.get("command")` 会直接
      `?` 成 `None`，必须为它单开取值分支
    - `summarize_tool_args`（`:1101`）加 `"ocr"` 臂：`path` / `lang` / `word_boxes` 三键
      （`path` 走既有敏感键规则；`word_boxes=false` 为默认值时不写，省字节）
- **依赖**：U4（要注册的 `OcrTool` 得先存在，否则 `toolset.rs` 编译不过）
- **验收**：`./scripts/cargo-build.sh check --all-targets` **全量绿**。
- **review**：`deep`（装配面是本次最容易漏的部分，共 8 项 —— design §5）

### T5 —— 装配面断言：顺序 / 元数 / 指纹 / explore 8 元 / 命令类指纹

- **type**：`test`
- **依赖**：U5
- **涉及文件**：`/Users/zs/Develop/YuShan/apps/coding-agent/src/toolset.rs`（tests mod）、
  `/Users/zs/Develop/YuShan/apps/coding-agent/src/debug_log.rs`（tests mod）
- **验收**：`./scripts/par-test.sh -p ys-coding-agent` 全绿。具体断言：
  - 父表 10 元、顺序 == `EXPECTED_ORDER`；`ocr` 位于 `ls` 与 `websearch` 之间。
  - 子表 == 父表 JSON 的**字节前缀**；父表 == 10 元 + 追加段（`bash_bg` / `subagent_async` /
    `subagent_send`）。
  - explore 子表 **8 元且含 `ocr`**、不含 `write` / `edit`。
  - `tool_snippet("ocr") != "Custom tool"`（P2 的 arm 真生效）。
  - `is_command_tool("ocr")` 为真 ⇒ `command_fingerprint("ocr", {path, lang, word_boxes})` 为 `Some`；
    且该值与 `engine` 侧落盘名里的哈希**在同一输入上相等**（跨 crate 的等价性锚，
    两份手写 FNV-1a 必须逐位相同）。
  - `summarize_tool_args("ocr", …)` 输出三键、`word_boxes=false` 时不写该键。
- **变异点（哪条会红）**：
  1. 把 `ocr` 写进**追加段**而不是 `base_tools` 段内 ⇒ 「子表是父表字节前缀」红。
  2. 某处 `len()` 改回 `9` ⇒ 对应用例红；`EXPECTED_ORDER` 少一项 ⇒ 顺序断言红。
  3. 指纹锚不重算（沿用旧值）⇒ 两条指纹用例红。
  4. `command_fingerprint` 对 `ocr` 返回 `None` ⇒ 「命令类工具必有指纹」红。
  5. `command_fingerprint` 对 `ocr` 用与落盘名**不同**的哈希输入（例如漏了 `granularity`）⇒
     跨 crate 等价性断言红。
  6. explore 表靠 `EXPLORE_DENY` 的补集推导但把 `ocr` 也加进 DENY ⇒ 「8 元且含 ocr」红。
- **review**：`shallow`

---

## W4

### D1 —— as-built 与契约文档收口

- **type**：`docs`
- **目标**：把「当前实现的实际形态」写进 `docs/design-final/`，并让 `docs/design.md` §12 的元数契约
  与代码一致；若 `docs/TODO.md` 里有 ocr 条目则删（完成即删条目）。
- **涉及文件**：
  - `/Users/zs/Develop/YuShan/docs/arch/ocr-tool/final.md`（**新建**）
  - `/Users/zs/Develop/YuShan/docs/design.md` §12（ocr 相关条目；当前工作区已有 P2 写入的前瞻句，见下「待确认」）
  - `/Users/zs/Develop/YuShan/docs/TODO.md`（条目存在才删）
- **依赖**：U5 + T5（文档必须对着已变绿的代码写，不能对着计划写）
- **要点**（design-final 至少覆盖）：
  - 实现与 design 的**分歧点**：`ocr/mod.rs` 的实际流水线步序、`engine` 的最终对外签名、
    两份手写 FNV-1a 的等价性如何被断言。
  - 变异测试清单（design §8 的 6 条）哪几条已落地、分别由哪个用例承载。
  - `#[ignore]` e2e 的覆盖边界（mac 真 `swiftc` + 真 Vision；Linux 真 tesseract）与本机实测结果。
  - `docs/design.md` §12：P2 已把「ocr 落地后 11 / 13 / 9」写进 Coding Agent 那行（**是预期不是事实**）。
    本单元要做的是把它**改成实际值**（子表 10 / 父表 13、explore 8），并确认 explore 那一行的
    「explore 子表 8 元」已由 P2 完成；同时把「ocr 进 explore」保持为**决策**叙述而非副作用
    （配 `EXPLORE_DENY` 的注释约定）。
- **验收**：`./scripts/cargo-build.sh check --all-targets` 全量绿（文档改动不应动代码，绿是回归确认）；
  `./scripts/par-test.sh` 全绿；`grep -n "ocr" docs/design.md` 命中 §12 的 ocr 条目。
- **review**：`deep`（对外文档契约）
- **待确认（本单元唯一的取舍）**：P2 已写入的是**前瞻句**（「ocr 工具落地时元数同步上移（子表 11 / 父表 13 /
  explore 9）」）—— 注意它写的 **11** 是「9 + `bash_bg` + `ocr`」吗？实际应为 **10**（基础 9 + `ocr`，
  且 `bash_bg` 按当前实现属子表末位，详见 `docs/design.md` §12 后台命令执行那一行）。⇒ **D1 必须拿代码
  实测的元数重算这串数字，不要沿用 P2 的前瞻值**。同一位置只写一次，不要产生两份措辞不同的契约描述。

---

## 依赖图

```text
W0: P1 (tsv.rs 纯函数 + 列序契约)
     │
     ├──▶ W1: [U3 → T3]  engine.rs + vision.swift + exec.rs(find_in_path pub(crate))
     │            │
     │            ▼
     ├──▶ W2: [U4 → T4]  mod.rs 扩写（OcrTool + 流水线）
     │            │
     │            ▼
     └──▶ W3: [U5 → T5]  toolset.rs 注册/元数/指纹 + debug_log.rs 可观测性
                  │
                  ▼
              W4: D1   design-final + docs/design.md §12 + TODO.md
```

（P2 与 W1 无依赖关系，可与 W1 并行；它不进任何 `impl → test` 串行对，故不影响上图。）

## 串行理由

- **W2 必须在 W1 之后**：`engine.rs` 的对外 API 就是 `mod.rs` 的**输入** —— 候选链怎么给、
  `spill` 返回什么（路径 / 字节数 / 是否全量）、`Kind` 有哪些变体，全部由 U3 定型。反过来做会让
  `mod.rs` 先按想象中的 API 写一遍，再由 U3 适配，等于把同一份契约写两遍（两份真值）。
  另外 `mod.rs` 在 W1 里已经要加一行 `pub mod engine;`，两个单元改同一文件 ⇒ 天然不能并行。
- **W3 必须在 W2 之后**：`toolset.rs` 要注册的是 `OcrTool`，它在 U4 结束前不存在；提前注册会让
  `apps/coding-agent` 在整个 W2 期间编译不过，违反「每单元 `check --all-targets` 全量绿」。
- **W4 必须在 W3 之后**：`design-final` 写的是「实现的**实际**形态」与「哪条变异测试真的会红」，
  只有 T5 绿了才有这两个事实可写。

## 已知的文件集风险（执行时注意）

1. **`adapters/tools-basic/src/lib.rs`** 出现在 P1（W0），而 T4 可能需要它（`test_support::fake_bin`）。
   不同波次，无并行冲突，但 W2 的**文件集不含它** ⇒ 见 T4 的「文件集边界」处置。
2. **`docs/design.md` §12** 同时出现在 P2（W0）与 D1（W4）—— 不同波次、无并行冲突；风险是**重复撰写**
   导致两份措辞不同的契约，见 D1 的「待确认」。
3. **`ocr/mod.rs`** 出现在 P1（W0）、U3（W1，仅一行 `pub mod engine;`）、U4（W2，扩写）——
   全部串行，无并行冲突。U3 只能加那一行，否则 U3/T3 与 U4/T4 的 review 边界会糊掉。
