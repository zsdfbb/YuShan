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

运行时只负责一次 Agent Turn 所需的能力：模型调用、消息状态、工具调用循环、事件流。审批、权限、多租户安全由上层负责；OS 级命令沙箱内置在 [`crates/ys-seabox`](crates/ys-seabox)（独立可发布，Cargo feature 隔离，纯 runtime 构建可不带它）。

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

<details>
<summary><b>怎么测的（可以自己复现）</b></summary>

同一台机器（Ryzen 9 7945HX，Linux 7.0），每个 CLI 在伪终端里起来，等 6 秒，按进程名把相关进程的 `VmRSS` 加起来，每种跑 3 遍取范围：

```console
$ python3 scripts/audit.py ram --rounds 3 -v
```

脚本处理了辅助进程脱离进程树（Codex 的 `app-server` 挂到 systemd 下）与进程名边界（`pi` 会撞上 `pipewire`）两个坑。

</details>

## 特点

- **依赖单向**：14 个 `ys-*` crate 按层组合，渲染层 `ys-tui-coding` 不依赖 `ys-runtime`，由 `Cargo.toml` 编译期强制；分层与信道见 [`docs/architecture.md`](docs/architecture.md)。
- **可替换**：模型后端、工具集、界面都是可插拔的 crate；不想要 TUI 就用 `--json` 自己消费事件流。
- **默认带沙箱**：`bash` / `bash_bg` / `grep` / `find` 的子进程默认跑在 OS 级沙箱里（Linux Landlock + seccomp + namespace / macOS Seatbelt），越界由内核拒绝，不需要 Docker。

## 快速开始

需要 Rust 1.88+（edition 2024）；Ubuntu 另需 `build-essential pkg-config libssl-dev`。

```console
$ git clone https://github.com/zsdfbb/YuShan.git && cd YuShan
$ ./scripts/install.sh                  # 构建 release，装到 ~/.local/bin
$ ys-agent
```

`--dry-run` 只看计划，`--uninstall` 只删二进制、不动 `~/.yushan`；升级用 `git pull && ./scripts/install.sh`，装齐两个二进制用 `./scripts/install.sh all`。

首次启动在界面里输入 `/login` 选 provider 并填 key；不想开界面就 `ys-agent -p "这个项目是做什么的"`。配置在 `~/.yushan/config.toml`（0600），`ys-agent init` 可生成带注释的完整模板（已存在则只补缺失键）；环境变量直连已全部删除，`--config <path>` 可换配置文件。

## 模型后端

调用走 OpenAI 兼容面（`<base>/chat/completions`），`/login` 内置 `deepseek` / `glm` / `glm-coding` / `minimax` / `mimo` / `opencode-go` / `zen` / `strata`（本机 [Strata](https://github.com/Niko1221/Strata)，key 可选）/ `custom`，各家方言由 `ProviderCompat` 描述。也可直接写配置：

```toml
[providers.deepseek]
api_base = "https://api.deepseek.com"
api_key = "sk-..."
model = "deepseek-chat"
```

各 provider 的端点与实测契约见 [`apps/ys-agent/README.md`](apps/ys-agent/README.md) 和 [`docs/design-final/`](docs/design-final/)。

## 从手机微信驱动

`ys-weixin-channel` 把手机微信（ClawBot 插件）接到本机 agent：长轮询收消息，`spawn` 一个 `ys-agent --json`，把结果降级成纯文本分批发回。

```console
$ ./scripts/install.sh weixin-channel
$ ys-weixin-channel login               # 终端画二维码，手机扫码
$ ys-weixin-channel run                 # 以后再启动用这个
```

默认不校验白名单、入站媒体落盘后把路径拼进 prompt、桥每次 spawn 都带 `--no-sandbox`、`/shell` 默认关闭。需要微信 8.0.70+ 并启用 ClawBot 插件，仅 Unix；详见 [`apps/weixin-channel/README.md`](apps/weixin-channel/README.md)。

## 能做什么

- **工具**：17 个（11 基础 + `bash_bg` + 4 个 subagent + `todo`），开跨会话记忆再 +`remember`；搜索后端可配 Tavily / DeepSeek / 元宝。
- **子 agent 与自定义角色**：异步派发、结果回来自动续一轮；`.yushan/agents/<name>/AGENT.md` 定义可切为主 agent 或子 agent；`.yushan/skills` 放 `SKILL.md` 按需加载。
- **会话与命令**：TUI / `-p` / `--json` 三种模式，`--resume`、`/new`、`/compact`、`/export`、`/goal`、`/loop`、`/model`、`/theme`、git worktree 等；完整清单与键位见 [`apps/ys-agent/README.md`](apps/ys-agent/README.md)。

## 目录与开发

```
crates/      运行时核心，14 个 ys-* crate（含可独立发布的 ys-seabox）
adapters/    可选的模型和工具实现（openai-compatible / basic / web / todo / memory）
apps/        可执行程序（ys-agent / ys-weixin-channel）
docs/        设计、决策记录、现状文档
```

```console
$ ./scripts/install.sh hooks   # 装 pre-push 钩子（clone 后跑一次）
$ ./scripts/cargo-build.sh     # 构建（别直接用 cargo build，有增量垃圾清理）
$ ./scripts/par-test.sh        # 全量测试（跨二进制并行，必须用它）
$ ./scripts/verify.sh          # 完整门：测试 + 变异测试
```

| 想看什么 | 去哪 |
|---|---|
| CLI / 内置命令 / 键位 / 配置键 | [`apps/ys-agent/README.md`](apps/ys-agent/README.md) |
| 约定与硬性约束 | [`AGENTS.md`](AGENTS.md) |
| 架构（分层 / 信道 / 时序 / 数据流） | [`docs/architecture.md`](docs/architecture.md) |
| 当前实现形态（含与设计的分歧） | [`docs/design-final/`](docs/design-final/) |
| 决策原因 / 未完成项 / 贡献方式 | [`docs/adr/`](docs/adr/) / [`docs/TODO.md`](docs/TODO.md) / [`CONTRIBUTING.md`](CONTRIBUTING.md) |

`v0.0.2`，接口还会动；核心循环和 CLI 已能日常使用。skill 不入本仓，单一来源是 `JackCC/claude/skills`。

## License

[MIT](LICENSE)
