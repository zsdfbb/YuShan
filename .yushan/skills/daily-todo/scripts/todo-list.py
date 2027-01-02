#!/usr/bin/env python3
"""只读列出 docs/TODO.md 的待办条目与它们的「设计起点」。

做三件事。一，切出 `## 待办` 下每条 `- ` 条目。二，按条目引用的 `tmp/<slug>/`
判该从 `arch-explore` / `arch-design` / `arch-validate` / 直接实现 哪一步起。三，打印
账本里同标题的历史与今天是否已跑过。

过程材料不进 git，落在 `tmp/<slug>/`（`arch-explore` 写 context.md、`arch-design` 写
design.md、`arch-validate` 写 review.md）。条目本身不提这个路径 —— 设计起点主要靠
正文措辞判，措辞不明时再看 `tmp/` 里有没有同名产物。

只读、无第三方依赖、不联网、不写文件。

    python3 .yushan/skills/daily-todo/scripts/todo-list.py
    python3 .yushan/skills/daily-todo/scripts/todo-list.py --json
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import re
import sys
from pathlib import Path


def repo_root() -> Path:
    """从 cwd 往上找 docs/TODO.md。找不到再从脚本自身往上找（两种装法都成立）。"""
    for base in (Path.cwd(), Path(__file__).resolve().parent):
        for p in (base, *base.parents):
            if (p / "docs" / "TODO.md").is_file():
                return p
    return Path.cwd()


ROOT = repo_root()
TODO = ROOT / "docs" / "TODO.md"
WORK = ROOT / "tmp"
LEDGER = ROOT / "tmp" / "skill-daily-todo" / "ledger.md"
WORK_REF = re.compile(r"tmp/([0-9A-Za-z._\-\u4e00-\u9fff]+)")

# 正文里写明「已定案、可直接开工」的字样，压过其余判断。
READY_MARK = ("可直接进提交计划", "决策已定", "已完成设计")
# 这些字样说明方案还要更早一步的探索，与 tmp 里有没有产物无关。
EXPLORE_MARK = ("无设计文档", "先走 `arch-explore`", "尚未澄清")
# 本机不可验证的字样：命中就记下来，供选条目时当次要排序。
HINTS = (
    ("需要 Windows", ("Windows", "LockFileEx")),
    ("需要固定模型 / 外部任务集", ("benchmark", "Terminal-Bench", "GAIA", "外部凭据")),
    ("需要人在 TUI 里确认", ("人工确认", "UI 人工确认")),
    ("需先重开 ADR", ("重开那个 ADR", "需重开")),
)


def split_entries(text: str) -> list[str]:
    """取出 `## 待办` 节下每条以 `- ` 开头的条目（粘上它的续行）。"""
    lines = text.splitlines()
    start = next((i for i, l in enumerate(lines) if l.strip() == "## 待办"), None)
    if start is None:
        return []
    block: list[str] = []
    for line in lines[start + 1 :]:
        if line.startswith("## "):
            break
        block.append(line)
    entries: list[str] = []
    for line in block:
        if line.startswith("- "):
            entries.append(line[2:])
        elif entries and line.strip():
            entries[-1] += "\n" + line.strip()
    return entries


def title_of(entry: str) -> str:
    head = entry.split("\n", 1)[0]
    m = re.match(r"\*\*(.+?)\*\*", head)
    return m.group(1).strip() if m else head[:24].strip()


def work_refs(entry: str) -> list[str]:
    seen: list[str] = []
    for m in WORK_REF.finditer(entry):
        name = m.group(1).rstrip("/")
        if name not in seen:
            seen.append(name)
    return seen


def start_of(entry: str) -> tuple[str, str]:
    """该从四个设计 skill 里的哪个起手，附一句依据。

    四种起点（与 skill 第 3 步的分支一一对应）：
    `arch-explore` / `arch-design` / `arch-validate` / `实现`（设计已就绪）。
    """
    marks = [m for m in READY_MARK if m in entry]
    if marks:
        return "实现", "正文写明已定案: " + ", ".join(marks)
    if any(m in entry for m in EXPLORE_MARK):
        return "arch-explore", "正文写明尚未探索或设计"
    refs = work_refs(entry)
    if not refs:
        return "arch-explore", "没有现成的 tmp/<slug>/，要从探索开始"
    ready, need_review, only_ctx = [], [], []
    for name in refs:
        d = WORK / name
        if (d / "design.md").is_file() and (d / "review.md").is_file():
            ready.append(name)
        elif (d / "design.md").is_file():
            need_review.append(name)
        elif (d / "context.md").is_file():
            only_ctx.append(name)
    if ready:
        return "实现", "设计就绪: " + ", ".join(ready)
    if need_review:
        return "arch-validate", "有 design 缺 review: " + ", ".join(need_review)
    if only_ctx:
        return "arch-design", "只有 context: " + ", ".join(only_ctx)
    return "arch-explore", "tmp/ 下没有对应产物: " + ", ".join(refs)


def hints_of(entry: str) -> str:
    hits = [name for name, keys in HINTS if any(k in entry for k in keys)]
    return "、".join(hits)


def ledger_rows() -> dict[str, list[tuple[str, str, str]]]:
    """读账本，按标题聚合：(日期, 状态, 备注)。账本不存在就是空。"""
    out: dict[str, list[tuple[str, str, str]]] = {}
    if not LEDGER.is_file():
        return out
    for line in LEDGER.read_text(encoding="utf-8").splitlines():
        parts = [p.strip() for p in line.split("|")]
        if len(parts) < 5 or not parts[0][:1].isdigit():
            continue
        date, title, state, where, rest = parts[0], parts[1], parts[2], parts[3], parts[4]
        out.setdefault(title, []).append((date, state, (where + " | " + rest).strip(" |")))
    return out


def today_status(today: dt.date) -> str:
    """账本最后一行的日期是今天 ⇒ 今天已跑过。"""
    if not LEDGER.is_file():
        return "今天未跑"
    lines = [l for l in LEDGER.read_text(encoding="utf-8").splitlines() if l.strip()]
    if not lines:
        return "今天未跑"
    last = lines[-1].split("|", 1)[0].strip()
    return f"今天已跑过（{last}）" if last == today.isoformat() else "今天未跑"


def last_blocked(rows: list[tuple[str, str, str]]) -> str:
    for date, state, why in reversed(rows):
        if state == "blocked":
            return f"{date}: {why[:90]}"
    return ""


def collect() -> list[dict[str, object]]:
    rows = ledger_rows()
    items = []
    for entry in split_entries(TODO.read_text(encoding="utf-8")):
        title = title_of(entry)
        start, why = start_of(entry)
        hist = rows.get(title, [])
        items.append(
            {
                "title": title,
                "chars": len(entry),
                "start": start,
                "start_note": why,
                "hints": hints_of(entry),
                "runs": len(hist),
                "last_blocked": last_blocked(hist),
            }
        )
    return items


def print_table(items: list[dict[str, object]]) -> None:
    print(f"docs/TODO.md: {len(items)} 条")
    print("设计起点 = 该条从哪个 skill 起手：arch-explore / arch-design / arch-validate / 实现")
    print("可能不可本机验证 = 命中字样，仅作选条目时的次要排序依据")
    for i, it in enumerate(items, 1):
        print(f"\n[{i}] {it['title']}  ({it['chars']} 字)")
        print(f"    设计起点: {it['start']}  ({it['start_note']})")
        if it["hints"]:
            print(f"    可能不可本机验证: {it['hints']}")
        print(f"    跑过: {it['runs']} 次")
        if it["last_blocked"]:
            print(f"    上次 blocked: {it['last_blocked']}")
    ledger = LEDGER.relative_to(ROOT) if ROOT in LEDGER.parents else LEDGER
    print(f"\n账本: {ledger} {'存在' if LEDGER.is_file() else '不存在（算首次）'}")
    print(f"今日状态: {today_status(dt.date.today())}")


def main() -> int:
    ap = argparse.ArgumentParser(description="列出 docs/TODO.md 待办与设计起点")
    ap.add_argument("--json", action="store_true", help="输出 JSON")
    args = ap.parse_args()
    if not TODO.is_file():
        print(f"找不到 {TODO}", file=sys.stderr)
        return 1
    items = collect()
    if args.json:
        print(json.dumps(items, ensure_ascii=False, indent=2))
    else:
        print_table(items)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
