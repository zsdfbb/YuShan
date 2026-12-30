# 权限配置不可变与 harness 摩擦 — 架构设计

一句话：**策略启动时定一次、永不重算；模型能触发的一切执行都发生在带这份策略的子进程里。**

**做完之后新增四件东西**：受管 worktree 从 `~/.yushan/worktrees/...` 搬到 `<仓库根>/.yushan/worktree/<树名>`
并自动进 `.git/info/exclude`；`bash`/`bash_bg` 的 `worktree` 入参退化成**只换 cwd**（不再重造沙箱）；
沙箱拒绝的文案改成带**本次实际写根**与一条真能照做的下一步；**文件类工具也搬进子进程**
（今天它们在宿主进程里直接 `tokio::fs`，完全不经沙箱）。

## 1. 做成什么样子

### 1.1 产物一：树在仓库里，而且 git 看不见它

```
YuShan/                                     ← workspace = 仓库根（写根也是它）
├── .git/
│   ├── info/exclude                        ← harness 自动追加一行（幂等）
│   └── worktrees/pr-3/                     ← git 自己的登记（树名 → gitdir）
├── .yushan/
│   ├── skills/{pr-review,pr-merge}/SKILL.md   ← 已跟踪
│   └── worktree/
│       └── pr-3/                           ← 受管工作树（**不再**在 ~/.yushan/worktrees）
│           ├── .git                        ← 指针文件：gitdir: <仓库>/.git/worktrees/pr-3
│           ├── Cargo.toml
│           └── target/                     ← 树里构建产物就在这
```

`.git/info/exclude` 在 `worktree::create` 成功后多这一行（已有则不重复写）：

```
.yushan/worktree/
```

生效后的样子（已实测）：主仓 `git status --porcelain` 为空、`rg --files` 看不到树；
`cd .yushan/worktree/pr-3 && cargo test` 正常。失败路径：不是 git 仓 ⇒ `NotARepo`（与今天一致）。

### 1.2 产物二：`worktree` 入参只换 cwd

```json
{ "command": "cargo test -p ys-seabox --lib", "worktree": "pr-3" }
```

成功回显（多一行注记，与今天同位置）：

```
   Compiling ys-seabox v0.1.0 (/Users/zs/Develop/YuShan/.yushan/worktree/pr-3/crates/ys-seabox)
...
[已切到受管 worktree pr-3：/Users/zs/Develop/YuShan/.yushan/worktree/pr-3]
```

今天注记的第二行 `[本树执行器未能重建沙箱 ⇒ 这次调用不受限运行]` **不再存在** —— 不再重建执行器。

失败回显（全部 `is_error`，不静默降级）：

| 情形 | 回显 |
|---|---|
| 树名非法（空 / `.` / `..` / 含 `/` `\`） | `命令参数无效：非法的 worktree 名「..」（InvalidName）…`（同今天） |
| 未装配解析器 | `本会话未装配受管 worktree 解析器，无法进入 worktree pr-3`（同今天） |
| 落点被普通目录占用 | `落点 \`…/pr-3\` 已被普通目录或文件占用…`（同今天） |
| **传了不认识的参数**（如 `workdir`） | `命令参数无效：不认识的参数 \`workdir\`（可用：command / timeout / worktree）` |
| `remove` 删不干净 | `已删除 …/pr-3，但目录仍存在（…）；再试：git worktree prune` |

### 1.3 产物三：拒绝文案能照做

今天（`bash.rs:285`）：

```
沙箱拒绝：Seatbelt denied … —— 沙箱只允许写 workspace 根和临时目录；
                 要放开更多，请用户切到读写模式（config.toml 里 sandbox = "rw"）。
```

改后（写根清单 + 可执行下一步）：

```
沙箱拒绝：Seatbelt denied a filesystem or network operation (exit code 1): …
本次写根：/Users/zs/Develop/YuShan、/Users/zs/.cargo、/Users/zs/.rustup、/var/folders/…/T
你这次的 cwd 是 /Users/zs/Develop/YuShan/.yushan/worktree/pr-3 —— 在写根内，但被拒的路径不在。
要放开：会话级 `/sandbox off`（立刻生效，不用重启，也不改 config.toml）。
```

### 1.4 产物四：文件类工具也走子进程

**请求**（`write` 写到写根外面）：

```json
{ "path": "/Users/zs/.zshrc", "content": "…" }
```

**回显**（`is_error`，与 bash 被拒同一套话术）：

```
权限被拒：/Users/zs/.zshrc 不在本次写根内。
本次写根：/Users/zs/Develop/YuShan、/Users/zs/.cargo、/Users/zs/.rustup、/var/folders/…/T
要放开：会话级 `/sandbox off`（立刻生效，不用重启，也不改 config.toml）。
```

允许的调用逐字节不变（`已成功写入 path/to/file.rs`）。

**怎么做到的**：`ys-agent` 有一个**隐藏子命令** `ys-agent __fsop`，它就是那个受沙箱约束的文件操作执行者：

```
主进程：请求走 **argv**（`CommandSpec::with_stdin` 只对 `execute` 有效，`spawn` 忽略 —— `ys-seabox/src/lib.rs:583`）
  ys_seabox::Sandbox::from_config(&启动期策略)   ← 库，不是二进制
      └─ spawn("就是自己这个可执行文件", ["__fsop", <op>, <abs>, ...], cwd=workspace)
         大内容（`write` / `edit` 的正文）经一个只写临时文件传：路径作为 argv 末尾一个参数
子进程：解析 __fsop，做那一次操作（复用主进程同 crate 的 read/write/edit/ls 逻辑），
        把结果 JSON 写到 stdout，退出。
```

