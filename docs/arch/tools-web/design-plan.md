# tools-web（`websearch` / `webfetch`）设计计划

> 决策依据：`docs/arch/tools-web/design.md`（融合方案，**已整篇重写、无内部矛盾**）+ `review.md`（两轮 R1–R12 / N1–N13，全部处置）+ `docs/adr/0016-web-tools-design.md`。
> 本文不重新讨论取舍，只把既定设计落成可执行的任务划分。

## 背景

**当前状态**：coding agent 有 7 个工具（read/write/edit/bash/grep/find/ls），**全是本地的** —— 模型无法获取仓库外的信息（API 文档、报错含义、库用法）。

**为什么现在做**：设计链已闭环（context → design → review×2 → ADR）；**唯一的放行门槛已清** —— `htmd 0.5.x` 的 `skip_tags` 经官方 README 断言确认**移除整个子树**（`<script>x</script>` → `""`），`convert(&str) -> Result<String>` 整块输入，与设计一致。

**预期结果**：模型能搜网页；能把网页抓成 Markdown **落到本地文件**并 `read`/`grep` 它；且**调用链确定、降级行为可见**。

## 设计

**落点**：新 crate `adapters/tools-web`（8 个源文件）。`adapters/tools-basic` **保持无网络**（crate 边界强制）。

**与 app 的接缝**（唯一签名变化）：
```rust
pub fn build_tools(workspace: &Path, web: WebConfig) -> (Vec<Box<dyn Tool>>, Option<String>)
```

**六条承重约束**（细节见 `docs/arch/tools-web/design.md`）：
1. **落盘目录四档**（`YUSHAN_FETCHED_DIR` → `~/.yushan/fetched` → `temp_dir()/yushan-fetched-<pid>` → 不落盘）；解析结果是 `enum FetchedDir`（**带档位**）；**清理只对 `Primary` 生效**（用户给的 `Override` 只写不删）；**绝不产生相对路径**。
2. **落盘文件前 2 行**是警示 + Source URL，**且头算进 `head()` 计数** → `offset` 与文件行号 1:1 对齐、`read` 也可看到警示。
3. **链确定**：启动期构造一次并冻结；顺序只由 `const TABLE` 决定；**无动态选择、无并行竞速**；用了非第一顺位要在结果里明说。
4. **预算**：`CHAIN_BUDGET=30s` / `MIN_SLICE=8s` / `FETCH_BUDGET=30s` / `CONNECT_TIMEOUT=5s` / **不设 client 级总超时**；`remaining < MIN_SLICE` → 不试，否则 `slice = min(remaining, max(MIN_SLICE, remaining/left))`。
5. **降级只认错误/限额，空结果不降级**；全失败逐条列理由（与链同序）。
6. **SSRF 只作用于模型给的 URL，绝不作用于配置里的后端地址**（自建 SearXNG 常在 `127.0.0.1`）；`allow_loopback` 是构造参数，**没有任何 env 能打开**。

## 涉及文件

- **新增**：`adapters/tools-web/{Cargo.toml, src/{lib,guard,net,convert,store,backends,search,fetch}.rs}`、`tests/{common/mod.rs, contracts.rs, harvest.rs, fixtures/*, golden/*.html}`、`crates/ys-tool/src/notice.rs`
- **修改**：`Cargo.toml`（workspace members）、`crates/ys-tool/src/lib.rs`、`adapters/tools-basic/src/{lib,grep,find,ls}.rs`、`apps/coding-agent/{Cargo.toml, src/{toolset,prompt,main}.rs}`

## 测试策略

### 测试合同（与用户签字确认，Phase 3 审查依据）

