#!/usr/bin/env python3
"""注释块 lint：`AGENTS.md` 的「注释最多一行」与「禁止连续 `//` 块」。

统计连续注释行（`//` / `///` / `//!`）超过一行的块，以及无主的 `// TODO` 行。
违规块总数 > `--baseline` 即失败（退出码 1）。只读、无第三方依赖。
`src/lib.rs` 的 `//!` 模块头不限行数。

    python3 scripts/lint-comments.py
    python3 scripts/lint-comments.py --baseline 900 --json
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


def is_lib_rs(path: Path) -> bool:
    return path.name == "lib.rs" and path.parent.name == "src"


def skip_path(path: Path) -> bool:
    """排除构建产物（target）与受管 worktree 副本（`.yushan/worktree/<树名>/…`）。"""
    parts = path.parts
    if "target" in parts:
        return True
    return any(parts[i] == ".yushan" and parts[i + 1] == "worktree" for i in range(len(parts) - 1))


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
        if BARE_TODO.match(line):
            flush(i - 1)
            out.append({"path": str(path), "line": i, "end": i,
                        "kind": "bare-todo", "lines": 1, "first": line.strip()[:120]})
            continue
        cur = ("inner" if INNER.match(line) else
               "doc" if DOC.match(line) else
               "inline" if INLINE.match(line) else None)
        if cur is None:
            flush(i - 1)
            continue
        if cur != kind:
            flush(i - 1)
            kind, start, buf = cur, i, [line]
        else:
            buf.append(line)
    flush(len(text))
    return out


def collect(paths: list[str]) -> list[dict]:
    files: list[Path] = []
    for root in paths:
        p = Path(root)
        if not p.exists():
            continue
        if p.is_file():
            files.append(p)
        else:
            files.extend(sorted(p.rglob("*.rs")))
    out: list[dict] = []
    for f in files:
        if skip_path(f):
            continue
        out.extend(scan(f))
    return out


def verdict(count: int, baseline: int) -> int:
    return 1 if count > baseline else 0


def self_test() -> int:
    import tempfile

    with tempfile.TemporaryDirectory() as d:
        p = Path(d) / "a.rs"
        p.write_text(
            "//! 模块头第一行\n//! 第二行\n"
            "/// 单行文档注释\n"
            "fn f() {\n    // 一行\n    let _ = 1;\n"
            "    // 连\n    // 续\n    let _ = 2;\n"
            "    // TODO\n    let _ = 3;\n}\n",
            encoding="utf-8",
        )
        got = scan(p)
        kinds = sorted(x["kind"] for x in got)
        if kinds != ["bare-todo", "inline", "inner"]:
            print(f"self-test FAIL: 期望 bare-todo/inline/inner，得到 {kinds}", file=sys.stderr)
            return 1
        # `src/lib.rs` 的 `//!` 模块头豁免
        lib = Path(d) / "src" / "lib.rs"
        lib.parent.mkdir(parents=True)
        lib.write_text("//! 第一行\n//! 第二行\n//! 第三行\nfn f() {}\n", encoding="utf-8")
        if scan(lib):
            print("self-test FAIL: src/lib.rs 的 //! 模块头未豁免", file=sys.stderr)
            return 1
    if verdict(3, 3) != 0 or verdict(4, 3) != 1:
        print("self-test FAIL: baseline 边界判定错", file=sys.stderr)
        return 1
    print("self-test OK")
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="注释块 lint：连续注释块与裸 TODO 超基线即失败")
    ap.add_argument("--baseline", type=int, default=0, help="允许的违规块总数上限（默认 0）")
    ap.add_argument("--paths", nargs="*", default=list(ROOTS), help="扫描路径（默认 crates adapters apps）")
    ap.add_argument("--json", action="store_true", help="输出 JSON")
    ap.add_argument("--limit", type=int, default=0, help="只显示前 N 条（0=全部）")
    ap.add_argument("--self-test", action="store_true", help="跑内置扫描器自测")
    args = ap.parse_args(argv)

    if args.self_test:
        return self_test()

    findings = collect(args.paths)
    if args.json:
        print(json.dumps(findings, ensure_ascii=False, indent=2))
        return verdict(len(findings), args.baseline)

    by_kind: dict[str, int] = {}
    for x in findings:
        by_kind[x["kind"]] = by_kind.get(x["kind"], 0) + 1
    shown = findings[: args.limit] if args.limit else findings
    for x in shown:
        print(f"  {x['path']}:{x['line']}-{x['end']}  {x['kind']}({x['lines']})  {x['first']}")
    summary = "、".join(f"{k} {v} 块" for k, v in sorted(by_kind.items()))
    rc = verdict(len(findings), args.baseline)
    tail = f"违规 {len(findings)} 块（{summary}），基线 {args.baseline}"
    print(f"注释块 lint: {'超基线，' if rc else ''}{tail}", file=sys.stderr if rc else sys.stdout)
    return rc


if __name__ == "__main__":
    sys.exit(main())
