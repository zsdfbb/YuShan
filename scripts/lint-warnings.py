#!/usr/bin/env python3
"""构建告警 lint：cargo 的 `--message-format=json` 输出里不得有 warning。

本仓要求构建零 warning：warning 会被「反正一直有」稀释，真正的新告警就淹在水里。

    python3 scripts/lint-warnings.py tmp/build.json      # 从文件读 cargo 的 JSON 流
    ./scripts/cargo-build.sh check --all-targets --message-format=json \
      | python3 scripts/lint-warnings.py                 # 或从 stdin 读

`python3 scripts/par-test.py` 在构建阶段自动调用它（复用 `--message-format=json` 那份输出，
不额外编译）。只统计**本仓源码**的告警 —— 外部依赖的诊断文件是绝对路径（registry /
git 检出），且 cargo 给它们 `--cap-lints allow`，不计入。

退出码：0 = 无告警；1 = 有告警（同一条只打印一次）。
"""
from __future__ import annotations

import json
import sys
from pathlib import Path


def _scan(stream) -> list[str]:
    """返回本仓源码的 warning 诊断（渲染后文本，去重）。"""
    hits: list[str] = []
    seen: set[str] = set()
    for line in stream:
        try:
            item = json.loads(line)
        except ValueError:
            continue
        if item.get("reason") != "compiler-message":
            continue
        msg = item.get("message") or {}
        if msg.get("level") != "warning":
            continue
        spans = msg.get("spans") or []
        # 无 span 的告警（如链接器 / crate 级）也算本仓的；有 span 时按路径区分内外。
        if spans and all(Path(s.get("file_name", "")).is_absolute() for s in spans):
            continue
        text = (msg.get("rendered") or msg.get("message") or "").rstrip("\n")
        if text in seen:
            continue
        seen.add(text)
        hits.append(text)
    return hits


def main() -> int:
    arg = sys.argv[1] if len(sys.argv) > 1 else "-"
    if arg == "-":
        hits = _scan(sys.stdin)
    else:
        with open(arg, encoding="utf-8") as fh:
            hits = _scan(fh)

    if not hits:
        return 0
    for text in hits:
        print(text, file=sys.stderr)
    print(f"\nlint-warnings: ✗ {len(hits)} 条 warning（本仓要求构建零 warning）", file=sys.stderr)
    print("lint-warnings:   逐条修掉（不要用 #[allow(...)] 盖住）；只跑测试可加 --no-lint", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
