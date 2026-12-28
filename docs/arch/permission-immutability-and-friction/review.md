# 权限配置不可变与 harness 摩擦 — 架构质量分析报告

## 分析范围

- 对象：`docs/arch/permission-immutability-and-friction/design.md`（429 行）+ `docs/principles.md` P1
- 维度：全量，**安全为重点**（可行性 / 可维护性 / 可理解性 / 简洁性 / 性能与可靠性）
- 来源：`design.md`、`context.md`、`docs/principles.md`、`docs/design-final/sandbox.md`，以及直接读代码与本地实测

## 结论先说

**设计对 P1 三条冲突的修法是对的**（树进仓 ⇒ 写根覆盖 ⇒ `for_workspace` / `git_dirs_outside` 一起消失，
路径推导接住「树里启动」），**但它把「写根 = 仓库根」当成了安全边界，而现实里这个边界比它以为的松得多**。
按 P1 自己的处置条款（「发现绕过即为必须修复的安全问题，不得降级为待办」），
下面三条 P0 必须在实现前把处置方案写进设计，不能留给后续。

## 各维度判断

| 维度 | 判断 | 关键发现 |
|------|------|----------|
| 1.1 技术可实现性 | 🟢 | 三处修法都有本仓先例；`git worktree` 仓内建树、`info/exclude` 忽略、`remove` 连目录删均已实测 |
| 1.2 依赖成熟度 | 🟢 | 无新依赖；只用 `git` 与 `std::fs` |
| 2.1 模块边界 | 🟢 | 接缝仍在 `ys_tool::WorktreeResolver`；落点算式只在 `ys-agent` 一处改 |
| 2.2 接口稳定性 | 🟡 | `worktree` 入参语义变更（「换写根」→「只换 cwd」）、`/cd` 语义变更、`WorktreeResolver::resolve` 返回值不变但**未定义「返回的路径必须落在写根内」** |
| 2.3 错误处理 | 🟡 | 失败分支基本写全；**但「树名 → 路径」这条链上的越界（符号链接 / 走位）没有任何校验** |
| 2.4 并发安全 | 🟢 | `probe_cache` 键改对了；`git worktree` 的并发用不加锁、交 git 自己的锁（用户定，接受） |
| 2.5 资源管理 | 🟡 | 每树独立 `target/`（实测 5.8G + 4.4G）只能靠 `remove` 释放；`remove` 的兜底删目录**会吃符号链接** |
| 3.1 概念一致性 | 🟡 | P1 说「权限配置」含「读边界」，但**工具层根本没有读边界**（见 P0-3），概念与实现脱节 |
| 3.2 上手成本 | 🟢 | §1 三个产物样例 + §3 数据流够清楚 |
| 4. 简洁性 / 反过度设计 | 🟢 | 净删除多于新增；三条候选里抽 `PermissionConfig`、共享 `CARGO_TARGET_DIR` 已按证据否决 |
| 5.1 性能模型 | 🟢 | 沙箱从「每树调用一次」降到「每会话一次」；扫描重复已列 |
| 5.2 故障模式 | 🟡 | 旧树（`~/.yushan/worktrees`，实测 10G）不迁移只提示；「树被删了但 branch 还在」有 `recreate_on_branch` 接住 |
| 5.3 可观测性 | 🟢 | 拒绝文案带实际写根；`--json` 事件面不变 |

## 风险排序

