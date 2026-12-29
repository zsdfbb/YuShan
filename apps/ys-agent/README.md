# ys-agent

> 仓库里**唯一**的可执行程序：把 `ys-*` 那套运行时组装成一个能日常用的 coding agent。
> 架构与分层见 [`docs/architecture.md`](../../docs/architecture.md)，仓库总览见 [根 `README.md`](../../README.md)。

本文件只讲**怎么用**：怎么启动、三种模式的区别、TUI 里有哪些命令和键位、文件落在哪。
想改它（加工具 / 加命令 / 动协议）看 [`CONTRIBUTING.md`](../../CONTRIBUTING.md)。

## 目录

- [构建与启动](#构建与启动)
- [三种模式](#三种模式)
- [首次使用：登录与选模型](#首次使用登录与选模型)
- [TUI 内置命令](#tui-内置命令)
- [TUI 键位](#tui-键位)
- [CLI 参数](#cli-参数)
- [worktree 子命令](#worktree-子命令)
- [session 子命令](#session-子命令)
- [配置文件](#配置文件)
- [文件与目录](#文件与目录)
- [退出码与输出约定](#退出码与输出约定)
- [常见问题](#常见问题)

## 构建与启动

```console
$ ./scripts/cargo-build.sh build --release     # 别直接用 cargo build，见根 AGENTS.md「常用命令」
$ ./target/release/ys-agent             # 交互式 TUI（默认）
```

开发期也可以 `cargo run -p ys-agent`（同上，官方入口是脚本）。
需要 Rust 1.88+（edition 2024）。

### Windows 上启动

产物是原生 PE（`target/release/ys-agent.exe`），直接跑，不经 WSL。

**一键构建 + 安装**（在仓库根目录的 PowerShell / cmd，不需要先卸载，会原地覆盖）：

```console
> .\scripts\install.cmd                   # 构建 release + 安装 + 自检
> ys-agent --version                      # 验证：ys-agent 0.0.2
> where.exe ys-agent                      # 验证：指向安装目录
```

开关：`all`（两个二进制）/ `-DryRun`（只报计划）/ `-Dest DIR` / `-NoPath` / `-Uninstall`（只删二进制，
不动 `~\.yushan`）。装到 `PATH` 上已有 `ys-agent.exe` 的目录，否则 `%LOCALAPPDATA%\Programs\yushan\bin`，
并自动写进用户级 PATH。

不用脚本的两步（产物直接跑）：

```console
$ ./scripts/cargo-build.sh build --release
$ ./target/release/ys-agent.exe                 # 交互式 TUI
```

前置：Rust 1.88+（host `x86_64-pc-windows-msvc`）+ MSVC Build Tools（rustc 自己找链接器，不在 `PATH` 也行；
缺了装 `winget install Microsoft.VisualStudio.2022.BuildTools`）；
**装 ripgrep 与 fd**（无后端时回退的 `grep -r` / `find` 在 Windows 上不存在）。
`./scripts/install.sh` 不适用于 Windows（依赖检查只认 Debian/Ubuntu 与 macOS）—— 用 `install.cmd`。

Windows 上的行为差异（`bash` 工具跑 `cmd /C`、只有 Ctrl+C、TUI 状态行按 UTC 等）与完整安装说明
（开关表 / 错误文案对照 / 卸载）见 [`docs/design-final/windows.md`](../../docs/design-final/windows.md) §5。

**工作区是当前目录**：所有文件工具（`read` / `write` / `edit` / `bash` / `grep` / `find` / `ls`）
都以启动时的 CWD 为根；project 级 skill 也从 `<cwd>/.yushan/skills` 扫。

## 三种模式

| 模式 | 启动方式 | stdout 是什么 | 适合 |
|---|---|---|---|
| **TUI** | `ys-agent` | 无（画面走 alt-screen） | 交互干活、看过程、翻历史 |
| **Print** | `ys-agent -p "<任务>"` | 模型正文（整回合结束后一次写出） | 一次性任务、管道、跑脚本 |
| **JSON** | `ys-agent --json "<任务>"` | 首行会话记录 + 每行一个 `Envelope` JSON | 给别的程序吃事件流 |

```console
$ ys-agent                                   # 交互
$ ys-agent -p "解释这个仓库的架构"            # 单次
$ ys-agent --json "跑一遍测试" | jq .event    # 事件流
$ ys-agent --json --stats "..." 2>stats.log  # 背压统计单独进 stderr
```

- **TUI 只在终端里起**：`stdin` / `stdout` 不是终端（CI、管道、重定向）时不会启动 ——
  命令照常执行完并把结果打到 stderr，只是没有界面。
- `-p` 与 `--json` 都是**一次性单回合**，跑完即退出。裸 `--resume`（交互式列表选择）
  在管道下会打印候选后要求改用 `--resume <id>`；带 id 的形态可以照常用于脚本。

## 首次使用：登录与选模型

首次启动没有凭证也能进界面，状态行会显示未配置模型。在 TUI 里：

```
/login     选 provider（deepseek / minimax / opencode-go / zen / glm / glm-coding / mimo / strata 有内置端点；
           custom 这类没内置 base 的会再问一句 URL）→ 填 API key
/model     无参开浮层选模型；也可 /model <name> 直接点名
```

`glm`（标准 API）与 `glm-coding`（Coding Plan 专属端点）是**两个独立 provider**：
端点不同、API key **不通用**，各登各的。两者都没有模型列表接口，模型名来自内置种子
（`glm-5.3` / `glm-5.3-flash`），登录过程不发网络请求。

`mimo`（小米 MiMo）有模型列表接口，但那个目录把**语音模型排在最前**（`mimo-v2.5-asr` 等，
在 chat 端点上必然报错）⇒ 本仓按能力类型过滤，目录里只剩 chat 模型
（`mimo-v2.6-flash` / `mimo-v2.6-pro`）。详见 `docs/design-final/mimo.md`。

`zen` 是 OpenCode Zen 网关（`https://opencode.ai/zen/v1`），与 `opencode-go`（Go 订阅面，
base 多一段 `/go`）**凭证不通用**：Go 订阅的 key 打 zen 付费模型返 402，免费模型在网关面
一律 429（只在 OpenCode 客户端里可用）。zen 不需要会话头，且目录混着多种协议，本仓只留
能走 `/chat/completions` 的那批。详见 `docs/design-final/zen.md`。

`strata` 指向**本机的 Strata 本地模型服务**（默认 `http://127.0.0.1:8080/v1`）。那里只有你自己的
机器和模型，故服务端默认**不校验 API key** —— `strata` 是唯一将 key 标为**可选**的 provider，
`/login` 时 **直接回车（留空）即可**，不必填占位值。换了端口就在 `/login` 时手填完整 base。
详见 `docs/design-final/strata.md`。

凭证写入 `~/.yushan/config.toml` 的 `[providers.<name>]` 段（文件权限 `0600`），
**之后启动自动加载**。`/logout` 清除。

`/login` 的选择器里除 provider 外还列了搜索后端（`search: deepseek` / `search: tavily` / `search: yuanbao`，
已配置的带「(已配置)」标记）；选中后问值，写进 `[websearch]` 且**立即生效**（不重启）。

不想开界面时直接写 `~/.yushan/config.toml`（顶层键见[配置文件](#配置文件)）：

```toml
[providers.deepseek]
api_base = "https://api.deepseek.com"
api_key = "sk-..."
model = "deepseek-chat"
```

换成 GLM 标准 API（编码套餐把 `api_base` 换成
`https://open.bigmodel.cn/api/coding/paas/v4`）：

```toml
[providers.glm]
api_base = "https://open.bigmodel.cn/api/paas/v4"
api_key = "sk-..."
model = "glm-5.3"
```

思考档位是顶层键 `reasoning_effort`（`minimal`…`max`，默认 `high`）；它经 provider 级 +
模型级两层门控后才随请求发送，思考内容解析也按 provider 判定 —— 故配置带 provider 名
（`[providers.<name>]`）才完整生效。

拉不到模型列表（目录接口失败）不会卡住：agent 降级启动，用已保存的 provider / model，
必要时提示你用 `/model <provider>/<name>` 点名。

## TUI 内置命令

以 `/` 开头提交即为命令。**内置命令优先于 skill**：装一条同名 skill 不会覆盖它们
（`/skills` 里能看到 skill 清单，选中只把 `/<name> ` 填进输入框，参数自己补）。

| 命令 | 说明 |
|---|---|
| `/help [command]` | 命令索引；带命令名只显示该条 |
| `/keybind` | 完整键位表（分段：输入编辑 / 提交退出 / 滚动 / 剪贴板 / 鼠标） |
| `/status` | 当前 provider / model / 思考档位 / token 累计 / 轮数 / 消息数 / 存活时长与执行时长 / 已登录 provider / 已知 provider / context window / 会话文件 / 工具表 / skill 条数 / cwd / 沙箱状态 |
| `/skills` | 查看并选择一个 skill（回填输入框，不发请求） |
| `/copy` | 把最后一条回复的 **Markdown 原文**写入系统剪贴板 |
| `/quit` | 退出 |
| `/thinking [on\|off]` | 开关思考内容（reasoning）的显示；无参 toggle |
| `/effort [off\|minimal\|low\|medium\|high\|xhigh\|max\|default]` | 设置思考档位；`default` 清除设置，无参显示当前档位与用法 |
| `/context [tokens\|default]` | 设置当前模型的上下文窗口（接受 `131072` / `128k` / `0.5m`）；无参显示当前值与封顶后的有效值，`default` 清除覆盖 |
| `/theme [name]` | 切换配色；无参开浮层（带实时预览）。可选：`ayu-mirage`(默认) / `gruvbox-dark` / `nord` / `everforest-dark` / `solarized-dark` |
| `/model [model_name]` | 切换模型；无参开浮层 |
| `/login` | 选 provider → 填 key →（无内置 base 时）填 API base，保存凭证；也列搜索后端（`search: <name>`）填 key / URL，写 `[websearch]` 并立即生效 |
| `/logout` | 登出并清除凭证 |
| `/new` | 开新会话（旧的已落盘，可从 `/resume` 找回） |
| `/clear` | 清空对话上下文并清屏；旧会话文件保留，可从 `/resume` 找回 |
| `/resume [id]` | 无参：列出既有会话并选择；带 id：恢复指定会话 |
| `/compact` | 压缩上下文；**回合中**发出则在下一个轮边界执行。会先给一行开始提示，结束后报告估算 token 前后值 |
| `/export [path]` | 复制会话文件到 `path`；省略则等于「确认已落盘」（不会自拷贝） |
| `/sandbox [on\|off]` | 会话级关闭 / 恢复命令沙箱（不写盘）；`off` 等同 `--no-sandbox`，无参显示当前状态；只读角色 plan 不受影响；状态栏在沙箱被关时展示「沙箱关」 |
| `/<skill 目录名> [参数]` | 展开该 skill 正文再发给模型（内含 skill，正文按需加载） |

**不是命令的 `/xxx`**：命中 skill 名 ⇒ 展开该 skill 正文再发给模型；否则回一行
「未知命令」+ 命令表，不发请求。

### skill 怎么用

skill 是 `SKILL.md` 目录，启动期扫描两条根（顺序即优先级）：

```
<cwd>/.yushan/skills/<name>/SKILL.md      项目级，优先
~/.yushan/skills/<name>/SKILL.md          用户级
```

- 命令名 = **目录名**，frontmatter 的 `name` 只作显示标签；`description` 必填。
- 模型侧：`name` + `description` + **绝对路径**常驻系统提示（正文不占上下文），
  需要时才用 `read` 打开。
- 用户侧：`/<目录名> [参数]`。三条入口（TUI / `-p` / `--json`）行为一致。
- 目录只在**启动期扫一次** ⇒ 新装 skill 要重启 agent。
- skill 不入本仓：单一来源是 `JackCC/claude/skills`，软链到 `~/.yushan/skills` 即可。

## TUI 键位

`/keybind` 是正本，这里只列高频的：

| 键 | 作用 |
|---|---|
| `Enter` | 提交 |
| `Shift+Enter` / `Alt+Enter` / `Ctrl+J` | 换行（无键盘增强协议的终端用 `Ctrl+J`） |
| `Tab` | 补全浮层（输入以 `/` 开头时）；浮层内 `Tab`/`Enter` 填入、`↑↓` 选择 |
| `↑` / `↓` | 先在输入框内按视觉行移光标；到首/末行才取历史 / 滚动对话 |
| `PageUp` / `PageDown` | 翻页（一页 = 视窗高度 − 1 行） |
| `Ctrl+↑` / `Ctrl+Home` | 跳到最早消息 |
| `Ctrl+↓` / `Ctrl+End` | 跳到最新消息 |
| 滚轮 / 触控板 | 逐段滚动对话（不影响输入历史） |
| `←` / `→` | 移动输入光标（`Ctrl`/`⌥` + 方向 或 `⌥b`/`⌥f` 按词移动） |
| `Home` / `End` / `Ctrl+E` | 输入当前行的行首 / 行尾 |
| `Ctrl+A` | 全选输入框（随后 `Backspace` 清空） |
| `Ctrl+V` | 粘贴系统剪贴板（读不到时用终端的 `Ctrl+Shift+V`） |
| `Shift` + 方向键 | 扩选；端点重合即收起 |
| `Ctrl+C` | 有选区时复制；否则取消回合，**再按一次退出** |
| `Esc` | 回合中取消回合；空闲时清空输入 |
| `Ctrl+D` | 退出 |
| `Ctrl+Z` | 退回后台（`fg` 回前台；回合中也可挂起，回前台后接上） |
| `Ctrl+L` | 整屏重画（画面被外部输出冲乱时用） |
| 左键拖选（对话区） | 选中对话内容，松手即复制；`Shift`+拖选 = 终端原生选择 |

终端限制：不绑 `⌘` 组合（终端自己消费）；不绑 `⌥+↓`（Terminal.app 把它发成 `ESC[B`，与 `↓` 同形）。

## CLI 参数

```
ys-agent                          交互式 TUI（默认）
ys-agent -p [flags] <任务>         单次 print
ys-agent -j|--json [flags] <任务>  JSON 事件
ys-agent -r|--resume [<id>]        恢复会话（裸 = 列表选择）
ys-agent wt|worktree <动词> …     见下一节（动词简写 c / a / l / rm）
ys-agent worktree --help            打印 worktree 子命令帮助后退出
ys-agent s|session [list]         列出会话（每行 `<id>\t<标题>`，新的在前；短名 `s`）
ys-agent s|session --help           打印 session 子命令帮助后退出
ys-agent init                      生成 / 补齐配置文件（只补缺失键，不覆盖已有值）
ys-agent init --help               打印 init 子命令帮助后退出
ys-agent --help | -h | help       打印帮助后退出（不读凭证、不建运行时）
ys-agent --version                打印版本后退出（不读凭证、不建运行时）
```

公共 flag（短名与长名等价，值一律空格分隔，不支持组合与 `=` 形态）：

| 短名 | 长名 | 说明 |
|---|---|---|
| `-s` | `--stats` | 把背压统计摘要写到 stderr（有背压时本来也会打；`--stats` 是无条件打） |
| `-d` | `--debug` | 结构化执行日志**默认已开启**；`[logging].debug = false` 可关（旗标优先） |
| `-n` | `--no-sandbox` | 关闭命令沙箱，等价 `sandbox = "off"`；CLI 优先于 `config.toml` |
| `-c` | `--config <path>` | 指定配置文件（默认 `~/.yushan/config.toml`）；**其余落点（state / logs / sessions / fetched / bg / subagents / worktrees）随它的父目录派生**。`--config=<path>` 写法明确报错 |
| — | `--channel <name>` | 会话所属信道名（默认空） |
| `-m` | `--model <name>` | 启动期模型名；压过恢复链（resume meta / `state.toml` / `[providers.*]` 的 `model`） |
| `-a` | `--agent <name>` | 启动期指定角色；压过恢复链，不写回会话 meta |
| `-r` | `--resume <id>` | 恢复指定会话，`<id>` 是会话文件名 stem 或 **文件路径**；`--resume=<id>` 已移除 |
| `-h` | `--help` | 别名（`help` 亦同） |
| — | `--version` | 打印 `ys-agent <version>` 一行后退出；无 `-V` 别名 |
| — | `--` | 终止 flag 解析：自身不进任务文本，其后的全部 token 逐字当任务文本。**只在 `-p` / `-j` 的 flag 区生效**（`worktree create\|attach` 带 `-p` / `-j` 时同权），见下方位置规则 |

**flag 的位置规则**：

- **交互式**：`--debug` / `--resume [<id>]` 及短名 `-d` / `-r` 只看**开头**的 flag 区，两者顺序无关、可重复（last-wins）；
  碰到第一个非 flag 裸词就停止剥离；该裸词不是已知子命令（`worktree` / `wt` / `session` / `s` / `init` / `help`）则报未知参数。
  公共 flag 在 `session` / `init` / `worktree` 子命令里可放在动词前后（先剥离 flag，再判动词）。
- **`-p` / `-j`**：flag 必须紧跟在模式 flag 之后、任务文本之前。任务文本一旦开始，
  后面的 `--stats` / `-s` / `--debug` / `-d` 就是文本的一部分（`-p "任务 --debug"` 原样发给模型）。
- `--` 结束 flag 剥离且自身不进任务文本：`-p -s -- x` 是「开 stats + 任务 `x`」，
  `-p -- -s` 是「不开 stats + 任务 `-s`」。`--` 之后为空（`-p --`）按缺任务报错。
  **`worktree create|attach` 的名字参数位置不接受 `--`**（`worktree create -- x` 报未知参数 `--`）。
- `--resume` / `-r` 取**紧随其后**的 token 作为 id，但仅当它后面**还留着任务文本**；
  否则它是裸 `--resume`（列表选择），紧跟的 token 归任务。

## worktree 子命令

一个需求一棵树，树放在 `~/.yushan/worktrees/<仓库路径>/<name>/`（`[paths].worktrees` 可改，
或随 `--config <path>` 的父目录派生），
分支名 `worktree-<name>`。

```console
$ ys-agent worktree create feat-a          # 建树 + 以新树为工作区启动 TUI
$ ys-agent wt c feat-a                     # 同上（子命令与动词都可简写）
$ ys-agent worktree create -p "做个任务"    # 自动命名 + 单次执行
$ ys-agent worktree list                   # 名字<TAB>路径<TAB>分支<TAB>clean|dirty
$ ys-agent wt l                            # 同上
$ ys-agent worktree attach feat-a          # 在既有树里启动（可配 -p / -j / -r）
$ ys-agent wt a feat-a -p "继续做"
$ ys-agent worktree remove feat-a          # 删树（分支保留；脏则拒删）
$ ys-agent wt rm feat-a --force            # 显式丢弃未提交改动强删（分支仍保留）
$ ys-agent worktree --help                 # 子命令帮助（wt / help / -h 同；动词后也可）
```

`worktree` 子命令帮助支持 `worktree|wt [--help|-h|help]` 与 `worktree <动词> --help` 两种位置，
早退打印、不读凭证、不建树；`init --help` 同样打印 init 子命令帮助且不写配置。

`worktree` 可简写为 `wt`，动词 `create` / `attach` / `list` / `remove` 可分别简写为
`c` / `a` / `l` / `rm`，长短可任意混用；只做名字映射，参数与行为完全一致。
`remove` 只接受 `<name>` 与显式 `--force`（名字前后皆可）；不带 `--force` 时脏树会被 git 拒删。

- `create` 失败是**硬失败**（非零退出 + 原因 + 退路）；`attach` 失败则保留共享工作区继续启动。
- 非终端环境里 `create` 建完树就退出（不打 TUI）；要在那棵树里开会话，用 `worktree attach <name>`。
- `--resume` 会读会话 meta 里记录的工作区：没有显式 `create`/`attach` 且树还在 ⇒ 自动回到那棵树。
- 名字参数可选；首 token 以 `-` 开头即视为无名（`worktree create -p "任务"` 不会建出名为 `-p` 的树）。

## session 子命令

看过去开过哪些会话：每行 `<id>\t<标题>`，按最近活动倒序，`id` 直接可喂给 `--resume <id>`。

```console
$ ys-agent session list
2026-10-11-feat	给 bash 工具加 worktree 入参
2026-10-10-abc	解释这个仓库的架构
```

- `list` 可省：`ys-agent session` 与 `ys-agent session list` 同义。
- **短名 `s`**：`ys-agent s` / `ys-agent s list` 与长形态逐字等价，纯别名（与 `wt` 同形）。
- **清单走 stdout、说明走 stderr**（会话目录、空列表提示），所以 `ys-agent session list | cut -f1` 是干净的。
- 空目录也是 exit 0（stdout 为空），不报错。
- 不读凭证、不建 runtime、不启动 TUI；`--config <path>` 与 `[paths].sessions` 照常生效。

## 配置文件

全部用户配置与凭证都在 **`~/.yushan/config.toml`（TOML，权限 `0600`）**。
**`YUSHAN_*` 环境变量已全部删除**（设了无效）；`--config <path>` 可另指一份，
其余落点随它的父目录派生。

| 段 / 顶层键 | 作用 |
|---|---|
| `sandbox` | 命令沙箱档位 `rw` / `ro` / `off`，默认 `rw`（`--no-sandbox` 等价 `off`） |
| `reasoning_effort` | 思考档位 `minimal`…`max`，默认 `high`；经 provider 级 + 模型级两层门控后才随请求发送（GLM 还会折叠到该代际接受的档位） |
| `memory` | 记忆开关，布尔，默认 `false` |
| `follow_up_on_commit` / `max_rounds` / `max_turn_duration_secs` / `context_cap_tokens` | 回合与预算类标量（默认 `false` / 不设上限 / `172800` / `500000`） |
| `batch_nudge_at_tool_calls` / `soft_round_advice_at` / `stream_interrupt_retries` | 提醒阈值与流中断重试（默认 `12` / `60` / `2`） |
| `[providers.<name>]` | 凭证：`api_base` / `api_key` / `model`（`/login` 写这里） |
| `[paths]` | 落点覆盖（只收绝对路径）：`logs` / `sessions` / `fetched` / `bg` / `subagents` / `worktrees`，缺省同下面「文件与目录」 |
| `[logging]` | `debug`（默认 `true`，`--debug` 旗标优先）、`debug_args`（`none` / `head` / `full`，默认 `head`；脱敏在所有档位生效） |
| `[runtime]` | `channel_capacity`（默认 1024，下限 16）、`worker_threads`（缺省 = `min(核数, 8)`）、`result_budget_bytes`（默认 16384） |
| `[context_window]` | 键是模型名，值是该模型的上下文窗口（`/context` 也写这里） |
| `[compaction]` | `trigger_ratio` / `keep_ratio` 压缩比例 |
| `[model_retry]` | `max_attempts` / `base_delay_ms` / `max_delay_ms` |
| `[model_timeout]` | `connect_secs` / `idle_secs` |
| `[websearch]` | 搜索后端：`tavily_key` / `yuanbao_key` / `deepseek_key`；月度上限：`tavily_monthly_limit`（缺省 1000）/ `yuanbao_monthly_limit`（缺省 0 = 不限，免费 2000 次后 4 元/1000 次）/ `deepseek_monthly_limit`（缺省 0 = 不限，5 元/1000 次），`0` = 不限 |

- **未知段 / 键原样保留**（如 `[mcpServers.*]`），注释也保留（`toml_edit` 单键编辑）。
- 一条非法值只丢弃该条并记一行日志，不会让整份配置失效。
- 旧 `config.json` / `auth.json` 首次启动自动迁成 `config.toml`（凭证进 `[providers.<name>]`），
  旧文件改名为 `*.json.bak`（已有备份则加时间戳）；`.toml` 已存在就跳过。

### 生成与补齐：`ys-agent init`

首次使用（或想补齐可配置项）时跑 `ys-agent init`；**默认启动流程不会自己生成配置文件**。

```console
$ ys-agent init                    # 写 ~/.yushan/config.toml（0600）
$ ys-agent init --config /tmp/x/config.toml
```

它做两件事：

- **文件不存在**：写出模板——`[websearch]` 三个空 key（`tavily_key` / `yuanbao_key` / `deepseek_key`，空串 = 未配置、
  行为与缺键等价，补上任意一个即可用 websearch），其余每一项可配置项都以注释行列出（`# key = 默认值`，
  取消行首 `#` 即生效）。模板的默认值取自代码常量，不是手抄。
- **文件已存在**：只补缺失的 `[websearch]` 键 + 缺失的可选项注释行，**绝不覆盖已有值**；
  已有注释、键序、未知段（如 `[mcpServers.*]`）一律保留。这是 `toml_edit` 单键编辑，
  并重新生成 `# >>> yushan init … # <<< yushan init` 注释块（因此反复跑逐字节稳定，没有任何改动时不写盘）。
- 现有文件不是合法 TOML ⇒ 报错退出，**一字不改**；无凭证环境也能跑（不读凭证、不建 runtime）。

搜索后端**全部走 `~/.yushan/config.toml` 的 `[websearch]` 段**（`/login` 也能配）：

```toml
[websearch]
tavily_key = "tvly-…"
yuanbao_key = "…"
deepseek_key = "sk-…"
# 月度上限（UTC 自然月；0 = 不限；缺省 1000 / 0 / 0）
# tavily_monthly_limit = 1000
# yuanbao_monthly_limit = 0
# deepseek_monthly_limit = 0
```

月度用量与 429 冷却记在同目录的 **`websearch-quota.json`**（0600）；超限跳过那家、继续链上的下一家
（tavily 免费 1000 次用尽落元宝；元宝免费 2000 次用尽后继续用 4 元/1000 次的元宝，而非更贵的
5 元/1000 次 DeepSeek）。`websearch` 工具可选 `backend` 参数（`tavily` / `yuanbao` / `deepseek`）
指定只打一家；结果尾部 `[成本/引擎：…]` 行给各家免费剩余与单价，效果不好可用 `backend` 换一家；
`/status` 的 `websearch` 行显示本月用量。

各自配置才进链，彼此独立、不互斥；一个都没配时 `websearch` 仍留在工具表里，
调用期返回明确的「未配置后端」错误（工具面恒定，不会时有时无）。

**没有环境变量面**：配置只读 `config.toml` 与 CLI 旗标（`--config` / `--model` /
`--channel` / `--debug` / `--no-sandbox`）。只有基准 / 测试工具用 `YUSHAN_BENCH_*`（`YUSHAN_BENCH_REPEATS` /
`ONLY` / `TIMEOUT_SECS` / `CLEAN` / `HEAVY` / `PROTOCOL` / `BASE` / `OUT` / `API_BASE` / `API_KEY` / `MODEL`）与
`YUSHAN_BASELINE_BIN`，它们不是产品配置。

skill 走固定扫描根：`<cwd>/.yushan/skills` + `~/.yushan/skills`。

## 上下文窗口从哪来

窗口决定压缩何时触发，算错了只会静默变差（不会报错），故解析顺序固定为五级，前者压过后者：

| 级 | 来源 | 怎么用 |
|---|---|---|
| ① | 用户覆盖 | `/context <tokens>` 运行中设；或手写 `~/.yushan/config.toml` 的 `[context_window]` |
| ② | provider 目录 | `/v1/models` 里厂商自己报的 `context_window` / `context_length` |
| ③ | 内置模型表 | 少数目录报不出窗口的模型（如部分 MiniMax） |
| ④ | provider 兜底 | 本地服务按 128K（`strata`），而非全局默认 1M |
| ⑤ | 全局默认 | 1,000,000 |

另有 `context_cap_tokens`（默认 500,000）只封顶**有效值**，不影响声明值；
两者不等时 `/context` 与 `/status` 显示 `200k / 1M (capped)`。

没拿到窗口就登录时，`/login` 会明说它在猜（`assume 1000000`）并提示用 `/context` 改。

## 文件与目录

```
~/.yushan/
├── config.toml       全部用户配置与凭证（0600）：[providers.*] / [paths] / [websearch] 等
├── state.toml        跨启动状态（0600，独立于 config.toml）：last_active_provider / last_active_model / theme
├── sessions/         会话 *.jsonl（会话 id = 文件名 stem，--resume 用它）
├── logs/             debug-<pid>-<ts>.jsonl（默认保留 7 天，启动期清理超龄）
├── skills/           用户级 skill
├── worktrees/        受管 git 工作树
├── subagents/        子 agent 产物
└── fetched/          webfetch 抓取落盘
```

旧的 `config.json` / `auth.json` / `state.json` 在首次启动时自动迁移（配置与凭证进 `config.toml`、
状态进 `state.toml`），原名改存 `*.json.bak`；`--config <path>` 时上述落点随父目录派生。

会话文件是 JSONL，`/export` 就是复制它。退出时 stderr 打两行，可直接用于恢复：

```
session: 2026-10-10-abc
worktree: feat-a
```

## 退出码与输出约定

`-p` / `--json` 一次性模式的退出码分三档（`single_turn_exit_code`）：

| stop reason | 退出码 | 含义 |
|---|---|---|
| `Completed` / `MaxRounds` / `Truncated` | `0` | 有可交差的输出 |
| `Cancelled`（墙钟预算用尽或 `SIGTERM`）、`NoOutput`（模型没给出可见内容） | `75` | 被中断 / 无所出 —— **可重试** |
| `Failed`（provider 侧故障） | `1` | **不可重试**，直接重试只会重现 |

`75` 取 `EX_TEMPFAIL`：调用方可据此把「重试」与「报警」分开；只按 `!= 0` 判断的
调用方不受影响。

**`--json` 的首行是会话记录**，先于任何 `Envelope`：

```json
{"type":"session","id":"2026-10-10-abc"}
```

拿到 id 就能用 `--resume <id>` 续跑；该行只在 `--json` 出现（`-p` 的 stdout 只放正文），
且内存会话（不落盘）不输出。`SIGTERM` 不会直接杀进程：它等同一次预算到点，
回合在轮边界以 `Cancelled` 收场，随后照常收尾（后台进程组、debug 尾部）并退出 `75`。

**stdout 只放数据**：`-p` 放正文（`RunFinished` 时一次写出，失败回合零输出），
`--json` 放首行会话记录 + 逐行 `Envelope`。
启动提示、最后一条回复的排版、背压统计、错误说明**全部走 stderr**，所以
`ys-agent --json "..." > events.jsonl` 是干净的。

`--json` 除首行会话记录外，每一行是 `{"source","turn","event"}`，`event` 是 `AgentEvent`
（`RoundStarted` / `ModelTextDelta` / `ToolCall` / `ToolResult` / `RoundUsage` /
`RunFinished` / `RunFailed` / `ContextCompacted` …）。

## 常见问题

**「没有可用模型」/ 一发请求就报未配置**
没登录或没选模型。TUI 里 `/login`（可带 `(no model)` 启动去修），
或用 `--config <path>` 指一份已写好的配置，或直接写 `[providers.<name>]`
（`api_base` / `api_key` / `model`，见[配置文件](#配置文件)）。
一次性模式（`-p` / `--json`）没有后续输入窗口，**缺模型直接非零退出**并把原因写到 stderr。
空模型名不会被当成「随便挑一个」。

**新装的 skill 看不到**
skill 目录只在启动期扫一次，重启 agent；再用 `/skills` 或 `/help` 确认。也检查
`description` 是否为空（空则整条不加载）。

**`websearch` 报未配置后端**
配上任意一个搜索后端（见[配置文件](#配置文件)，或 TUI 里 `/login` 选 `search: <name>`）。提示是**调用期**返回的错误结果，
工具本身一直在表里（工具面恒定）；重启后提示也会在启动期出现。

**TUI 里粘贴不生效**
`Ctrl+V` 靠本机工具读剪贴板（`wl-paste` / `xsel` / `xclip` / `pbpaste`）；没装或 SSH 远端时读不到，
用终端自己的 `Ctrl+Shift+V`。复制方向上 `Ctrl+C` / 拖选会**同时**走本机工具和 OSC 52。

**想给 agent 做脚本化集成**
用 `--json` 吃事件流，不要解析 `-p` 的 stdout（那是给人看的正文文本）。
需要稳定契约时读 [`docs/architecture.md`](../../docs/architecture.md) 的事件一节。