| # | 需求 | 验收方法 | 优先级 |
|---|---|---|---|
| **S1** | crate 骨架 + 依赖 | `cargo build -p ys-tools-web`；`cargo tree -p ys-tools-web` **无 `regex`**；不引第二套 TLS（**不加 `rustls-tls`**） | 必测 |
| **S2** | `vet_url` SSRF | 单测 URL 表：`file://`、`user:pass@`、`localhost`、`127.0.0.1`、`169.254.169.254`、`10.0.0.1`、`::1`、`*.local`、单标签、**`::ffff:127.0.0.1`** 全拒；正常 URL 过。变异：删任一分支 → 红 | 必测 |
| **S2b** | 守卫**不误伤自建后端** | **一对**测试：`webfetch` 拒 `127.0.0.1`；`websearch` 在 `YUSHAN_SEARCH_SEARXNG_URL=http://127.0.0.1:PORT` 下**正常** | 必测 |
| **S3** | `fetch_capped` | 本地假服务器：超时；**redirect 每跳重跑 vet**（302 → `127.0.0.1` 被拒）；`Content-Length: 4GiB` **不预分配**；越界即停**不排空** | 必测 |
| **S4** | `convert` + golden | `skip_tags` **移除子树**（`<script>x</script>` → `""`）；5 类真实页面：nav/script 消失、正文完整、无 mojibake | 必测 |
| **S5** | 落盘目录 + 清理 | 四档解析（无 HOME / 只读 HOME → temp；全不可用 → `None`）；**结果必为绝对路径**；tmp 名唯一；**`sweep` 只清 `Primary`、不碰 `Override`** | 必测 |
| **S6** | `backends` mapper | fixtures 三态（`_ok`/`_empty`/`_error`）→ 纯函数断言；未知/缺/`null`/非对象字段**不 panic**；**SearXNG `200+text/html` → `Err`**。变异：改字段名一字母 → 红 | 必测 |
| **S7** | 链 + 预算 | 假后端 A 挂/B 成功 → 用 B 且 notice 含 A 的理由；**A 空则停**（B 记录数为 0）；3 挂起 + `budget=400ms` → 全跳过且总耗时 <1s；**被尝试的后端 ≥8s**；中止在链中途立刻返回 | 必测 |
| **S8** | `WebFetchTool` | 重定向回显最终 URL；body 超 5MiB → notice；二进制 → 明确错误结果（不落盘）；charset 非 UTF-8 → notice；**落盘后 workspace 逐文件不变** | 必测 |
| **S8b** | **跨工具契约** | webfetch 返回的**绝对路径**喂 `ReadTool` → `read offset=N` 与文件行号对齐；顺带钉死「`read` 能穿透绝对路径」 | 必测 |
| **S9** | `WebConfig` | `from_env` 的 env 表；`offline`/`with_client` 可用；**无任何配置时 `degraded_hint` 为 `Some`**（否则链空会静默失败） | 必测 |
| **S10** | `append_notices` 上提 | `tools-basic` 三种工具输出**逐字节不变**（既有测试是锚点） | 必测 |
| **S11** | app 侧 22 处连锁 | `cargo test -p ys-coding-agent` 全绿；9 工具 + 顺序 + 穿透 `agent.tool_names()`；**两条 hint 都出现**；`no_hint_when_both_backends_present` 用**确定性 `WebConfig`**；prompt 两个 snippet 的逐字断言 | 必测 |
| **S11b** | **`sessions_dir` bug** | 无 HOME 时**结果必须是绝对路径**（不落进仓库）+ 回归测试 | 必测 |
| **S12** | 契约测试套 | `tests/contracts.rs` 全绿（工具数/顺序、env 名快照、落盘命名形状、offset 对齐、绝对路径、清理不碰 Override） | 必测 |
| **S13** | 不 print 守卫 | `tools-web` 源码扫描无 `println!`/`eprintln!`/`dbg!` | 必测 |
| **S14** | harvest（真实响应） | 每后端一个 `#[ignore]` 测试，有 key 时打真实端点 → 写 fixture；**写盘前断言 key 不出现在响应里** | **MANUAL_ACK_REQUIRED** |
| **G** | 全局 | `cargo test --workspace` 全绿（基线 **513** + 新增）；`cargo clippy --all-targets` **不新增** warning；`cargo fmt --check` | 必测 |

### 测试框架与命令

- 单元测试：`cargo test -p ys-tools-web` / `-p ys-tool` / `-p ys-tools-basic` / `-p ys-coding-agent`
- 集成/契约：`cargo test -p ys-tools-web --test contracts`
- 真实响应（人工）：`cargo test -p ys-tools-web --test harvest -- --ignored --nocapture`（需 key）
- 全量：`cargo test --workspace`；Lint：`cargo clippy --all-targets`；格式：`cargo fmt --all -- --check`

> 变异验证：`cargo-mutants` 未安装 → 每条变异以**断言该属性的测试**落地，注入动作需一次人工步骤（与切片一同规）。

## 波及文档

- `AGENTS.md`（`CLAUDE.md`）：工具清单（7→9）、测试计数、ADR 索引
- `docs/design.md` §10「默认工具」表：补 web 工具
- `docs/arch/search-tools/final.md`：补「切片二已落地」的指针
- 新建 `docs/design-final/web-tools.md`（as-built）

## 风险与注意事项

1. **`no_hint_when_both_backends_present`（`toolset.rs:223-235`）最易踩**：`assert_eq!(hint, None)` 会被 web hint 合并打破 → 测试必须改用**确定性 `WebConfig`**（`with_client`/`offline`），否则在无搜索配置的机器上必红。
2. **测试面很可能大于生产面**（SSRF 表 / 编码 / 预算切片 / 静默失败 / fixture 三态 / 假服务器护栏）—— 无 CI + 单人，**最需预留时间**。
3. **假服务器不能复用** `stream_usage_fallback.rs` 的 `MockServer`（文件内私有且**无超时**）→ 新写一份（脚本化应答 + delay + **超时护栏**）。
4. **`test_support` 跨 crate 不可见**（`#[cfg(test)] pub(crate)`）→ `tools-web` 的测试助手**照抄**（`test_dir`/`ctx`/`guarded`）。
5. **`htmd::convert` 返回 `Result`** —— 失败路径要有明确处置（倾向：`is_error` 结果 + notice，不静默返回原始 HTML）。
6. **工具数 7→9 每轮固定 +60~120 token** —— 净负外部性，已在 ADR 记录。
