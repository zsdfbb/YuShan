# 0095 — search 引擎成本分档与模型自主换引擎

## Status

accepted（2026-12-22；设计见 [`docs/arch/search-engine-auto-selection/design.md`](../arch/search-engine-auto-selection/design.md)）

## 背景

用户明确了三家搜索 API 的成本结构：Tavily 1000 次/月免费；元宝 2000 次/月免费、超出后 4 元/1000 次；DeepSeek 5 元/1000 次（无免费额度）。默认固定顺序 `tavily → yuanbao → deepseek` 不变，免费额度用完后应使用便宜渠道；若某渠道搜索效果不好，开放更多引擎让 agent 都用起来。

现状 `DEFAULT_YUANBAO_MONTHLY_LIMIT = 2000`（`adapters/tools-web/src/lib.rs`）被 `Quota::verdict` 当作硬闸：元宝第 2001 次请求会被零请求跳过，转而打更贵的 DeepSeek（5 元/1000 次），与成本意图相反。

## 决策

1. **元宝默认不限，免费额度与硬上限拆开**：`DEFAULT_YUANBAO_MONTHLY_LIMIT` 由 `2000` 改 `0`（不限）；`TABLE` 增 `free_limit = 2000` / `price_per_1k = 4` 静态元数据，派生 `COST_SPECS` 仅供 `/status` 与结果提示。用户显式配 `yuanbao_monthly_limit` 仍恢复硬闸。Tavily 超出单价未知，保守保留 `DEFAULT_TAVILY_MONTHLY_LIMIT = 1000` 硬闸；DeepSeek 保持 `0`（不限）、`price_per_1k = 5`。
2. **成本/换引擎信号进 `ToolResult` 尾部**：`render_chain_outcome_with` 追加一行 `[成本/引擎：…]`，按链序显示各家免费剩余与付费单价，并提示可用 `backend` 换一家重试；`WebSearchTool::spec().description` 只补静态成本句，保持工具表指纹稳定（`apps/ys-agent/src/toolset.rs` 锚点仅随静态句更新一次）。
3. **换引擎复用现有 `backend` 参数**：默认仍走固定顺序链，不新增 `strategy` / `exclude` 参数，`run_chain` 与「固定顺序」发布契约不动；模型认为结果不理想时自行指定别家重试，仍受配额/冷却闸约束且不回落。
4. **`TABLE` 仍是单一真值**：成本元数据作为 `Row` 的新列派生，不混入 `KEY_SPECS`（init 模板与 `/login` 选择器）与 `LIMIT_SPECS`（init 注释块）；`plan`/`parse` 保持穷尽 `match`。

## 理由

- **修成本序只需改一个默认值**：把元宝第 2001 次从「跳过元宝、打 5 元 DeepSeek」改为「继续打 4 元元宝」，符合「先用免费、再用便宜」；`cap` 仍是可配预算闸。
- **让模型自主选择而不增加调用**：模型需要免费剩余与单价才能判断「要不要换引擎」；结果尾部一行即可提供，零额外模型调用、零额外 HTTP。
- **不污染工具表指纹**：动态用量若进 `ToolSpec`，`tools` JSON 每轮漂移，`toolset.rs` 指纹锚持续变红且前缀缓存失效；静态描述 + 动态结果行避开该问题。
- **拒绝集中式路由与额外抽象**：`SearchRouter` / `strategy` / 分类器 / 月度美元预算 / 熔断器等机制对三家引擎、轻量 harness 而言开销大于收益；扩引擎仍沿 `TABLE` + `Kind` + `plan`/`parse` 穷尽臂的既有模式。

## 后果

- 元宝超 2000 次后默认无付费封顶，与 DeepSeek 现状一致；用量与成本在结果行与 `/status` 可见，用户可显式设 `yuanbao_monthly_limit` 封顶。
- 本地 `websearch-quota.json` 记账仍是厂商计费的近似。
- 结果文本新增 `[成本/引擎：…]` 行，既有渲染契约断言与工具表指纹锚需同步更新一次。