**为什么必须走子进程**：文件工具今天在**宿主进程**里跑（`read.rs:84`、`write.rs:44`、`edit.rs:919`、
`ls.rs:54`、`view_image.rs:194` 全是 `workspace.join(path)` 后直接 `tokio::fs`），而 OS 沙箱只约束子进程。
把它们搬进子进程，权限就由**内核**裁决 —— 与 `bash` 同一套，不是另写一套判定。

### 1.5 用户看到的一次会话

1. 在主仓起 `ys-agent`：`cd YuShan && ys-agent`（策略在此时取到：写根 = yuShan + `~/.cargo` + `~/.rustup` + `$TMPDIR`）。
2. 模型调 `bash{command: "…/scripts/pr-review.sh 3", worktree: "pr-3"}`：树建到 `YuShan/.yushan/worktree/pr-3`，
   命令在树里跑并**写进去了**（树的 gitdir 也在写根内）。
3. 用户敲 `/cd .yushan/worktree/pr-3`：工具表 / 提示词 / 记忆作用域换成树的，**写根不变**；仓外目录也可切，
   但那里不可写 —— 拒绝文案会说「本次写根」是哪几个。
4. 模型调 `write{path: "/Users/zs/.zshrc"}`：子进程被内核拒，回显「权限被拒 … 本次写根 …」。
5. 下次 `/resume`：写根仍是**那次启动时定死**的那一份。
6. 纠错路径：模型传了不存在的参数名（`workdir`）⇒ 立刻报错并列出可用参数，不静默跑在主仓。
7. 绕过新能力的兜底路径：树上真有东西删不掉时，**真值**是 `git worktree list` 与
   `YuShan/.yushan/worktree/` 目录本身（不依赖 harness 任何状态）。

### 1.6 决策摘要

| # | 决策 | 一句话 |
|---|---|---|
| **D1** | 树落仓库内 `<仓库根>/.yushan/worktree/<树名>` | 写根 = 仓库根就覆盖树与 gitdir ⇒ 三处 P1 冲突一起塌掉 |
| **D2** | 忽略走 `.git/info/exclude` | 不进提交、不脏 PR diff；`rg`/`fd` 实测认它 |
| **D3** | `worktree` 入参保留、退化成只换 cwd | 名字解析仍有用；不再碰 `Exec` |
| **D4** | 未知参数硬报错，只限 `bash`/`bash_bg` | 今天 `bash_bg` 收 `worktree` 静默丢、假成功 |
| **D5** | 同错自停并入 `repeat` 通道 | 不新增 `AdviceKind`（对外契约不扩） |
| **D6** | `remove` 默认 `--force` + 两级兜底 | 脏树拒删就等于永远占盘 |
| **D7** | `/cd` 不重建 `Exec` | 与 D1 同理；旧「四者一起换」卖点降级 |
| **D8** | **文件类工具搬进子进程**（`ys-agent __fsop`） | 它们今天在宿主进程直接 `tokio::fs`，完全绕过沙箱 |
| **D9** | 权限由**内核**按启动期策略裁决，不自己算 | 不再有「进程内判据」这套自研规则，平台差异交给各自沙箱 |
| **D10** | 宿主的 `git` 不把仓内配置当指令 | `.git` 可写（模型要 commit），但 `core.fsmonitor` / hooks 不生效 |
| **D11** | harness 自身不在沙箱内；**策略文件不进写根** | 模型改不了 `config.toml`；`/sandbox off` 这类人敲的命令才改得动 |
| **D12** | `ys-seabox` 二进制与 `ys-agent` 一起安装 | 给其他服务用；`ys-agent` 自己走库（不 fork 它） |

## 2. 模块划分与落点

### 2.1 组件关系图

```
~/.yushan/config.toml
        |  (启动期读一次)
        v
  Policy = SandboxConfig  ........ 只读，整场会话不变
        |
        v
  进程 ys-agent  (不被沙箱包住；自己不读写工作区、不执行命令)
        |
        +-- 工具表
        |     |
        |     +-- 文件类：read write edit ls view_image
        |     |        |
        |     |        v
        |     |     FsRunner  (把请求交给子进程)
        |     |
        |     +-- 命令/搜索类：bash bash_bg grep find ocr
        |              |
        |              v
        +------>  FsRunner  --同一份 Policy-->  ys_seabox::Sandbox  (库)
        |                                        |  只持策略
        |                                        |  只做一件事：spawn 子进程
        |
        +-- 记账：state.toml / sessions / logs / quota  (不经沙箱，模型触发不到)

                            | spawn（每一支都带同一份启动期策略）
              +-------------+-------------+
              v             v             v
    ys-agent __fsop    sh -c '<cmd>'    rg / fd / tesseract
    一次一件文件操作    bash / bash_bg      grep / find / ocr
              |             |             |
              +-------------+-------------+
                            |
                     内核按策略裁决读/写
              (Linux Landlock / macOS Seatbelt)

  另：ys-seabox 二进制（同一 crate 的 CLI 面）随 ys-agent 一起安装，供其他服务用；
      ys-agent 运行时直接用库，不 fork 它。
```

### 2.2 落点

