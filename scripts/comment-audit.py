#!/usr/bin/env python3
"""注释规则审计：定位违反「最多一行」的位置。

规则（AGENTS.md「工作约定」）：
- `//`、`///` 连续块 ≤ 1 行
- `//!` 连续块 ≤ 1 行，**例外**：路径以 `src/lib.rs` 结尾的文件不限
- 无主 `// TODO`：TODO 必须说明做什么，不接受裸标记

只读，不改文件。`--json` 输出结构化结果供派发用。
"""
from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOTS = ("crates", "adapters", "apps")
DOC = re.compile(r"^\s*///")
INNER = re.compile(r"^\s*//!")
INLINE = re.compile(r"^\s*//(?!/)")
BARE_TODO = re.compile(r"^\s*//+\s*(TODO|FIXME|XXX|HACK)\s*$")
CLOSER = re.compile(r"^\s*(//[^/!]|///|//!)")


def is_lib_rs(path: Path) -> bool:
    return path.name == "lib.rs" and path.parent.name == "src"


def scan(path: Path) -> list[dict]:
    text = path.read_text(encoding="utf-8", errors="ignore").splitlines()
    out: list[dict] = []
    kind = None
    start = 0
    buf: list[str] = []

    def flush(end: int) -> None:
        nonlocal kind, start, buf
        if kind is None:
            return
        n = end - start + 1
        if kind == "inner" and is_lib_rs(path):
            kind, buf = None, []
            return
        if n > 1:
            out.append({
                "path": str(path), "line": start, "end": end,
                "kind": kind, "lines": n, "first": buf[0].strip()[:120],
            })
        kind, buf = None, []

    for i, line in enumerate(text, 1):
        m = CLOSER.match(line)
        cur = ("inner" if INNER.match(line) else
               "doc" if DOC.match(line) else
               "inline" if INLINE.match(line) else None)
        if cur is None:
            flush(i - 1)
            if BARE_TODO.match(line) and INLINE.match(line):
                out.append({"path": str(path), "line": i, "end": i,
                            "kind": "bare-todo", "lines": 1, "first": line.strip()[:120]})
            continue
        if cur != kind:
            flush(i - 1)
            kind, start, buf = cur, i, [line]
        else:
            buf.append(line)
    flush(len(text))
    return out


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--paths", nargs="*", default=list(ROOTS))
    ap.add_argument("--limit", type=int, default=0, help="只显示前 N 条（0=全部）")
    args = ap.parse_args()

    files: list[Path] = []
    for root in args.paths:
        p = Path(root)
        if p.is_file():
            files.append(p)
        else:
            files.extend(sorted(p.rglob("*.rs")))
    files = [f for f in files if "/target/" not in str(f)]

    findings: list[dict] = []
    for f in files:
        findings.extend(scan(f))

    if args.json:
        print(json.dumps(findings, ensure_ascii=False, indent=1))
        return 0

    by_kind: dict[str, int] = {}
    for x in findings:
        by_kind[x["kind"]] = by_kind.get(x["kind"], 0) + 1
    total_lines = sum(x["lines"] for x in findings)
    print(f"文件 {len(files)}｜违规块 {len(findings)}｜涉及注释行 {total_lines}")
    for k, v in sorted(by_kind.items(), key=lambda x: -x[1]):
        print(f"  {k:10} {v:>5} 块")

    by_path: dict[str, int] = {}
    for x in findings:
        by_path[x["path"]] = by_path.get(x["path"], 0) + 1
    print("\n最密集的 20 个文件：")
    for p, n in sorted(by_path.items(), key=lambda x: -x[1])[:20]:
        print(f"  {n:>5}  {p}")

    shown = findings[: args.limit] if args.limit else findings
    if args.limit and len(findings) > args.limit:
        print(f"\n明细（前 {args.limit} 条，共 {len(findings)}）：")
    else:
        print(f"\n明细（{len(findings)} 条）：")
    for x in shown:
        print(f"  {x['path']}:{x['line']}-{x['end']}  {x['kind']}({x['lines']})  {x['first']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
