# search 引擎成本分档与模型自主换引擎 — 执行计划

> 设计：`docs/arch/search-engine-auto-selection/design.md`；编排：`full`。
> 本仓无 `scripts/init-workflow.sh` / `baseline.sh` / `check-dag.sh` / `archive.sh`，按项目实际脚本（`cargo-build.sh` / `par-test.sh` / `mutation.py`）执行等价核验。

## 单元

| U | 不变量 | 文件 | deps | 验证命令 |
|---|---|---|---|---|
| U1 | M1/M2/M3/M5：`TABLE` 增 `free_limit`/`price_per_1k` 派生 `FREE_LIMIT_SPECS`，元宝缺省 `cap = None`，Tavily 仍 `Some(1000)` | `adapters/tools-web/src/{backends,lib}.rs`, `adapters/tools-web/tests/contracts.rs`, `adapters/tools-web/src/backends.rs` 单测 | — | `./scripts/par-test.sh` |
| U2 | M4/M6：`description` 补静态成本句，`render_chain_outcome` 追加 `[成本/引擎]` 行 | `adapters/tools-web/src/search.rs`, `adapters/tools-web/tests/tools.rs` | U1 | `./scripts/par-test.sh` |
| U3 | M5：`/status` 用量行显示免费额度与单价；init/help/README/design-final 同步缺省 `1000 / 0 / 0` 与免费档；工具表指纹锚同步 | `apps/ys-agent/src/{view,init,help,toolset}.rs`, `crates/ys-tui-coding/src/{view,commands}.rs`, `apps/ys-agent/README.md`, `docs/design-final/{tools-web,config-toml,coding-agent-tui}.md` | U1,U2 | `./scripts/par-test.sh` |

## 执行顺序

U1 → U2 → U3（文件集部分相交，串行执行；orchestrator 直接实现，完成后做独立复核）。
