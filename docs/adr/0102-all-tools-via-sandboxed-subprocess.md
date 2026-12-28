# 0102 — 所有工具经沙箱子进程；权限由内核按启动期策略裁决

## Status

accepted ｜ 设计：[`docs/arch/permission-immutability-and-friction/design.md`](../arch/permission-immutability-and-friction/design.md)
§1.4 / §2 / §3.7 ｜ 前一份：[`0101`](0101-permission-immutability-worktree-in-repo.md) ｜
最高原则：[`docs/principles.md`](../principles.md) P1

## 背景

P1 要「权限配置启动期定死、运行后不可变、**不可绕过**」。0101 把受管 worktree 搬进仓库后，
`for_workspace` / `git_dirs_outside` 两处运行期重算权限消掉了。但复核代码发现**还剩三类绕过**：

1. **文件类工具完全不经沙箱**。`read` / `write` / `edit` / `ls` / `view_image` 都是
   `workspace.join(path)` 后直接 `tokio::fs`（53 / 14 / 91 / 23 / 17 处），`ocr` 硬传
   `Exec::unsandboxed()`（`ocr/mod.rs:264`），默认审批器是 `AutoApprove`（`main.rs:1418`）
   ⇒ 模型现在就能写 `~/.zshrc`。这条在 `docs/TODO.md:21` 挂了账，但 P1 说「不得挂待办」。
2. **`.git` 在写根里，而宿主 `git` 在沙箱外跑**。实测：往 `.git/config` 写 `core.fsmonitor`，
   宿主一次 `git worktree add` 就把脚本在沙箱外执行了。
3. **落点与 `info/exclude` 的软链无校验**。实测：`.yushan/worktree` 换成指向 `/tmp/x` 的软链，
   `git worktree add` 把树建到了仓外；`remove_dir_all`、写 `info/exclude` 同样吃软链。

## 方案对比

| 方案 | 描述 | 优点 | 代价 |
|---|---|---|---|
| A | 进程内加一道判据，读同一份 `SandboxConfig` | 零开销 | 判据要跟着内核走：Linux 规则**并集**、macOS **后写赢**+凭据拒、`.git` carve-out、`MacReadMode::Only` 系统地板… 分叉即洞 |
| B | 把沙箱套在 `ys-agent` 自己身上 | 子进程自带继承，最彻底 | macOS 已实测**不能嵌套**（`sandbox_apply: Operation not permitted`）；Linux `landlock_restrict_self` 只约束**调用线程**且不可撤 ⇒ `/sandbox on\|off` 做不了 |
| **C** | **文件类工具搬进子进程**（`ys-agent __fsop`），权限由内核按启动期策略裁决 | 只有一份规则（内核）；平台差异天然保留；不从零造判据 | 每次调用多 2~7ms（实测 1.8ms 裸 / 6.6ms 带沙箱） |
| D | 把文件工具改成 shell 拼（`cat`/`sed`） | 不用新代码 | `read` 行区间/截断、`edit` BOM+行尾、`ls` 排序都得重写，又脆又难维护 |

## 决策

选择 **C**，配三条约束：

1. **`ys-agent` 加一个隐藏子命令 `__fsop`**：主进程把操作请求从 stdin 交给它，它在沙箱里
   （`ys_seabox::Sandbox::from_config(启动期策略)` + `spawn`）做那一次操作，结果写 stdout。
   代码与主进程同 crate，`read` / `edit` 那套处理逻辑直接复用。
   `__fsop` 必须在建 runtime、读 config、连模型**之前**早退（照 `Mode::Version`，`main.rs:3581`）。
2. **权限全由内核裁决，代码里不查权限**。子进程就是普通 fs 调用；被拒 = EPERM/EACCES。
   主进程也**不需要**知道策略长什么样 ⇒ 不再有「进程内判据」这套自研规则（撤销 0101 的 D8/D9 写法）。
3. **策略文件不进写根**：`~/.yushan/config.toml` 不在任何写根里 ⇒ 模型写它被内核拒；
   人敲的命令（`/login`、`/set-web-search`）由 harness 自己写，不受沙箱。
   harness 自身不套沙箱（方案 B 已被否），它自己的写是记账不是模型能触发的事。

配套两条（同属本轮）：
- **宿主 `git` 不把仓内配置当指令**：加 `-c core.fsmonitor=false -c core.hooksPath=/dev/null`；
  `path_for` 后校验落点仍在仓内且路径无软链分量；`ensure_excluded` 判 `info/exclude` 非软链。
- **`ys-seabox` 二进制随 `ys-agent` 一起装**（`scripts/install.sh:72`/`:396` 改目标表），
  给其他服务用；`ys-agent` 运行时走库、不 fork 它。

## 后果

- **好**：模型能触发的一切都在沙箱里（`bash` / `bash_bg` / `grep` / `find` / `ocr` / 8 个文件工具）；
  一处不落的 P1；平台差异原样保留（Linux 并集、macOS 后写赢）；`MacReadMode::Only`、
  `.git` carve-out 这些特例不用自己重写一遍。
- **代价**：每次文件调用 +2~7ms；多一个隐藏子命令要维护（参数形状、超时、中止）。
- **仍然存在且被接受**：树进仓后主仓会话写得到树（权限边界未变，硬拦靠审批器）；
  旧树不自动迁移；`remove` 默认 `--force` 会丢树上未提交改动。

## 被否决的方案

- **A（进程内判据）**：见上表三行踩点 —— 判据要复制内核语义，复制得越准维护越重，漏一处就是洞。
- **B（套在自身）**：macOS 不能嵌套、Linux 不可撤 ⇒ `/sandbox on|off`（人敲的、P1 允许的命令）废掉。
- **D（shell 拼）**：`read`/`edit` 的语义（行区间、截断、BOM、行尾、排序）用 shell 拼不出来，
  且拼串本身是新的注入面。
