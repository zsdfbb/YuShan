# 期望的使用场景

> 性质：本文**只写 YuShan 拿来干什么活** —— 期望的使用场景，以及每个场景「够用」是什么样。
> 缺口与待办在 `docs/TODO.md`；逐需求的调研与设计在 `docs/arch/`。本文不重复它们。
>
> **定位：通用 agent harness**，不是只为 coding 做的工具。同一套运行时（模型调用、消息状态、
> 工具循环、事件流、可组合的安全组件）装配成不同场景的 agent；场景差异尽量落在 skill 与独立 app，
> 不进核心（见 `docs/principles.md` P2）。

---

## 1. 代码编写与仓库维护

**干什么**：接一个真实仓库的任务，改代码、跑测试、自己看失败、改到绿；接 issue 后改、测、提交、回写。

**够用的标准**：给定仓库与任务，agent 能独立跑到测试通过，人只看结果。

**靠什么**：`read` / `write` / `edit` / `bash` / `grep` / `find` / `ls` 工具 + `subagent` 派发与换模型
+ 项目级 skill；`git` / `gh` 走 `bash`；跨回合推进已落地（`docs/arch/cross-turn-advance/`）。

**缺口**：无结构性缺口。

## 2. 网页与前端制作

**干什么**：写页面，然后**自己看图验收**，改到满意。

**够用的标准**：截图能看（`view_image`），且改动后能再验一遍。

**靠什么**：`html-screenshot` skill（HTML / URL → PNG）+ `view_image`。

**缺口**：无。

## 3. 金融与投资分析

**干什么**：取数、算指标、出可复现的报告；看年报 / 季报 / 公告，做公司研究与组合分析。

**够用的标准**：一份含图表与结论的 HTML 报告，数据来源可复现、口径自洽。

**靠什么**：`bash` + `python3`（`akshare` / `pandas`）取数与计算，skill 承载研究骨架与口径纪律，
`html-screenshot` + `view_image` 验收图表。研究骨架见 `docs/arch/investment-research/`。

**缺口**：第一份真实报告还没跑通到底，ETF 数据源缺（`docs/arch/etf-display-tool/`）。
不为此新建工具 crate —— 取数由 `bash` 承担。

## 4. 安全

**干什么**：在**有边界**的前提下让 agent 代表用户跑命令、改文件；按场景收紧权限
（本地个人用默认档，企业协作档更严），越界由内核拒绝而不是靠模型自觉。

**够用的标准**：越界操作被内核或审批门挡下并归因回喂模型；权限配置在启动期定死、运行期不可变、不可绕过（`docs/principles.md` P1）。

**靠什么**：`ys-seabox`（Linux Landlock + seccomp / macOS Seatbelt / Windows AppContainer + Job Object）、
`ys-tool::ApprovalHandler` 审批链、组合层权限门；三平台都有后端。

**缺口**：见 `docs/TODO.md`（Linux 凭据拒绝、fail-closed 档、按端口控网、基于意图的动态授权、
Windows 档的已知缺口见 `docs/design-final/windows.md` §3.2）。

## 5. 逆向分析

**干什么**：对本地二进制、归档、运行时做**证据驱动**的分析：拿到可复核的证据与结论，而不是模型凭空描述。

**够用的标准**：每条结论能追到 evidence（工具结果、覆盖范围、局限），分析可重现。

**靠什么**：外部逆向能力（REA 一类工具）**经独立 app + 进程边界**与 `ys-agent` 协作，形状参照
`apps/ys-weixin-channel`；核心不做逆向工具，也不进核心工具表。
调研见 `docs/arch/rea-app/context.md`。

**缺口**：尚未定设计与 ADR。

---

## 接入形态

场景与入口无关：同一个 harness 可由 TUI、`-p`、`--json` 事件流、`apps/ys-weixin-channel`
（手机微信）、或自建的独立 app 承载。`--json` 是「给别的程序编排」的形态，
契约见 `docs/design-final/headless-worker-contract.md`。

入站（收到事件 → 起一个回合）由**仓外的桥项目**负责，本仓只保证被 spawn 后跑完一个回合；
微信 iLink 通道就是这样一个入口（`docs/arch/weixin-channel/context.md`）。

## 不追的场景

不做 IDE / notebook 类工具的宿主，不做多租户与业务级隔离（归上层项目），
不做自带全部功能的完整 agent 产品 —— 那些是组装者的事。

已裁过的能力，不重开：

- **通用 `http_request` 写侧工具**——`bash` + `curl` 已覆盖；同一份「多步鉴权 + 重试 + 分页」
  逻辑在 skill 里被抄第三遍时再说。
- **MCP 客户端**——`ToolPlugin` 已能当装配缝；已接的外部服务只有 1 个，不到「一次接 N 个」的回本点。
- **`tools-finance` crate**——取数由 `bash` + `python3` 承担。
- **逐工具的编译期 feature**——会把工具表顺序的唯一真值拆成矩阵，收益只是体积。