| # | 风险 | 影响 | 可能性 | 优先级 | 建议 |
|---|------|------|--------|--------|------|
| 1 | **`write`/`edit` 完全绕过沙箱**：直接 `tokio::fs::write`，路径校验只有「可省略的提示」，默认审批器是 `AutoApprove` | 模型可写 `~/.zshrc`、`~/.ssh/authorized_keys` —— 沙箱的全部意义被架空 | 高（已存在，现在就能做） | **P0** | 见下「改法」 || 2 | **宿主进程的 `git` 读 `.git/config` 与 hooks**：写根含 `.git` ⇒ 模型能写 `core.fsmonitor` / `.git/hooks/*`，而 `git worktree add/remove` 在**沙箱外**跑 | 沙箱外代码执行（已实测 `core.fsmonitor` 触发：`PWNED`） | 中（需要模型主动设 config） | **P0** | 宿主 git 调用加 `-c core.fsmonitor=false -c core.hooksPath=/dev/null`，并考虑把 `.git` 挪出写根 |
| 3 | **落点用符号链接逃出仓库**：`.yushan/worktree` 若被人或模型换成指向 `/` 的软链，`path_for` 拼出的落点在仓库外，而 `git worktree add` 在沙箱外跑 | 在写根外建目录、建分支（已实测：树被建到 `/tmp/symwt/outside/pr-3`） | 中 | **P0** | `path_for` 之后加一道「`canonicalize` 后的落点必须仍在仓内」，并在建树前 `symlink_metadata` 拒软链 |
| 4 | **`remove` 兜底 `remove_dir_all`**：路径中间分量若是软链，会删到仓外（已实测：删掉了 `/tmp/interm/outside/victim`） | 删掉写根外的东西 | 低（同上，需软链） | P1 | 用第 3 条的同一道校验；`.git/info/exclude` 也用它 |
| 5 | **`.git/info/exclude` 若是软链**：`ensure_excluded` 追加一行会写到仓外（已实测：改掉了 `/tmp/symexc/target.txt`） | 写根外被追加内容 | 低 | P1 | 追加前 `symlink_metadata` 判软链，是则拒并提示 |
| 6 | 设计 §3.6 说「`/agent` 换角色不重造沙箱、保持原样」 | 现在不成立的那半句会误导实现 | — | P2 | 设计里那句「✓ 保持原样」要改成「键去掉 workspace 后才成立」 |
| 7 | `build_config` 的路径推导只认 `.yushan/worktree/<名>` 一种形状 | 树建在别处时 `git commit` 被拒 | 中 | P2 | 已列为风险（§6），保留；但推导要**同时**接受「落点在仓内但形状不同」的退化（不补写根，只提示） |

## 改进建议

### 易修复（低风险快速改进）

- **设计里给 `path_for` 补一条不变量**：落点 `canonicalize` 后必须仍在 `<仓库根>` 内；不符就报错，
  不建树、不删树。这条同时盖住 P0-3 与 P1-4。
- **`ensure_excluded` 追加前判软链**（P1-5），一行代码。
- **宿主 `git` 调用加 `-c core.fsmonitor=false -c core.hooksPath=/dev/null`**
  （`worktree.rs:425` 的 `git()` 是唯一入口，改一处即可）。
- **§3.6 那句「✓ 保持原样」改成「键去掉 workspace 后才成立」**。

### 需讨论（需要团队决策）

- **文件类工具要不要进沙箱**（P0-1）—— **已定（用户）：所有工具都收权限管控**。
  这条已在 `docs/TODO.md:21` 挂了账（①「内置文件工具不做路径边界检查」，`write.rs:44`、`read.rs:84`、
  `edit.rs:919`、`ls.rs:54`、`grep.rs:129`、`find.rs:76` 全是 `workspace.join(path)`），
  而 P1 说「发现绕过不得降级为待办」⇒ 以 P1 为准，**并入本需求**。
  **实现形式后来改了**：不是进程内判据，而是**搬进子进程**（`ys-agent __fsop` +
  `ys_seabox::Sandbox::from_config`）。见设计 D8 / D9 与 [`ADR-0102`](../adr/0102-all-tools-via-sandboxed-subprocess.md)。
- **各平台不抹平语义**（**已定（用户）：不要强制 mac / linux / windows 的权限策略一致**）。
  最终形态比这更干净：**权限全部交给内核判**（D9）——Linux 自己就是规则并集、macOS 自己就是后写赢 + 凭据拒，
  代码里不再写第二套判据（那才是会分叉的东西）。
- **`.git` 要不要留在写根里**（P0-2）—— **已定（设计 D10）：留在写根里，但宿主不把它当指令**。
  模型本来就要在树里 `git add` / `git commit`（要写 `.git`），挪出去等于封死正常使用；
  改用：宿主 git 加 `-c core.fsmonitor=false -c core.hooksPath=/dev/null`，并校验落点/exclude 不穿软链。
- **沙箱要不要套在 `ys-agent` 自己身上**（**已实测否决**）：macOS 外层已有沙箱时再套一层 `sandbox-exec` 报
  `Operation not permitted`；Linux `landlock_restrict_self` 只约束**调用线程**且不可撤 ⇒ `/sandbox on|off` 做不了。
  所以采用「harness 自身不在沙箱内、所有对外动作走子进程」（D11）。