| 模块 | 职责 | 新/改 | 落点 |
|---|---|---|---|
| `apps/ys-agent/src/main.rs` | 加隐藏子命令 `__fsop`（在建 runtime 之前早退，照 `Mode::Version`）；`__fsop` 分支只做一次操作 | 改 | `main.rs:101`、`:3566`、`:4082` |
| `apps/ys-agent/src/fsop.rs` | **新**：`__fsop` 子进程入口（argv 解析 + 复用 read/write/edit/ls 逻辑） | **新** | 新文件 |
| `apps/ys-agent/src/assembly.rs` | `ProbeKey` 去掉 workspace → 换启动期写根；`Probe.worktrees` 改按写根派生；把 `FsRunner` 默认实现（拿 `current_exe()`）灌进五个文件工具 | 改 | `assembly.rs:129`、`:455` |
| `apps/ys-agent/src/worktree.rs` | `path_for` 落点改仓内；`create` 后写 exclude；`remove` 连目录删；落点软链校验 | 改 | `worktree.rs:129`、`:214`、`:383` |
| `apps/ys-agent/src/worktree_resolver.rs` | 落点变仓内（逻辑不变） | 改 | `worktree_resolver.rs:29` |
| `adapters/tools-basic/src/bash.rs` | `prepare_worktree` 不再 `for_workspace`；删 `WorktreePrep::Ready.exec` / `sandbox_lost`；拒绝文案改 | 改 | `bash.rs:697`、`:285` |
| `adapters/tools-basic/src/bg_tools.rs` | 加 `worktree` 入参（同 `bash` 语义） | 改 | `bg_tools.rs:54` |
| `adapters/tools-basic/src/launch.rs` | 删 `git_dirs_outside` / `common_dir`；`for_workspace` 收窄为私有 `with_policy`（只给 `/sandbox` 换档用）；写根补路径推导（§3.5） | 改 | `launch.rs:344`、`:667`、`:712`/`:744`/`:785` |
| `adapters/tools-basic/src/read.rs` / `write.rs` / `edit.rs` / `ls.rs` / `view_image.rs` | 不再自己 `tokio::fs`：请求交给 §3.7 的 `FsRunner`（各自加 `with_fs_runner`，与 `with_exec` 同形） | 改 | `read.rs:84`、`write.rs:44`、`edit.rs:919`、`ls.rs:54`、`view_image.rs:200` |
| `adapters/tools-basic/src/fsop.rs` | **新**：`FsRunner` trait + 默认实现（用已有 `Exec` spawn `current_exe __fsop`，与 `run_bounded` 同形）；不给 `ys-agent` 新增 `ys-seabox` 依赖 | **新** | 新文件 |
| `adapters/tools-basic/src/grep.rs` / `find.rs` | 已是子进程（`run_bounded`）；只补搜索根的越界（同一 `FsRunner` 的路径检查） | 改 | `grep.rs:129`、`find.rs:76` |
| `adapters/tools-basic/src/ocr/mod.rs` | 今天硬传 `Exec::unsandboxed()` ⇒ 接上同一份 `Exec` | 改 | `ocr/mod.rs:264` |
| `adapters/tools-basic/src/lib.rs` | 降级搜索的排除集加精确路径项；**新**：`FsRunner` trait 定义 | 改 | `lib.rs:195` |
| `crates/ys-loop/src/repeat.rs` | 错误签名归一 + `Streak` 抽两份（batch / error）共享 `nudge` | 改 | `repeat.rs:6` |
| `crates/ys-loop/src/basic.rs` | `collapse_tool_results` 里观测错误签名；提醒注入链不变 | 改 | `basic.rs:1170`、`:963` |
| `apps/ys-agent/src/app_loop.rs` | `/cd`、`/resume` 不再重建 `Exec`；`rebuild_agent*` 去掉 `exec` 形参；`/sandbox` 用启动期写根 | 改 | `app_loop.rs:1209`、`:2099`、`:2034`、`:1200` |
| `scripts/install.sh` | `ys-agent` 目标顺带构建并安装 `ys-seabox` | 改 | `install.sh:72`、`:396` |
| `scripts/lint-fn-length.py` / `lint-fn-name.py` / `lint-comments.py` | `rglob` 跳过 `.yushan/worktree` | 改 | `lint-fn-length.py:231`、`lint-comments.py:90` |
| `scripts/test-runner.sh` | `mkdir` 失败回退系统临时目录 | 改 | `test-runner.sh:15` |
| `.yushan/skills/pr-{review,merge}/SKILL.md` | diff 基线禁令 / 内置复查清单 / 名字分歧先问 | 改 | 两份 skill |

**依赖方向照旧**：`WorktreeResolver` 仍在 `ys-tool`；`tools-basic` 不认识 `ys-agent`，
所以「子进程执行者是什么」由 `tools-basic` 持一个注入的 **trait**（与 `WorktreeResolver` 同形），
`ys-agent` 在装配期把「`current_exe() __fsop`」灌进去 —— **不反向依赖**。

## 3. 关键数据流

### 3.1 运行时关系图（一次工具调用）

```
  模型
   |  工具调用 (name + args)
   v
  ys-agent 主循环   (不在沙箱里)
   |  ① 参数校验：未知参数立刻报错 (bash / bash_bg)
   |  ② 取启动期那份 Policy（只读；/cd、worktree 入参都换不动它）
   |  ③ 选执行者：文件类 -> FsRunner；命令类 -> 已有的 shell 子进程路径
   |
   |  ys_seabox::Sandbox::from_config(Policy)
   |  spawn(程序, 参数, cwd)  请求走 argv
   v
  子进程   (受策略约束；可读/可写/可执行 = 策略说的)
   |
   +--- 写根内 -> 内核放行 --> stdout = 结果 ---+
   |                                            |
   +--- 写根外 -> 内核拒 (EPERM) --> stderr ----+
                                                |
                                                v
                          主进程把结果回喂模型；被拒时拼拒绝文案：
                          「本次写根：...」 +「要放开：/sandbox off」
```

### 3.2 带 `worktree` 的调用

```
input.worktree 存在？
  → 非空串？否 → InvalidInput
  → resolver.resolve(name)          （ys-agent 侧：validate_name → path_for → 复用/建树）
        ↘ 失败：is_error 结果（同今天）
  → cwd = 树路径；Policy **不变**（不再 for_workspace）
  → spawn（写根 = 仓库根，树与它的 gitdir 都在里面）
  → 回显注记 [已切到受管 worktree <名>：<落点>]
```

