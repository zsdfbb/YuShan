# ADR-0093：压缩保留预算与摘要 prompt 同口径及脱敏

**状态**：implemented
**日期**：2026-12-24
**相关**：ADR-0017（压缩加固）、[`docs/arch/session-latency/design.md`](../arch/session-latency/design.md) §6.4（B2 口径决策）、[`docs/design-final/compaction.md`](../design-final/compaction.md)

---

## 上下文

B1（`b5391a0f`）已让 `ContextCompacted` 的 `estimated_tokens_before/after` 计入每轮固定开销
（system prompt + 工具表 + skill 目录），但 `ys_loop::compact::plan()` 的 `keep_budget` 仍只按
`window × keep_ratio` 切会话消息 ⇒ 压后真实占用 = 保留段 + 固定开销，必然超预算，
表现为「压完又很快涨回」。实测 8/8 次低估 ~10k token（`session-latency/design.md` §6.2）。

另，摘要 checkpoint 落进会话 JSONL、可被 `/export` 带出、下次压缩还会被再摘要一遍，
而默认摘要 prompt 只要求「逐字引用路径、命令和错误文本」，既无脱敏规则，也无与本项目
skill 目录对接的「建议技能」节。

## 决策

1. **B2：`keep_budget` 计入固定开销**（`design.md` §6.4 方案 ii）。
   `plan(messages, policy, window, fixed_prompt_tokens)` 的尾扫预算改为
   `policy.keep_budget(window) - fixed_prompt_tokens`；两个调用点
   （`crates/ys-loop/src/basic.rs:189`、`apps/ys-agent/src/capabilities.rs`）同步传入。
   - 固定开销吃光预算时退化为「保留末条」；若末条含 `ToolResult`，则一并保留其配对
     `ToolUse` 消息，避免 P1-2 把整个压缩拒掉（`BasicLoop` Step 10 把工具结果打包成
     一条 `Role::User` 消息，这正是常见形状）。
   - B-1（两段非空）与 P1-2（保留段首条不得含 `ToolResult`）不变量保持不变。
   - 小窗口 `fixed >= trigger_at` 已由 `basic.rs` R5 早退挡住，不会走到 `plan()`。
   - 代价：保留段变小、摘要覆盖更多；为算法语义变更，故立此 ADR。

2. **摘要 prompt 借鉴 handoff**：`DEFAULT_SUMMARY_SYSTEM_PROMPT` 增
   - `## 建议技能` 一节（接手方应优先调用的 skill 名称及理由，无则写「无」），对应本项目
     skill 目录（`apps/ys-agent/src/main.rs` 扫描、`skills::Catalogue` 注入）；
   - 脱敏规则：API 密钥、密码、令牌与个人信息只写「[已隐去]」，不进摘要；
   - 「逐字引用」规则补「敏感信息除外」例外。
   七节骨架（现为八节）中的原有节、`逐字` 要求与「绝不提及压缩、检查点或上下文管理」
   禁令均保留，由 `test_summary_prompt_pins_structure_and_rules` 钉住。

## 后果

- 压缩事件的数字与切分口径统一：压后真实占用 ≈ `keep_budget`，不再系统性超 ~10k。
- 摘要不再把凭据带进 JSONL / `/export` / 下一轮上下文；接手模型可直接看到建议 skill。
- 两个 `plan()` 调用点（`compact_opening` 与 `compact`）共用同一 `fixed_prompt_tokens`，
  开始行、收场行与自动压缩事件三处口径一致。
