#!/usr/bin/env python3
"""文档引用检查：`docs/` 下指向不存在文件的路径。

为什么要有它：删文档时引用不会自己消失。`docs/` 里现在有几十处指向早已不存在的
文件，剩下的也在慢慢腐坏 —— 靠人记着改不可靠，所以冻住存量、只许降不许涨。

两种引用写法都认：
  - 从仓库根写的：`docs/design.md`
  - 相对本文件的：`../adr/0091-x.md`、`./foo.md`

用法：
    python3 scripts/doc-links.py                 # 全量检查
    python3 scripts/doc-links.py --json          # 机器可读

阈值（`--baseline`）默认取脚本内的 `LINK_BASELINE`，与 `lint-comments.py --baseline 840`
同一套做法：存量冻结、只许降不许涨。改完文档记得把它调小。
"""
from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

#: 断链处数基线。只许降不许涨 —— 每修一处就把它调小，降到 0 之后保持 0。
#:
#: 只数 `docs/` 顶层与 `docs/adr/` 里的（`docs/arch/` 里的引用会随那个目录一起消失）。
LINK_BASELINE = 0
# 仓库根写法的引用
ABS = re.compile(r"(?<![\w./-])docs/[\w./-]+\.md")
# 相对本文件的引用
REL = re.compile(r"(?<![\w./-])(?:\.\./|\./)[\w./-]+\.md")


def _resolve(src: Path, target: str) -> Path:
    """把引用解析成仓库内的路径（`target` 已是字符串）。"""
    if target.startswith("docs/"):
        return ROOT / target
    return (src.parent / target).resolve()


def scan_links() -> list[tuple[str, str]]:
    """返回所有断链：(引用所在文件, 被引用的原样字符串)。

    """
    broken: list[tuple[str, str]] = []
    for f in sorted(ROOT.glob("docs/**/*.md")):
        rel = str(f.relative_to(ROOT))
        if rel.startswith("docs/arch/"):
            continue
        text = f.read_text(encoding="utf-8", errors="ignore")
        for m in ABS.finditer(text):
            if not (ROOT / m.group(0)).exists():
                broken.append((rel, m.group(0)))
        for m in REL.finditer(text):
            if not _resolve(f, m.group(0)).exists():
                broken.append((rel, m.group(0)))
    return broken


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description="文档引用检查（断链）")
    ap.add_argument("--json", action="store_true", help="输出机器可读")
    ap.add_argument("--baseline", type=int, default=None, help="断链处数基线（默认 LINK_BASELINE）")
    ap.add_argument("--list", action="store_true", help="列出全部命中")
    a = ap.parse_args(argv)

    broken = scan_links()
    bl = LINK_BASELINE if a.baseline is None else a.baseline

    fail = False
    if a.json:
        print(json.dumps({"broken": len(broken), "broken_baseline": bl},
                         ensure_ascii=False))
    else:
        print(f"断链：{len(broken)} 处（基线 {bl}）")
        if a.list:
            for src, tgt in broken:
                print(f"  {src} -> {tgt}")

    if len(broken) > bl:
        print(f"✗ 断链数 {len(broken)} 超过基线 {bl} —— 删文件时把引用一起处理掉", file=sys.stderr)
        fail = True

    if not fail:
        print("doc-links: OK")
    return 1 if fail else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