### 3.3 建树 / 删树

```
建树：git worktree add -b worktree-<name> <repo>/.yushan/worktree/<name> HEAD
         ↘ 已登记同名且分支相符 → 复用
         ↘ 分支在树不在 → recreate_on_branch
         ↘ 失败且目录在 → remove(force) 清半成品
      成功后：ensure_excluded(repo)       ← .git/info/exclude 幂等追加一行

删树：git worktree remove --force <path>
         ↘ 仍失败（locked）→ git worktree remove -f -f <path>
              ↘ 仍失败 → remove_dir_all(<path>) + git worktree prune
      目录还在 → 报「已删除但目录仍存在」+ prune 提示
```

### 3.4 同错自停（并入 `repeat` 通道）

```
执行前（既有）：approve_or_skip_repeated → tracker.observe(批签名)     ← 同形批，能跳过
执行后（新）：collapse_tool_results（basic.rs:1170）拿到 err 汇总后：
  有 is_error ⇒ 签名 = 工具名 + 归一化错误类别 + (非零退出时的 stderr 首行)
               tracker.observe_error(签名)
  无错误     ⇒ tracker.observe_error(None)                         ← 清错误串
  连续同签名 ≥ 阈值 → 置同一个 nudge；下一轮走既有 Repeat 分支（不新增 AdviceKind）
```

**与同形批的区别**：同形批看参数、执行前就知道，所以能跳过；错误签名只能执行完才知道，
而且错误结果必须回喂 —— 同错这一路**只提醒、不跳过、不中止回合**。
**两条串分开记账**：`RepeatTracker` 内抽一个 `Streak { last, consecutive, nudged }` 用两份
（`batch` / `error`），**共享一个 `nudge`** 与 `threshold`（同轮最多发一条提醒）。
归一化规则：错误类别取 `sandbox_denied` / `invalid_input` / `nonzero_exit` / `other`；
只有 `nonzero_exit` 带尾缀（输出第一行非空 stderr，前 120 字符）。

### 3.5 写根的来源（三平台 `build_config` 同一条）

```
写根 = cwd（启动期那一份）
       + 若 cwd 形如 <X>/.yushan/worktree/<名字> ⇒ 补上 <X>      ← 纯路径算子，不读任何文件
       + 既有基线（~/.cargo、~/.rustup、$TMPDIR，三平台各自那份）
       − 策略文件（config.toml）不在任何写根里                    ← D11
```

为什么补 `<X>`：**会话可能直接从树里启动**（人 `cd` 进树再起 `ys-agent`），那时写根若只是树本身，
树的 `.git` 指向 `<X>/.git/worktrees/<名>`、`commondir` 指向 `<X>/.git` ⇒ `git add`/`commit` 被拒。
**为什么不读 `.git` 文件**（旧的 `git_dirs_outside` 就是读它）：那是工作区可写文件，`gitdir: /`
就把写根变成 `/`（已实测）；**路径算子不会** —— `/` 里嵌不了 `.yushan/worktree/`。

### 3.6 哪些路径今天会重造沙箱（改后各自怎么办）

```
/agent <名>（换角色）  → install_agent → factory.build_role_*（workspace 不变）
   ⇒ probe_cache 命中 ⇒ 不重探、不重造  ✓
/cd <dir>             → install_agent
   ⇒ 今天：workspace 变 ⇒ cache miss ⇒ 按新目录重造沙箱   ✗ P1 冲突
   ⇒ 改后：只换 cwd；写根不重算；工具表/提示词/记忆作用域照旧换  ✓
/resume <id>          → apply_resumed_workspace
   ⇒ 今天：按记录的树现探一份 Exec   ✗ 算重算
   ⇒ 改后：用那次启动时定死的那份     ✓
/worktree 入参        → 今天：Exec::for_workspace 每次调用重造   ✗ P1 冲突
   ⇒ 改后：不造（树在写根内）         ✓
```

**缓存键已改**（落地形态）：`ProbeKey` 现为 `(workspace, 档位, 覆盖, 凭据)`（`assembly.rs:129`）——
键里的 workspace 使 `/cd` 必 cache miss。**改后直接去掉 workspace 那一项**，只剩
`(档位, 覆盖, 凭据)`：写根是启动期定死那一份，换目录既不用重探也不该重造沙箱。
**`/sandbox` 仍会重建 `Exec`**（人敲的命令，P1 允许）：`rebuild_agent` 改返回重建出的
`Exec`，只有 `/sandbox` 采用它（`Ok(built_exec) => self.exec = built_exec`），
`/cd`、`/resume`、`/agent`、技能重扫一律丢弃。

### 3.7 一次文件工具调用（子进程路线）

```
工具拿到模型给的 path
  → abs = workspace.join(path)
  → 交给 FsRunner: trait { run(op, abs, extra) -> Result<Bytes, Denied> }
       **实现在 tools-basic**（用已有的 `Exec`，与 `GrepTool::with_exec` 同形）—— 不给
       `ys-agent` 新增 `ys-seabox` 依赖；ys-agent 只灌一个 `current_exe()` 路径
  → 子进程：ys-agent __fsop（请求走 argv，大内容走临时文件）
       在沙箱里做那一次操作（普通 fs 调用 —— 权限由内核裁决，代码里不查权限）
       → 成功：stdout = 结果 JSON
       → 被拒（EPERM/EACCES）：stderr = 拒绝原因，退出码非 0
  → 主进程：成功 ⇒ 与今天逐字节相同的回显
            被拒 ⇒ PermissionDenied（文案见 §1.4）
```

