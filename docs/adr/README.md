# ADR 目录说明

全局编号 ADR：`NNNN-<slug>.md`，按编号递增。状态行写法见 `docs/arch/*/adr-*.md` 与各文件 `## Status`。

## 编号缺口

- 缺 `0005` / `0006` / `0023`：从未分配（不是丢失）。
- `0064` 共用两份：`0064-mouse-wheel-only.md`（已 superseded）与 `0064-steer-does-not-interrupt.md`。
  不改名，以免既有指针失效（沿革见 [ADR-0066](0066-restore-in-app-text-selection.md)）。

## 本地 ADR

`docs/arch/*/adr-*.md` 是各主题的局部决策记录（如 `adr-debug-log.md`、
`adr-tui-turn-heartbeat.md`），**不占全局编号**、不在此目录。它们只服务所属主题，
被该主题的 `context.md` / `design.md` 引用。
