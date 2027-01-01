#!/usr/bin/env python3
"""函数长度 lint：禁止出现超过阈值的 Rust 函数。

统计「fn 关键字所在行到函数体右花括号」之间的**代码行**（排除空行、行注释、块注释），
默认阈值 100，超过即失败（退出码 1）。只读、无第三方依赖。

`python3 scripts/par-test.py` 每次测试前都会调用它；也可单独跑：
    python3 scripts/lint-fn-length.py
    python3 scripts/lint-fn-length.py --max 80
    python3 scripts/lint-fn-length.py --json
    python3 scripts/lint-fn-length.py --paths crates/ys-loop/src/basic.rs
"""
from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOTS = ("crates", "adapters", "apps")
FN = re.compile(r"(?<![A-Za-z0-9_])fn\s+([A-Za-z_][A-Za-z0-9_]*)")


def _blank(text: str) -> str:
    return "".join("\n" if ch == "\n" else " " for ch in text)


def _skip_quoted(src: str, k: int) -> int:
    """从引号后一位 k 起找闭引号，返回其后一位；找不到返回 len(src)。"""
    n = len(src)
    while k < n:
        if src[k] == "\\":
            k += 2
            continue
        if src[k] == '"':
            return k + 1
        k += 1
    return n


def _is_ident(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def mask_rust(src: str) -> str:
    """把注释、字符串、字符字面量换成空白，保留换行以维持行号。"""
    out: list[str] = []
    i = 0
    n = len(src)
    while i < n:
        c = src[i]
        if c == "/" and src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j == -1 else j
            out.append(_blank(src[i:j]))
            i = j
            continue
        if c == "/" and src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            out.append(_blank(src[i:j]))
            i = j
            continue
        prev_ident = i > 0 and _is_ident(src[i - 1])
        # 原始字符串：r"…" / r#"…"# / br#"…"# / cr#"…"#
        if not prev_ident and c in "brc":
            p = 1 if c in "bc" else 0
            if p and i + 1 >= n or (p and src[i + 1] != "r"):
                p = 0
            if src.startswith("r", i + p):
                k = i + p + 1
                hashes = 0
                while k < n and src[k] == "#":
                    hashes, k = hashes + 1, k + 1
                if k < n and src[k] == '"':
                    closing = '"' + "#" * hashes
                    end = src.find(closing, k + 1)
                    end = n if end == -1 else end + len(closing)
                    out.append(_blank(src[i:end]))
                    i = end
                    continue
        # 普通 / 字节 / C 字符串
        if c == '"' or (c in "bc" and i + 1 < n and src[i + 1] == '"' and not prev_ident):
            k = _skip_quoted(src, i + (2 if c in "bc" else 1))
            out.append(_blank(src[i:k]))
            i = k
            continue
        # 字符字面量：'a' / '\n' / '\u{…}'；其余单引号（生命周期）原样保留
        if c == "'" or (c in "bc" and i + 1 < n and src[i + 1] == "'" and not prev_ident):
            k = i + (2 if c in "bc" else 1)
            if k < n and src[k] == "\\":
                if src.startswith("u{", k + 1):
                    end = src.find("}", k + 3)
                    k = n if end == -1 else end + 1
                else:
                    k += 2
            else:
                k += 1
            if k < n and src[k] == "'":
                out.append(_blank(src[i : k + 1]))
                i = k + 1
                continue
        out.append(c)
        i += 1
    return "".join(out)


def skip_path(path: Path) -> bool:
    """跳过构建产物（target）与受管 worktree 副本（`.yushan/worktree/<树名>/…` 整棵）。"""
    parts = path.parts
    if "target" in parts:
        return True
    return any(
        parts[i] == ".yushan" and parts[i + 1] == "worktree" for i in range(len(parts) - 1)
    )


def _body_span(masked: str, fn_end: int) -> tuple[int, int] | None:
    """返回函数体的 (左花括号, 右花括号) 位置；无函数体（trait 声明）返回 None。"""
    paren = bracket = 0
    j = fn_end
    n = len(masked)
    while j < n:
        ch = masked[j]
        if ch == "(":
            paren += 1
        elif ch == ")":
            paren = max(0, paren - 1)
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            bracket = max(0, bracket - 1)
        elif paren == 0 and bracket == 0:
            if ch == ";":
                return None
            if ch == "{":
                break
        j += 1
    else:
        return None
    depth = 0
    k = j
    while k < n:
        if masked[k] == "{":
            depth += 1
        elif masked[k] == "}":
            depth -= 1
            if depth == 0:
                return j, k
        k += 1
    return None


def scan_source(src: str, max_lines: int) -> list[dict]:
    masked = mask_rust(src)
    out: list[dict] = []
    for m in FN.finditer(masked):
        span = _body_span(masked, m.end())
        if span is None:
            continue
        open_pos, close_pos = span
        # masked 里注释已变空白：非空行即代码行。
        code = sum(1 for line in masked[m.start() : close_pos + 1].splitlines() if line.strip())
        if code <= max_lines:
            continue
        out.append(
            {
                "name": m.group(1),
                "start": src.count("\n", 0, m.start()) + 1,
                "end": src.count("\n", 0, close_pos) + 1,
                "lines": code,
            }
        )
    return out


def scan_file(path: Path, max_lines: int) -> list[dict]:
    src = path.read_text(encoding="utf-8", errors="ignore")
    return [{"path": str(path), **v} for v in scan_source(src, max_lines)]


SELF_TEST = """\
// 注释里的 fn fake() { 不计 }
/* 块注释 fn fake2() { } */
const S: &str = "fn fake3() {";
const R: &str = r#"fn fake4() { "引号" }"#;
const C: char = '{';
fn tiny<'a>(x: &'a str) -> &'a str { x }
trait T {
    fn decl(&self);
}
fn big() {
%s
}
"""


def self_test() -> int:
    # 模板自身占 2 行（`fn big() {` 与 `}`）
    body = "\n".join(["    let _x = 1;"] * 99)
    src = SELF_TEST % body
    got = scan_source(src, 100)
    if len(got) != 1 or got[0]["name"] != "big" or got[0]["lines"] != 101:
        print(f"self-test FAIL: {got}", file=sys.stderr)
        return 1
    # 空行与注释行不计：98 行代码 + 20 组空行/注释仍 ≤ 100
    padded = SELF_TEST % ("\n".join(["    let _x = 1;"] * 98 + ["", "    // 注释"] * 20))
    if scan_source(padded, 100):
        print("self-test FAIL: 空行/注释行被计入了", file=sys.stderr)
        return 1
    # 路径排除：`.yushan/worktree` 下的副本跳过，同名「worktree」目录不得误伤
    skipped = ["crates/x/.yushan/worktree/pr-3/src/a.rs", "target/debug/a.rs"]
    kept = ["crates/x/src/a.rs", "crates/worktree/src/a.rs", "tmp/worktree/a.rs"]
    if any(not skip_path(Path(s)) for s in skipped):
        print(f"self-test FAIL: 应排除未排除 {skipped}", file=sys.stderr)
        return 1
    bad = [k for k in kept if skip_path(Path(k))]
    if bad:
        print(f"self-test FAIL: 被误排除 {bad}", file=sys.stderr)
        return 1
    print("self-test OK")
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="函数长度 lint：超过阈值的 Rust 函数即失败")
    ap.add_argument("--max", type=int, default=100, help="允许的最大代码行数（默认 100）")
    ap.add_argument("--paths", nargs="*", default=list(ROOTS), help="扫描路径（默认 crates adapters apps）")
    ap.add_argument("--json", action="store_true", help="输出 JSON")
    ap.add_argument("--limit", type=int, default=0, help="只显示前 N 条（0=全部）")
    ap.add_argument("--self-test", action="store_true", help="跑内置扫描器自测")
    args = ap.parse_args(argv)

    if args.self_test:
        return self_test()

    violations: list[dict] = []
    for root in args.paths:
        p = Path(root)
        if not p.exists():
            continue
        files = [p] if p.is_file() else sorted(p.rglob("*.rs"))
        for f in files:
            if skip_path(f):
                continue
            violations.extend(scan_file(f, args.max))
    violations.sort(key=lambda v: (-v["lines"], v["path"], v["start"]))

    if args.json:
        print(json.dumps(violations, ensure_ascii=False, indent=2))
        return 1 if violations else 0

    shown = violations[: args.limit] if args.limit else violations
    for v in shown:
        print(f"{v['lines']:4d}  {v['path']}:{v['start']}-{v['end']}  fn {v['name']}")
    if violations:
        print(
            f"\n函数长度 lint: {len(violations)} 个函数超过 {args.max} 行（已排除空行与注释行）",
            file=sys.stderr,
        )
        return 1
    print(f"函数长度 lint: 全部函数 ≤ {args.max} 行（已排除空行与注释行）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
