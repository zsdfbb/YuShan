# YuShan · 嵛山

<p align="center">
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
  <img alt="Rust" src="https://img.shields.io/badge/rust-1.88%2B-orange.svg">
</p>

一个用 Rust 写的 agent 运行时，附一个能直接用的命令行 agent `ys-agent`：单文件 10 MB，常驻 23 MiB，不需要 Node / JVM / Python。

```console
$ ys-agent                       # 交互界面
$ ys-agent -p "解释这个仓库"      # 一次性输出
$ ys-agent --json "跑一遍测试"    # 事件流，给别的程序吃
```

## 这是什么

运行时负责一次 Agent Turn 所需的能力：模型调用、消息状态、工具调用循环、事件流，以及可组合的安全组件（OS 级命令沙箱 [`crates/ys-seabox`](crates/ys-seabox)、审批处理器与权限门）。OS 层的强制点（内核沙箱、工具调用前的审批门）由本仓实现；策略来源、多租户安全与业务级隔离由上层负责。默认档位面向本地个人使用，可按场景组合成更严格的企业协作档。`ys-seabox` 独立可发布，Cargo feature 隔离，纯 runtime 构建可不带它。

`ys-agent` 是用这套运行时组装的 CLI：TUI、文件与 shell 工具（默认受限沙箱）、联网搜索、子 agent、自定义角色、skill。用法见 [`apps/ys-agent/README.md`](apps/ys-agent/README.md)。

## 内存占用

同一台机器上，各家 CLI 启动到空闲界面后的常驻内存（RSS 合计，含子进程，不含模型调用）：

| 项目 | 常驻 | 是 YuShan 的 | 进程数 | 技术栈 |
|---|---|---|---|---|
| **YuShan** | **23 MiB** | **1×** | 1 | Rust |
| codewhale | 132–169 MiB | 6–7× | 3 | Rust |
| Pi | 142–145 MiB | 6× | 1 | TypeScript |
| Claude Code | 262–263 MiB | 11× | 1 | TypeScript |
| Codex CLI | 349–357 MiB | 15× | 4–5 | Rust + Node |
| OpenCode | 820–849 MiB | 36–37× | 1 | TypeScript |

这张表只说明一件事：光跑一个 agent 循环，不需要几百兆内存。

## 特点

- **派活能给子 agent 换模型**：粗活派给便宜的模型、复核派给强的，主 agent 自己的模型不受影响。
- **TUI 直接渲染 Markdown**：回答里的标题、列表、代码块、表格按排版画出来；窄窗口放不下的表格退回原文，而不是画坏。
- **自带命令沙箱**：跑命令、搜文件这类工具默认关在系统级沙箱里，越界由内核直接拒绝，不用装 Docker。Linux（Landlock + seccomp）、macOS（Seatbelt）、Windows（AppContainer + Job Object）三平台都有后端。
- **事件流能当接口用**：`--json` 一行一件地把发生的事报出来；退出码区分「能重试」和「重试也没用」，方便被别的程序调用。
- **模型后端可换**：内置八家服务商的登录入口（deepseek / minimax / opencode-go / zen / glm / glm-coding / mimo / strata），各家接口差异已处理；另有 `custom` 直接指向自己的服务。
- **轻**：单个可执行文件约 10 MB，空转 23 MiB，不需要 Node / JVM / Python（见上表）。
- **各部分可拆开用**：模型、工具、界面都能单独替换，不想要界面就用事件流自己接。

## 快速开始

需要 Rust 1.88+（edition 2024）。Ubuntu / Debian 上 `build-essential`、`pkg-config`、`libssl-dev`
缺了会由安装脚本自己 `apt-get install`（`--no-deps` 关掉，别的发行版只给命令）；
`ripgrep` / `fd-find` / `tesseract-ocr` 这类可选运行期包缺了只降级（搜索回落 POSIX、`ocr` 不可用），
默认只列缺口，要顺带装就加 `--optional-deps`。

```console
$ git clone https://github.com/zsdfbb/YuShan.git && cd YuShan
$ ./scripts/install.sh                  # 构建 release，装到 ~/.local/bin
$ ys-agent
```

Windows（PowerShell / cmd，不需要 WSL；需装 MSVC 链接器，缺时跑 `winget install Microsoft.VisualStudio.2022.BuildTools`）：

```console
> .\scripts\install.cmd                  # 构建 release + 安装 + 写进用户 PATH
> ys-agent
```

`--dry-run` 只看计划，`--uninstall` 只删二进制、不动 `~/.yushan`；升级用 `git pull && ./scripts/install.sh`，装齐两个二进制用 `./scripts/install.sh all`。
Windows 侧对应 `install.cmd`（同名开关写 `-DryRun` / `-Uninstall` / `-Dest`），细节见 [`docs/arch/windows/final.md`](docs/arch/windows/final.md)。