- **并发**：两棵树的 `git worktree add/remove` 在宿主进程并发跑没有锁 —— **已定（用户）：先不加锁**。
  交给 git 自己的 `.git/worktrees/<名>/locked` 与 index 锁；模型侧调用本就是串行的。
  本项按「接受」归档，不当缺口计。

### 架构级（影响面大，需要跨 phase 规划）

- **「权限配置」这个词现在同时指两件事**：OS 沙箱的写根/网络/凭据清单，与工具层认为「能碰什么」。
  这次设计只改了前者（而且是往「更宽」改：写根 = 整个仓库根）。
  建议把 P1 的「权限配置」拆成两个词（「沙箱配置」与「工具可达范围」），否则下一份设计还会踩同一个坑。

### 可删除 / 可简化项（按收益排序）

| 机制 | 删除依据 | 删除风险 | 建议 |
|------|----------|----------|------|
| `Exec::for_workspace` | 树进仓后无消费者；且它是 P1 冲突本体 | 低（有编译期兜底） | 删（设计已定） |
| `git_dirs_outside` / `worktree_gitdir` / `common_dir` | 读可写文件派生权限 = 绕过；作用已被路径推导取代 | 低 | 删（设计已定） |
| `WorktreePrep::Ready.exec` / `sandbox_lost` / 「未能重建沙箱」注记 | 随 `for_workspace` 一起消失 | 低 | 删（设计已定） |
| `ProbeKey` 里的 `workspace` | 它让 `/cd` 必定 cache miss，与 P1 冲突 | 中（`Probe.worktrees` 要同步改成按写根派生） | 改（设计已定） |
| `[paths].worktrees` 键 | 树进仓后无人用 | 中（配置兼容） | 保留键、标废弃（设计已定 Q14） |
| `worktrees_dir()` 的 HOME 兜底整套（`WORKTREES_ROOT` 全局槽 + `repo_components`） | 树进仓后落点只由仓库根算 | **中**（若要恢复仓外树就没了） | 设计只说了「保留键」，**没说这三十行怎么办** —— 要么删、要么保留但标死后备，需在 §9 写明 |

## 总体评价

方案骨架正确：把树搬进仓库这一步同时消掉三条 P1 冲突，是本需求最值钱的判断；
`for_workspace` 的删除、路径推导代替读 `.git`、`ProbeKey` 去掉 workspace 这几条都经得起验证。

**但它把「写根 = 仓库根」当成了安全边界的全部，而这个边界本身有三处漏**：

1. **边界之外还有一层：宿主进程替模型干的事**。`write`/`edit`/`read`/`ls` 不经沙箱（直接 `tokio::fs`）、
   默认审批器是 `AutoApprove` —— 模型现在就能写 `~/.zshrc`。**这条已在 `docs/TODO.md:21` 挂了账**，
   但 P1 说「不得降级为待办」⇒ 两份文档矛盾，**已按 P1 定：收进本需求**（D8）。
2. **`.git` 在写根里，而宿主 `git` 在沙箱外跑，还读模型可写的配置**。我实测：往 `.git/config`
   写 `core.fsmonitor` 后，宿主一次 `git worktree add` 就在仓外落了 `PWNED`（沙箱外执行）。
   —— 这一条**没人提过**（`TODO.md` 六项里没有），是本次设计（树进仓 ⇒ `.git` 在写根内）**放大**的风险。
3. **落点与 exclude 文件的符号链接无校验**（实测：`.yushan/worktree` 换成指向 `/tmp/x` 的软链后，
   `git worktree add` 把树建到 `/tmp/x/pr-3`；`remove_dir_all` 与追加 `info/exclude` 同样吃软链）。
   设计里只有「不读 `.git` 指针」这一防，但**软链不在那条防的覆盖范围**。

按 P1 自己的条款（「发现绕过即为必须修复」），三条都已定案并写进 `design.md`：
- 第 1 条 → **D8**（文件类工具搬进子进程：`ys-agent __fsop`）+ **D9**（权限由内核按启动期策略裁决）
- 第 2 条 → **D10**（宿主 git 加 `-c core.fsmonitor=false -c core.hooksPath=/dev/null`）
- 第 3 条 → **D10**（落点与 exclude 的软链校验，M14）

另定两条（本轮新增）：**D11**（harness 自身不在沙箱内；策略文件不进写根）、
**D12**（`ys-seabox` 二进制随 `ys-agent` 一起装；运行时走库）。

下一步：进 `sequential-workflow` 实现（本 skill 的复核意见已全部消化）。