**为什么不让子进程自己判权限**：判据会与内核分叉（Linux 是规则并集、macOS 是后写赢 + 凭据拒）。
让内核判，只有一份规则；主进程也**不需要**知道策略长什么样。
**子进程为什么不做初始化**：`__fsop` 在建 runtime、读 config、连模型**之前**早退（照 `Mode::Version`），
所以它启动只花进程启动的时间（实测：裸启 1.8ms，套 `sandbox-exec` 约 6.6ms；50 次 90ms 对 330ms）。

## 4. 有界性与可测不变量

- **M1 · 落点仓内**：`path_for(repo, "pr-3") == repo/.yushan/worktree/pr-3`（且**不**含 HOME）。
  变异靶：改回 `worktrees_dir()` 拼接 ⇒ 落点单测红。
- **M2 · 树默认不可见**：建树后 `git status --porcelain` 为空，且 `.git/info/exclude` 含那行；
  重复建树不重复写。变异靶：去掉 `ensure_excluded` 调用 ⇒ 用例红。
- **M3 · 不重算权限**：带 `worktree` 的调用与不带时**策略是同一份**（同一 `SandboxConfig`）；
  旧 `for_workspace` 不存在（编译期）。变异靶：恢复 `for_workspace` ⇒ 用例红。
- **M4 · 未知参数硬报错**：给 `bash` / `bash_bg` 传 `workdir` ⇒ `InvalidInput`，文案含参数名。
  变异靶：删掉校验 ⇒ 用例红（今天它静默成功）。
- **M5 · 拒绝文案可照做**：拒绝结果含「本次写根」与 `/sandbox off`。变异靶：改回旧句 ⇒ 用例红。
- **M6 · 删树释放空间**：脏树 / locked 树 `remove` 后目录不存在、`git worktree list` 不再列它。
  变异靶：删掉 `--force` 或兜底 ⇒ 用例红。
- **M7 · 错误签名触发提醒**：连续 3 批「不同参数 + 同一错误类别 + 同一 stderr 首行」⇒ 下一轮含
  Repeat 提醒且该批结果仍被回喂；换错误首行 ⇒ 重新起算。变异靶：签名只用工具名+参数 ⇒ 用例红。
- **M8 · 树里启动也可写 `.git`（不读任何文件）**：cwd 形如 `<X>/.yushan/worktree/<名>` ⇒ 写根含 `<X>`
  ⇒ 树里 `git add`/`commit` 成功。变异靶：去掉推导 ⇒ 用例红；改回读 `.git` 指针
  ⇒ 「`gitdir: /` 不得变写根」用例红。
- **M9 · 人敲 `/sandbox` 也不移动写根**：`/cd /tmp` 后敲 `/sandbox off`，写根仍是启动期那份。
  变异靶：`handle_set_sandbox` 传 `config.cwd` ⇒ 用例红。
- **M10 · 文件工具真的在子进程里**：`write`/`read`/`ls` 的调用**不在主进程发生** ——
  写根外路径 ⇒ `PermissionDenied` 且文件未被创建；写根内 ⇒ 成功且回显逐字节不变。
  变异靶：改回进程内 `tokio::fs` ⇒ 用例红（今天它直接成功）。
- **M11 · 权限由内核判（不自研判据）**：Linux 下 `/:ro` 覆盖的路径可读不可写；
  macOS 下凭据目录即使在写白名单内也不可写。变异靶：在代码里加一套 `starts_with` 判定
  并把沙箱关掉 ⇒ 用例红（因为那份手写判据会与内核不一致）。
- **M12 · 软链绕不出去**：写根内一个指向写根外的软链，经它读写 ⇒ 被拒（内核按解析后的目标判）。
  变异靶：把子进程改成不传策略（直通） ⇒ 用例红。
- **M16 · 沙箱开着但起不了子进程 ⇒ fail-closed**：`current_exe()` 失败（拿不到自身路径）时，五个文件工具
  必须报错（`DeniedFsRunner`，文案含 `/sandbox off`），**不得**静默退回进程内直通。
  变异靶：把 `(None, true)` 分支改回 `None` ⇒ `fs_runner_for_is_fail_closed_when_exe_is_unknown` 红。
  注：测试二进制（从未跑过登记）仍为直通 —— 靠 `fsop::exe_step_ran()` 区分。
- **M13 · 宿主 git 不吃仓内配置**：往 `.git/config` 写 `core.fsmonitor` 后调 `worktree create`
  ⇒ 那个命令不被执行。变异靶：去掉 `-c` 参 ⇒ 用例红。
- **M14 · 落点 / exclude 的软链被拒**：`.yushan/worktree` 是指向外部的软链时 `path_for` 报错，
  不把树建到仓外。变异靶：删掉校验 ⇒ 用例红。
- **M15 · 模型改不了策略文件**：`write` / `bash` 写 `~/.yushan/config.toml` ⇒ 被拒；
  人敲 `/set-web-search`（harness 自己写）⇒ 成功。变异靶：把 `config.toml` 放进写根 ⇒ 用例红。

## 5. 成本基线

| 形态 | 每会话 | 每次调用 | 依据 |
|---|---|---|---|
| 文件工具走子进程 | 0 | +1.8ms 裸 / +6.6ms 带沙箱 | 实测（50 次 90ms 对 330ms，用 Rust 二进制） |
| 沙箱构造次数 | 每会话 1 次（策略算一次） | 0 | 现状每树调用重造一次（`for_workspace`） |
| 工具表指纹 | 0 | 0 | 哈希锚已删（`9ebfd03`）；工具面改动不再需重算锚点 |
| 拒绝文案 +2 行 | 0 | ~40 token（仅拒绝时） | 估算 |
| 落点移仓内后的盘占用 | 每树独立 `target/`（实测旧树 5.8G + 4.4G；主仓 25G） | — | `du -sh ~/.yushan/worktrees/Develop/YuShan/*/target` |
| `git status` 过滤 | 0 | 0 | 实测：`.git/info/exclude` 一行使 status 为空 |