首次启动在界面里输入 `/login` 选 provider 并填 key；不想开界面就 `ys-agent -p "这个项目是做什么的"`。配置在 `~/.yushan/config.toml`（0600），`ys-agent init` 可生成带注释的完整模板（已存在则只补缺失键）；消除环境变量直连，`--config <path>` 可换配置文件。

## 模型后端

调用走 OpenAI 兼容面（`<base>/chat/completions`），`/login` 内置 `deepseek` / `glm` / `glm-coding` / `minimax` / `mimo` / `opencode-go` / `zen` / `strata`（本机 [Strata](https://github.com/Niko1221/Strata)，key 可选）/ `custom`，各家方言由 `ProviderCompat` 描述。也可直接写配置：

```toml
[providers.deepseek]
api_base = "https://api.deepseek.com"
api_key = "sk-..."
model = "deepseek-chat"
```

各 provider 的端点与实测契约见 [`apps/ys-agent/README.md`](apps/ys-agent/README.md) 和 [`docs/arch/`](docs/arch/) 下各需求的 `final.md`。

`/model` 可以在下一次提问前换模型，从下一个提问生效；同一回合内不会中途换。

## 从手机微信驱动

`ys-weixin-channel` 把手机微信（ClawBot 插件）接到本机 agent：长轮询收消息，`spawn` 一个 `ys-agent --json`，把结果降级成纯文本分批发回。

```console
$ ./scripts/install.sh weixin-channel
$ ys-weixin-channel login               # 终端画二维码，手机扫码
$ ys-weixin-channel run                 # 以后再启动用这个
```

默认不校验白名单、入站媒体落盘后把路径拼进 prompt、桥每次 spawn 都带 `--no-sandbox`、`/shell` 默认关闭。需要微信 8.0.70+ 并启用 ClawBot 插件；详见 [`apps/weixin-channel/README.md`](apps/weixin-channel/README.md)。

## 能做什么

- **工具**：读写文件、跑命令（含后台）、搜文件与内容、联网搜索与抓取、子 agent、任务清单、跨会话记忆；搜索后端可配 Tavily / DeepSeek / 元宝。
- **子 agent 与自定义角色**：异步派发，结果回来自动续一轮；派活时可以指定它用哪个模型、扮演什么角色（通用、只读调查，或在 `.yushan/agents/<name>/AGENT.md` 里自定义）；能看见谁在跑、能给还在跑的子 agent 补一句约束、也能等它全干完再继续。
- **会话与命令**：TUI / `-p` / `--json` 三种模式，`--resume`、`/new`、`/compact`、`/export`、`/goal`、`/loop`、`/model`、`/theme`、git worktree 等；完整清单与键位见 [`apps/ys-agent/README.md`](apps/ys-agent/README.md)。

## 目录与开发

```
crates/      运行时核心，14 个 ys-* crate（含可独立发布的 ys-seabox）
adapters/    可选的模型和工具实现（openai-compatible / basic / web / todo / memory）
apps/        可执行程序（ys-agent / ys-weixin-channel）
docs/        设计、决策记录、现状文档
```

想改代码？构建、测试与约定在 [`CONTRIBUTING.md`](CONTRIBUTING.md) 和 [`AGENTS.md`](AGENTS.md)（后者是给编程 agent 的简版上下文）。

| 想看什么 | 去哪 |
|---|---|
| CLI / 内置命令 / 键位 / 配置键 | [`apps/ys-agent/README.md`](apps/ys-agent/README.md) |
| 约定与硬性约束 | [`AGENTS.md`](AGENTS.md) |
| 最高原则（P1 权限 / P2 组件化 / P3 省资源） | [`docs/principles.md`](docs/principles.md) |
| 架构骨架（组件化 / 安全 / 资源控制 + 运行时主干） | [`docs/architecture.md`](docs/architecture.md) |
| 设计契约与当前主要现实设计 | [`docs/design.md`](docs/design.md) |
| 当前实现形态（一个需求一份 `final.md`） | [`docs/arch/`](docs/arch/)（先读 [`docs/arch/README.md`](docs/arch/README.md)） |
| 未完成项 | [`docs/TODO.md`](docs/TODO.md) |
| 决策原因 / 贡献方式 | [`docs/adr/`](docs/adr/) / [`CONTRIBUTING.md`](CONTRIBUTING.md) |

## 现状与已知缺口

`v0.0.2`，接口还会动；核心循环和 CLI 已能日常使用，三平台（Linux / macOS / Windows）均已实测。

已知缺口（台账在 [`docs/TODO.md`](docs/TODO.md)）：

- 凭据拒绝清单只在 macOS 生效，Linux 与 Windows 都没有。
- 网络隔离缺粒度：Linux / macOS 默认放通，Windows 不开 `internetClient` 能力即断网，但三平台都不能按端口控。
- Windows 的沙箱配置面只有库 API，没有 `--windows-*` 参数；`sandbox_applicable()` 的真探测也没接上。

## License

[MIT](LICENSE)
