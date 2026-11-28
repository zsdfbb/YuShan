# Quick — 轻量快速流程

## 适用场景
- 设计已定稿、**不需要独立存档的设计文档**（主判据）
- 小改动、简单功能；文件数只是参考，不是判据
- 不需要独立的 Write 阶段，设计内容可以合并到 subagent 提示中
- **自动放行最常命中的方案** —— 设计已就绪且核实通过时，Phase 1 免签字直接开工

> **判据是「设计是否需要独立存档」**，不是文件数。
> 历史数据：13 改 + 3 新（含两个新模块）的项目走 quick 仍是最优选择；
> 而「≤3 文件」却涉及对外契约变更的任务，走 quick 反而丢失验收载体。

## 执行阶段

```
跳过 Write 阶段
Phase 3  Execute: 基线 → 通常只有 1–3 个单元 → 实现 subagent → review subagent
Phase 4  Finalize: 归档
```

## 注意事项

- design-plan 的内容直接在 subagent 提示的 `<design_context>` 块中给出
- 无需创建 `docs/design-plans/` 和 `docs/exec-plans/`
- 基线（`scripts/baseline.sh`）仍不可跳过 —— 单单元同样需要字节级证据
- review 环节不可跳过；单单元时按 [3.4](../REFERENCE.md#phase-3) 的规则定 deep 或 shallow
- **跳过写文档 ≠ 跳过验收基线**：必须在修改报告顶部写一节「验收合同」——
  把 Phase 1 的测试合同原样誊抄（条目 + 优先级 + 验收方法）。一个文件、十几行，
  Phase 5 就有了对照载体；不写的话「逐条核对需求完成度」只能靠 orchestrator 的记忆重建
- 多单元时同样走 [三队列流水线](../REFERENCE.md#phase-3)，不要退回串行
