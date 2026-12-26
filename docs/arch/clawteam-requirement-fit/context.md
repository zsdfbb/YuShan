# ClawTeam 需求对 YuShan 的可支持性 — 架构上下文

## 概述

逐项核对参考图解（`/home/zs/桌面/data/sandbox-explainer-yushan-vs-clawteam-f4950518.html`）里 ClawTeam 的 7 类能力，判断 YuShan 现有机制能否支持、以及要补什么；另外两张是本次对照新查出的缺口（第 8/9 行）。承接 [`enterprise-collab-security/context.md`](../enterprise-collab-security/context.md) 的「机制 vs 策略」分离，与 [ADR-0096](../adr/0096-security-as-optional-component.md) 的新定位。

## 逐项判定（结论先行）

| # | ClawTeam 需求 | 结论 | 依据（代码） |
|---|---|---|---|
| 1 | **Windows（免管理员 AppContainer、盘符映射、命名管道中转）** | ❌ **不支持**，需新后端 | `crates/ys-seabox/src/lib.rs:196` 非 Linux/macOS 直接 `bail!`；`adapters/tools-basic/src/launch.rs:698` 的 `build_config` 同判 |
| 2 | **整盘默认拒读、白名单放回** | ✅ **机制已有**，改策略即可 | macOS：`MacReadMode::Only`（`crates/ys-seabox/src/macos/config.rs:464`，`with_mac_read`）；Linux：Landlock 本就是 grant-only 白名单，agent 侧现状是 `/:ro` 全盘读（`launch.rs:646-649`），去掉它只留工作区 + 必要只读目录即可 |
| 3 | **按域名控网（出口代理三档）** | ⚠️ **部分**（仅 macOS 端口档） | macOS `NetAccess::{Deny, Loopback, Ports}`（`sbpl.rs:380-412`）；Linux 只有全断（`unshare-net`）或放通。**按域名**需新增代理进程机制 |
| 4 | **内置文件工具收进边界（防软链绕过）** | ✅ **策略层可做**（现有 `allow` 过滤） | `apps/ys-agent/src/toolset.rs:271` 的按名 retain 就是「只给一组工具」；但 `write` / `read` / `edit` 自身**无越界校验**：`workspace.join(path)` 遇到绝对路径会直接逃逸（`write.rs:44`、`read.rs:84`、`edit.rs:919`） |
| 5 | **改前零拷贝快照（APFS/副本）** | ❌ **无**，需新机制 | `ys-seabox` / `apps/ys-agent` 无快照、回滚相关代码（grep 仅命中后台任务 `snapshot()`，同名不同物） |
| 6 | **Fail-Closed 开机自检（不过就锁死）** | ❌ **现在是降级直通** | `launch.rs` 的 `unavailable_hint` 是 hint + 裸跑；无自检阈值、无「禁止运行程序」状态。见 `docs/design-final/sandbox.md`「探测与降级」 |
| 7 | **`.git` / `.claude` 只读（防埋钩子）** | ⚠️ **仅 macOS 可做**；Linux 做不了 carve-out | macOS：`with_mac_no_git_write` → SBPL `require-all` + `require-not subpath`（`sbpl.rs:254-290`，**一条规则内**嵌套，避免后写赢覆盖）。Linux：Landlock grant-only、**没有 deny 规则**，无法在已授 `{ws}:rw` 的子树里排除 `.git`（`linux/landlock.rs:141-195`） |
| 8 | **凭据目录不可读（新增）** | ❌ **仅 macOS 有**；Linux 无 | `CREDENTIAL_PATHS` / `credential_paths` 只在 macOS 生效（Linux 侧 grep 零命中）；Linux 的 `/:ro` 全覆盖 ⇒ `~/.ssh` 可读。**同上一条同根**：Landlock 无法在 `/:ro` 里排除路径，只能拆白名单或明写做不到 |
| 9 | **内核级资源上限（新增）** | ❌ **无** | `ys-seabox` 无 CPU / 内存 / 进程数 / 磁盘配额，只有超时与进程组杀（`config.rs:359` `with_timeout`） |

**另有两处不在「能力」而是在「是否真套上」**：`ocr` 固定走 `Exec::unsandboxed()`（`adapters/tools-basic/src/ocr/mod.rs:264`）；`write` / `read` / `edit` / `ls` / `grep` / `find` / `view_image` 走**进程内**、不进 `ys-seabox`，且无路径越界校验（第 4 行）。

**另有一项 YuShan 领先**：被拒归因回喂 `classify_output`（`crates/ys-seabox/src/lib.rs:881`）→ `sandbox denied: …`，ClawTeam 侧按图解自述未做。

## 现有架构（相关落点）

### 模块边界

- **机制层**：`ys-seabox`（Linux Landlock/seccomp/namespaces、macOS Seatbelt）→ `launch.rs` 的 `Exec` / `SandboxPolicy` → `bash` / `bash_bg` / `grep` / `find`。
- **策略层**：`config.toml` 的 `sandbox` / `sandbox_credential_paths`；角色 frontmatter `tools` / `sandbox="ro"`；`apps/weixin-channel` 的 `--allow-list` / `--allow-shell`；`ApprovalHandler` 实现；CLI `--no-sandbox`。
- **装配层**：`toolset.rs` 的 `allow` retain 是「把某些工具收起」的现成机制（`toolset.rs:113-121,271`）。

### 核心抽象