## 6. 风险

| 风险 | 影响 | 触发条件 | 处置 |
|---|---|---|---|
| 树进仓后主仓会话可写树 | 「合入只能在主仓做」这道软约束消失 | 任何主仓调用 | 接受：权限边界未变（仍仓库根）；硬拦靠审批器（不在本需求） |
| 文件工具慢了一点 | 每次多 2~7ms | 大量小文件操作 | 接受：这是**内核强制**的代价；可后置优化（攒批） |
| `rg`/`fd` 之外的搜索漏过滤 | 搜到树里同名文件、误改 | 无 `rg`/`fd` 的机器 | 降级路径加精确排除（§2.2）；`rg`/`fd` 认 exclude（已实测） |
| 旧树仍在 `~/.yushan/worktrees` | 用户疑惑「树去哪了」 | 升级后 | 文档与 `worktree list` 带旧根提示；不自动迁移 |
| `remove` 默认 `--force` 丢未提交改动 | 丢工作 | 树是脏的 | 接受（用户定：不肯删就永远占盘）；文案写明「已强制删除」 |
| `git_dirs_outside` 删掉后仓外树失效 | 仓外树写不了 `.git` | 用户把树建到仓外 | 接受（树统改仓内）；`[paths].worktrees` 键保留不再默认用 |
| 路径推导只认 `.yushan/worktree/` 一种形状 | 树建在别处时 commit 被拒 | 人手工建到别处 | 接受：拒绝文案会说「本次写根是哪几个」 |
| `__fsop` 子进程带环境变量进来 | 泄露模型不该看的变量 | 子进程继承 env | 子进程只喂最小 env（`Exec` 已有 `snapshot_env` 机制） |

**已在真仓形态下复验**（克隆一份带已跟踪 `.yushan/skills/` 的仓库，建树到 `.yushan/worktree/pr-3`）：
建树成功，`git status --porcelain` 仅 `?? .yushan/worktree/`，补 exclude 那行后为空。

## 7. 测试矩阵

对应 `docs/design.md` §12。

| 层 | 用例 | 变异靶 |
|---|---|---|
| 单元（`worktree.rs`） | `path_for` 落仓内、不含 HOME | M1 |
| 单元（`worktree.rs`） | `ensure_excluded` 幂等（两次建树只一行） | M2 |
| 单元（`worktree.rs`） | `remove` 脏树 / locked 树 ⇒ 目录消失 | M6 |
| 单元（`worktree.rs`） | `.git/config` 带 `core.fsmonitor` ⇒ 宿主 git 不执行它 | M13 |
| 单元（`worktree.rs`） | `.yushan/worktree` 是向外软链 ⇒ `path_for` 报错 | M14 |
| 单元（`launch.rs`） | cwd 在 `<X>/.yushan/worktree/<名>` ⇒ 写根含 `<X>`；`gitdir: /` 不进写根 | M8 |
| 实机（`launch.rs`，带沙箱） | 树里起会话能 `git add` / `git commit` | M8 |
| 单元（`bash.rs`） | 带 `worktree` 时策略是同一份；注记无「未能重建沙箱」 | M3 |
| 单元（`bash.rs` / `bg_tools.rs`） | 未知参数 ⇒ `InvalidInput`，文案含参数名 | M4 |
| 单元（`bash.rs`） | 拒绝文案含「本次写根」与 `/sandbox off` | M5 |
| 单元（`repeat.rs`） | 错误签名：同错不同参 ⇒ 同；同参不同错 ⇒ 异；非零退出取 stderr 首行 | M7 |
| 端到端（`basic.rs`） | 3 批同错 ⇒ 下一轮含 Repeat 提醒；错误结果均已回喂 | M7 |
| 实机（`fsop`） | `write` 写 `/tmp/x` / `../out` ⇒ `PermissionDenied`，文件未建 | M10 |
| 实机（`fsop`） | `write` 写写根内 ⇒ 成功，回显逐字节同今天 | M10 |
| 实机（`fsop`） | 写根内指向写根外的软链 ⇒ 经它读/写被拒 | M12 |
| 实机（`fsop`） | `read` / `ls` / `edit` / `view_image` 同路（都在子进程里） | M10 |
| 单元（`toolset`） | 沙箱开着但拿不到自身路径 ⇒ `DeniedFsRunner`（不直通）；未跑登记（测试）仍直通 | M16 |
| 实机（`ocr`） | 接上 `Exec`（不再 `unsandboxed`）：写根外输入被拒 | M11 |
| 实机（平台差异） | Linux `/:ro`：可读不可写；macOS 凭据目录：白名单内也写不了 | M11 |
| 端到端（`app_loop.rs`） | `/cd` 后策略未换且 `probe_cache` 不增长 | M3 |
| 端到端（`app_loop.rs`） | `/cd /tmp` 后敲 `/sandbox off` ⇒ 写根不变 | M9 |
| 端到端（`app_loop.rs`） | `/agent` 换角色后策略未换（缓存命中） | M3 |
| 端到端（`app_loop.rs`） | `/resume` 恢复到启动期那份策略 | M3 |
| 端到端（策略文件） | 模型写 `~/.yushan/config.toml` ⇒ 被拒；人敲命令写 ⇒ 成功 | M15 |
| 文件文本（`tests/`） | 两份 skill 含 diff 基线禁令、内置复查清单、名字分歧先问 | — |
| 脚本 | `install.sh` 同时产出 `ys-agent` 与 `ys-seabox` 两个二进制 | — |
| 脚本 | `test-runner.sh` 在 `mkdir` 失败时回退并打一行说明 | — |

## 8. 决策与否决理由

**三份候选方案的收编**（并行生成，均未落盘）：

