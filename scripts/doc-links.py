#!/usr/bin/env python3
"""文档检查：断链、开头定位块、文件长度上限、过程档案目录不复活。

四条都是「删文档 / 写文档时不会自己成立」的事：

- **断链**：全仓 markdown 里指向不存在文件的路径。两种写法都认 —— 从仓库根写的
  `docs/design.md`、相对本文件的 `../adr/0091-x.md`。
- **定位块**：每份顶层文档开头要有 `doc` / `scope` / `excludes` / `updated-by` 四个字段。
  写的人知道往哪写，读的人知道要不要读下去。
- **长度上限**：单份文档超过 1000 行就是内容放错了地方，不按行数拆（拆成
  `design-2.md` 只是把问题推迟）。
- **过程档案目录不复活**：`docs/arch/` 一旦出现就报错。过程材料放 `tmp/<slug>/`
  （不进 git），结论只进 `docs/adr/` 与 `docs/design.md` —— 这条是防回潮的闸。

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
LINK_BASELINE = 0

#: 单份文档的行数上限。
MAX_LINES = 1000
#: 每份文档开头定位块必须有的四个字段（YAML front matter）。
FRONT_MATTER_FIELDS = ("doc", "scope", "excludes", "updated-by")
#: 不该再出现的目录（相对仓库根）。过程材料不进仓库。
DEAD_DIRS = ("docs/arch",)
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

    扫全仓 markdown（含各 README）：文档删了以后，指向它的引用散在哪儿都得抓。
    受管 worktree 与 `.yushan/` 下的旧副本不算（它们是另一棵树的拷贝）。
    """
    broken: list[tuple[str, str]] = []
    for f in sorted(ROOT.rglob("*.md")):
        rel = str(f.relative_to(ROOT))
        if rel.startswith((".yushan/", "tmp/", "target/", "node_modules/")):
            continue
        text = f.read_text(encoding="utf-8", errors="ignore")
        for m in ABS.finditer(text):
            if not (ROOT / m.group(0)).exists():
                broken.append((rel, m.group(0)))
        for m in REL.finditer(text):
            if not _resolve(f, m.group(0)).exists():
                broken.append((rel, m.group(0)))
    return broken


def scan_front_matter() -> list[tuple[str, str]]:
    """顶层文档开头缺少定位块字段的，返回 (文件, 缺什么)。"""
    missing: list[tuple[str, str]] = []
    for f in sorted(ROOT.glob("docs/*.md")):
        lines = f.read_text(encoding="utf-8", errors="ignore").splitlines()
        if not lines or lines[0].strip() != "---":
            missing.append((str(f.relative_to(ROOT)), "整个定位块"))
            continue
        keys = set()
        for line in lines[1:]:
            if line.strip() == "---":
                break
            head, sep, _ = line.partition(":")
            if sep:
                keys.add(head.strip())
        for field in FRONT_MATTER_FIELDS:
            if field not in keys:
                missing.append((str(f.relative_to(ROOT)), field))
    return missing


def scan_dead_dirs() -> list[str]:
    """`DEAD_DIRS` 里已经存在的目录（过程材料不该再进仓库）。"""
    return [d for d in DEAD_DIRS if (ROOT / d).exists()]


def scan_too_long() -> list[tuple[str, int]]:
    """超过行数上限的文档。"""
    long_ones: list[tuple[str, int]] = []
    for f in sorted(ROOT.glob("docs/**/*.md")):
        n = len(f.read_text(encoding="utf-8", errors="ignore").splitlines())
        if n > MAX_LINES:
            long_ones.append((str(f.relative_to(ROOT)), n))
    return long_ones


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description="文档引用检查（断链）")
    ap.add_argument("--json", action="store_true", help="输出机器可读")
    ap.add_argument("--baseline", type=int, default=None, help="断链处数基线（默认 LINK_BASELINE）")
    ap.add_argument("--list", action="store_true", help="列出全部命中")
    a = ap.parse_args(argv)

    broken = scan_links()
    missing = scan_front_matter()
    too_long = scan_too_long()
    dead = scan_dead_dirs()
    bl = LINK_BASELINE if a.baseline is None else a.baseline

    fail = False
    if a.json:
        print(json.dumps({
            "broken": len(broken), "broken_baseline": bl,
            "missing_front_matter": missing, "too_long": too_long,
            "dead_dirs": dead,
        }, ensure_ascii=False))
    else:
        print(f"断链：{len(broken)} 处（基线 {bl}）")
        print(f"定位块缺字段：{len(missing)} 处")
        print(f"超过 {MAX_LINES} 行的文档：{len(too_long)} 份")
        print(f"不该存在的目录：{len(dead)} 个")
        if a.list:
            for src, tgt in broken:
                print(f"  {src} -> {tgt}")
            for src, field in missing:
                print(f"  {src} 缺 {field}")
            for src, n in too_long:
                print(f"  {src} {n} 行")

    if len(broken) > bl:
        print(f"✗ 断链数 {len(broken)} 超过基线 {bl} —— 删文件时把引用一起处理掉", file=sys.stderr)
        fail = True
    if missing:
        print("✗ 顶层文档开头要有定位块（doc / scope / excludes / updated-by）", file=sys.stderr)
        fail = True
    if too_long:
        print(f"✗ 单份文档超过 {MAX_LINES} 行 —— 删掉读代码就知道的，别按行数拆", file=sys.stderr)
        fail = True
    if dead:
        print(f"✗ 过程档案目录不该再出现：{', '.join(dead)} —— "
              f"过程材料放 tmp/<slug>/，结论进 docs/adr/ 与 docs/design.md", file=sys.stderr)
        fail = True

    if not fail:
        print("doc-links: OK")
    return 1 if fail else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
