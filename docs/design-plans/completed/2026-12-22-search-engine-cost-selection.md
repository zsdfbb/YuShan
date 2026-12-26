# search 引擎成本分档与模型自主换引擎 — 设计计划

> 设计来源：`docs/arch/search-engine-auto-selection/design.md` + `context.md`；决策：`docs/adr/0095-search-engine-cost-selection.md`。

## 目标

默认固定顺序 `tavily → yuanbao → deepseek` 不变，把元宝的「2000 次免费」从硬闸改为成本分档；模型从 `websearch` 结果尾部的 `[成本/引擎]` 行看到各家免费剩余与单价，效果不好时用现有 `backend` 参数换一家。

## 不变量（M1–M6）

见 `design.md` §4。核心：元宝缺省不限、Tavily 缺省 1000 硬闸、显式上限优先、成本行反映实时读数、成本元数据由 `TABLE` 派生、固定顺序契约不破。

## 验收方法

- `./scripts/cargo-build.sh --tests`
- `./scripts/par-test.sh`
- `python3 scripts/mutation.py --list`（确认关键用例在变异清单内）