| 候选 | 一句话形态 | 采纳 | 它自己认领的代价 |
|---|---|---|---|
| 最小复杂度 | 树进仓 + 只删不添；平行目录名 `.yushan-wt/` | 落点进仓、删清单；目录名否决 | 树里起会话时写根是整个主仓 |
| 可扩展优先 | 抽具名只读 `PermissionConfig`，`cwd` 不进去 | 「`ExecInner` 的字段只服务 `for_workspace`」这条（已入 §9）；其余否决 | `/cd` 到仓外会被拒 |
| 性能/资源优先 | `Exec` 全局一份；`ProbeKey` 去掉 workspace；路径推导；共享 `CARGO_TARGET_DIR` | `ProbeKey` 去掉 workspace、路径推导；共享 target 否决 | 权限范围扩到整个仓库根 |

### D1 树落进仓库内（`<仓库根>/.yushan/worktree/<树名>`）

树与它的 `gitdir`/`commondir` 本就在仓库根的写根内 ⇒ `for_workspace`（运行期重算权限）整条消失。
`git_dirs_outside` 也删（它读的可写文件能把写根变成 `/`，已实测），它服务的「树里启动能 commit」
改用**不读文件的路径推导**接住（§3.5）。

| 若选「树留仓外」，会观察到 | 依据 |
|---|---|
| 每次带 `worktree` 的调用都要重造一份沙箱（P1 禁止） | `launch.rs:344` `for_workspace` |
| 树里写不进 `target/`，除非现场把写根换成树 | `launch.rs:667` `git_dirs_outside` 为它存在 |

**否决「树留在 `~/.yushan/worktrees`」**：与 P1 直接冲突。
**否决「用 `.yushan-wt/`」**：实测已跟踪 `.yushan/skills/` 不妨碍子目录忽略（§1.1）。

### D2 忽略走 `.git/info/exclude`，不写 `.gitignore`

`.gitignore` 是跟踪文件：加一行会进 PR diff、让 `pr-merge` 的干净检查失效。
**否决 `git config core.excludesFile`**：会改用户全局配置，影响仓外别的仓库。

### D3 `worktree` 入参保留、退化成只换 cwd

名字解析（`validate_name` + `path_for` + 复用/建树）仍有价值；它不再碰 `Exec`。
**否决「删掉入参」**：调用方就得写绝对路径（模型侧任意路径），且 `bash_bg` 没了同一套入口。

### D4 未知参数硬报错，但只限 `bash` / `bash_bg`

今天模型传 `bash_bg{…, "worktree": "pr-3"}` 被静默丢掉、命令在主仓跑完并「全绿」—— 假成功。
**否决「全量铺开」**：`subagent_async` 至今接受 schema 没写的旧别名 `mode`（`subagent.rs:2129`），
全量硬报错会打断它。

### D5 同错自停并入 `repeat` 通道，不新增 `AdviceKind`

`AdviceKind` 是对外契约（`--json` 输出 + `advice_kind_label`，`subagent.rs:2066`）。
改 `repeat.rs` 的签名维度即可复用既有提醒链。
**否决「新增 `AdviceKind::RepeatError`」**：契约多一种值，消费者要逐个分支。
**也否决「另写一套阈值与注入」**：两条提醒线互相压不住，同轮会发两条。

### D6 `remove` 默认带 `--force`，并带两级兜底

用户要「释放空间」：脏树拒删就意味着盘一直被占着。
**否决「脏树先拒删」**：那等于「有改动的树永远删不掉」。

### D7 `/cd` 不再重建 `Exec`

写根 = 仓库根，仓内目录都在里面；切到仓外目录也不重算（那本来就不可写）。
**否决「保留重建」**：与 P1 冲突。代价是 `/cd` 的「写根跟着换」卖点消失（`app_loop.rs:1209` 注释要改）。

### D8 文件类工具搬进子进程（`ys-agent __fsop`）

今天 `read`/`write`/`edit`/`ls`/`view_image` 全是 `workspace.join(path)` 后直接 `tokio::fs`
（53 / 14 / 91 / 23 / 17 处调用），`ocr` 硬传 `Exec::unsandboxed()`，默认审批器又是 `AutoApprove`
（`main.rs:1418`）⇒ 模型现在就能写 `~/.zshrc`。这条在 `docs/TODO.md:21` 挂了账，
但 P1 说「发现绕过即为必须修复，不得挂待办」⇒ **并入本需求**。

做法：`ys-agent` 加隐藏子命令 `__fsop`，文件工具把请求交给它（在沙箱里）。

| 若选「进程内自己判权限」，会观察到 | 依据 |
|---|---|
| 判据要与内核一致：Linux 是规则**并集**、macOS 是**后写赢**+凭据拒 | `landlock.rs:141`、`sbpl.rs:3` |
| macOS 的 `.git` carve-out、`MacReadMode::Only` 的系统地板各有特例 | `sbpl.rs:262`、`:199` |
| 多一套要维护的规则 = 多一处与内核分叉的洞 | — |

**否决「进程内判据」**：那是一套永远要跟着内核走的自研规则（上表三行都是踩点）。
**否决「只加 `starts_with(workspace)`」**：连 `~/.cargo` / `$TMPDIR` / `/sandbox off` 都不认。
**否决「把它留给 dynamic-authorization」**：那是「按意图审批」的需求，不负责「现在就能绕过」。

### D9 权限由内核按启动期策略裁决，不自己算

子进程里就是普通 fs 调用，**代码里不查权限** —— 权限完全由 `ys-seabox` 施加上去的内核机制裁决
（Linux Landlock / macOS Seatbelt），**两个平台各自一套、不抹平**。
主进程也不需要知道策略长什么样。
**否决「把三平台写成同一套判据」**：Linux 本来没有 deny、macOS 本来有凭据拒绝清单，写成同一形状是伪造。