| 抽象 | 位置 | 与 ClawTeam 需求的关系 |
|---|---|---|
| `SandboxConfig` | `crates/ys-seabox/src/config.rs` | 已有 `with_mac_read` / `with_mac_net` / `with_mac_no_git_write` / `with_mac_credential_paths` / `with_seccomp_deny_nr` / `with_unshare_*` ⇒ 需求 2/3/7（macOS 侧）已具备构造面 |
| `MacReadMode::{All, Only}` | `crates/ys-seabox/src/macos/config.rs:118` | 需求 2 的开关 |
| `NetAccess::{Deny, Loopback, Ports, All}` | 同上 `:220` | 需求 3 的粒度上限（端口号，**非域名**） |
| `SandboxPolicy::{WorkspaceRw, WorkspaceRo, off}` | `launch.rs` | 当前只有一维三档，装不下 ClawTeam 的「严格档」 |
| `ApprovalHandler` | `crates/ys-tool/src/approval.rs` | 调用前决策门（只拿 `(tool_name, args)`，无来源/通道上下文） |
| `allow: Option<&[String]>` | `apps/ys-agent/src/toolset.rs:115` | 需求 4 的落点（可先「收起」内置文件工具） |

### 关键数据流

`config`/flag → `Exec::detect_with_credentials` → `build_config`（Linux 四锚 / macOS 预设 + 写根 + `NetAccess::All`）→ seabox spawn → 内核拒绝 → `classify_output` → 文案。

## 约束

- **技术**：
  - Windows 后端是**新平台实现**（AppContainer / 盘符映射 / 命名管道中转均无对应代码）；`ys-seabox` 是独立可发布 crate，新增平台与公开面变更须单独评估并记 CHANGELOG。
  - **Landlock 没有 deny 规则**（grant-only）⇒「工作区可写但 `.git` 只读」在 Linux 上无法用现有机制表达；只能靠「把可写根切细」或接受做不到（需设计决策）。
  - `write` / `read` / `edit` 目前**无路径越界校验**，ClawTeam 的「收起内置工具」在 YuShan 侧等价于 `allow` 过滤（现状：`allow = None` 全给）。
  - 现有降级是 hint + 直通，改成 Fail-Closed 会改变默认体验，必须有配置开关且默认保持现行为（`docs/design-final/sandbox.md` 不变量）。
  - feature 关闭态逐字节不变、`fp_tools` / `fp_parent` 两锚不动、不跨动态库边界传 trait object 等硬约束继续有效。
- **性能**：按域名控网需常驻代理进程（新增长驻开销 + 启动依赖）；快照需要写入前 I/O（APFS clonefile 近零，Linux 无零拷贝等价需评估）；自检若为 40+ 项真跑会拉长启动。
- **演进**：`--no-default-features` 通道、`scripts/par-test.sh` 的 feature 矩阵继续成立；`ys-seabox` 独立发布节奏。
- **组织**：单人维护。**一次全做不现实**，必须按「现成机制 → 单点扩展 → 新机制」分批。

## 需求范围

### 范围内（本次只做判定与排序）

- 逐项给出「能/部分能/不能」及其代码依据。
- 给出分批建议（下面「分批可行路径」）。

### 范围外

- 本轮不改代码、不改 `ys-seabox` 公开面、不新增配置键。
- 不做 Windows 后端、出口代理、快照、自检的实现（均为独立设计单元）。

### 分批可行路径（建议顺序）

1. **只用现有机制（策略层，零新代码）**：需求 2（macOS `MacReadMode::Only` 经 `sandbox = "strict"` 之类策略键开启）、需求 4（`allow` 白名单收起 `write`/`edit`）、需求 7 的 macOS 侧（`with_mac_no_git_write`）。落点全在 `build_config` + 配置解析。
2. **单点小扩展**：需求 4 的根因（`write`/`read`/`edit` 的 `workspace.join` 允许绝对路径与 `..` 逃逸）→ 加路径归一/越界拒绝，属正确性而非新机制；需求 6 的「Fail-Closed 可选档」（探测失败 ⇒ 禁用执行类工具，而不是裸跑）。
3. **新机制（大工程，需独立 ADR）**：需求 1 Windows 后端、需求 3 按域名出口代理、需求 5 改前快照、需求 7 的 Linux `.git` carve-out（Landlock 做不到 ⇒ 要么换机制要么明说放弃）。

## 未澄清问题

- [ ] **目标平台**：企业协作档是否必须先支持 Windows？若不支持 Windows 是否仍可称为「支持 ClawTeam 需求」？**待用户确认**
- [ ] **Linux `.git` carve-out**：接受「Linux 做不到（只 macOS 支持）」并如实写进文档，还是改机制（如把可写范围从整棵工作区收成子目录）？**待用户确认**
- [ ] **按域名控网**：先只做 macOS `NetAccess` 的 `Deny`/`Ports` 两档，还是必须做到域名级（出口代理，大工程）？**待用户确认**
- [ ] **本轮落点**：只要这份可行性判定，还是要选第 1 批（仅策略层、零新代码）立刻做？**待用户确认**
- [ ] **Fail-Closed 默认**：企业档下「自检不过就禁止执行」是否可接受，还是保留 hint + 直通？**待用户确认**

## 后续建议

- 用 `arch-design` 做「策略统一来源 + 严格档位」的方案（承接 `enterprise-collab-security/context.md` 的 6 个未澄清问题）。
- 需求 4 的越界校验可先用 `prototype` 验证「拒绝对路径 / `..`」对既有 830+ 用例的影响。
- 第 8/9 行与第 4/6 行的「无快照 / 无资源上限 / Linux 无凭据拒绝」已同步记入 `docs/TODO.md`「沙箱与 OS 层隔离的缺口」一条。
- 参考：`docs/design-final/sandbox.md`、`docs/adr/0080-seabox-feature-isolation.md`、`docs/adr/0096-security-as-optional-component.md`、`docs/arch/sandbox-scenario-positioning/context.md`、`crates/ys-seabox/README.md`、`crates/ys-seabox/CONTEXT.md`。