### D10 写根内的可写文件不得变成宿主机权限

树进仓后 `.git` 在写根内。实测两件事：往 `.git/config` 写 `core.fsmonitor`，宿主一次
`git worktree add` 就把脚本在沙箱外跑了；`.yushan/worktree` 换成指向外部的软链，
`git worktree add` 把树建到了仓外（`remove_dir_all` 与写 `info/exclude` 同样吃软链）。

做法：宿主 `git` 调用（`worktree.rs:425`、`post_turn.rs:8`）加
`-c core.fsmonitor=false -c core.hooksPath=/dev/null`；`path_for` 后校验
「`canonicalize` 后的落点仍在仓内」且「路径上没有软链分量」；`ensure_excluded` 写前判 `info/exclude` 不是软链。
**否决「把 `.git` 挪出写根」**：模型本来就要在树里 `git add`/`commit`（要写 `.git`），挪出去等于封死正常使用。

### D11 harness 自身不在沙箱内；策略文件不进写根

`ys-agent` 自己不读写工作区、不执行命令 —— **它所有对外的动作都是工具**，所以沙箱套在子进程上，
不必套在自己身上（套自己也做不到：macOS 外层已套时内层 `sandbox-exec` 报
`Operation not permitted`；Linux 的 `landlock_restrict_self` 只约束**调用线程**，且一旦施加不可撤，
`/sandbox on|off` 就没法做了）。

但**策略文件不能被模型改**：`~/.yushan/config.toml`（沙箱档位、凭据）不在任何写根里 ⇒
模型写它会被内核拒；人敲的命令（`/set-web-search`、`/login`）由 harness 自己写，不受沙箱。
**否决「把 `~/.yushan` 整目录放进写根」**：那等于把「下次启动的策略」交给模型改。

### D12 `ys-seabox` 二进制与 `ys-agent` 一起安装；运行时走库

`ys-seabox` 有自己的 CLI 面（`run` / `check`），**给其他服务用**，所以随 `ys-agent` 一起构建安装
（`scripts/install.sh` 现在只装 `-p $BIN` 一个包）。`ys-agent` 自己**不 fork 它**，
而是用 `ys_seabox` 库（`Sandbox::from_config` + `spawn`）—— 这与今天的 `Exec` 一致，只是
策略来源固定成启动期那一份。
**否决「让 ys-agent 调 ys-seabox 二进制」**：多一次进程启动、多一份参数序列化，
而库就在手边（同一个 workspace）。

## 9. 明确不做

- 不做按命令审批 / 路径白名单 / **按意图提权** —— 那是 `dynamic-authorization` 的事。
- 不把沙箱套在 `ys-agent` 自己身上（D11：macOS 不能嵌套、Linux 施加后不可撤，`/sandbox off` 就废了）。
- 不自己写权限判据（D9）。
- 不自动迁移旧树（`~/.yushan/worktrees` 下已有的树）—— 让用户自己 `worktree remove`。
- 不改 `[paths].worktrees` 键的格式（保留键、默认不再使用）。
- **删 `worktrees_dir()` / `repo_components()` / `WORKTREES_ROOT` 全局槽整段**（约 30 行）：
  树进仓后落点只由仓库根算（`path_for` 直接拼 `.yushan/worktree/<名>`），这三者再无生产者；
  `[paths].worktrees` 键仍能解析（不报错），但不再影响落点；`main.rs:4066` 的
  `set_worktrees_root` 注入点一并删（`worktree.rs:69`、`:72`、`:80`）。
- 不把 `worktree` 这个目录名加进 `EXCLUDED_DIRS` —— 会误伤同名目录。
- 不新增工具、不动 `ToolSpec` 的校验层（校验在各工具的 `call` 里）。
- **不做共享 `CARGO_TARGET_DIR`**：实测两棵旧树各 5.8G / 4.4G，省盘但并发 `cargo` 锁等、
  且 `remove` 删不掉那份（与「释放空间」相背）。
- **不把权限配置抽成新建的具名类型**：写根仍在 `build_config` 里算，多一层名字不减少任何重算。
- **不给宿主 `git` 调用加锁**（用户：先不加）：两棵树的 `worktree add/remove` 并发跑时由 git
  自己的 `.git/worktrees/<名>/locked` 与 index 锁摆平；模型侧本就是串行调用，不自己再加一层互斥。
  （`review.md` 里那条「并发安全 🟡」按此关闭为**接受**，不是遗漏。）

## 10. 若将来要动，接口在哪

- **树要分类型（不止 worktree）**：`WorktreeResolver` 可扩成 `resolve(kind, name)`。
- **文件工具攒批**：`FsRunner` 的签名可以一次收多个 op（省掉每次 2~7ms）。
- **仓外树**：`[paths].worktrees` 键仍在；恢复仓外树要重新回答 P1（写根怎么算）。
- **模型侧按命令审批**：`ys_tool::ApprovalHandler` 已能拦 `bash` 的 `command`（`dynamic-authorization`）。

## 11. 相关文档

- `context.md` — 上下文与约束（Q1–Q14 定案 + 本轮 Q15–Q18）- `../adr/0101-permission-immutability-worktree-in-repo.md` — 支点一：树进仓 + 策略不可变
- `../adr/0102-all-tools-via-sandboxed-subprocess.md` — 支点二：**所有工具经沙箱子进程**
- `review.md` — 质量分析（本轮安全复核的三条 P0 与处置）
- `docs/principles.md` P1 — 权限配置启动期定死、运行期不可变
- `docs/design-final/sandbox.md` — as-built（不变量段的缺口清单）
- `docs/arch/pr-review-workflow/` — 旧工作流设计（本需求**不**以其行为为准）
