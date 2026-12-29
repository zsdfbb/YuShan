#!/usr/bin/env python3
"""函数名长度 lint：非测试 fn 名不得超过阈值（默认 32 字符）。

**测试函数全部豁免**（`#[test]` / `#[tokio::test]` / `tests/` 目录 / `#[cfg(test)] mod` 内）：
长名是刻意的规格句（失败输出即可定位），并且 `scripts/mutation.py` 的 `expect_red` 以名字为锚点。
只读、无第三方依赖。

    python3 scripts/lint-fn-name.py
    python3 scripts/lint-fn-name.py --max 48
    python3 scripts/lint-fn-name.py --json
    python3 scripts/lint-fn-name.py --paths apps/ys-agent/src/toolset.rs
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import re
import sys
from pathlib import Path

ROOTS = ("crates", "adapters", "apps")
FN = re.compile(r"(?<![A-Za-z0-9_])fn\s+([A-Za-z_][A-Za-z0-9_]*)")
_CFG_TEST = re.compile(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]")
_TEST_ATTR = re.compile(r"#\[\s*(?:[A-Za-z_][A-Za-z0-9_]*::)*(?:test|rstest)\b")
_MOD = re.compile(r"mod\s+[A-Za-z_][A-Za-z0-9_]*\s*\{")


def _load_length_mod():
    """复用 `lint-fn-length.py` 的 Rust 掩码器与路径排除判据。"""
    path = Path(__file__).with_name("lint-fn-length.py")
    spec = importlib.util.spec_from_file_location("lint_fn_length", path)
    if spec is None or spec.loader is None:
        raise ImportError(f"无法载入 {path}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


_length_mod = _load_length_mod()
mask_rust = _length_mod.mask_rust
skip_path = _length_mod.skip_path


def _skip_ws(text: str, i: int) -> int:
    n = len(text)
    while i < n and text[i] in " \t\r\n":
        i += 1
    return i


def _close_bracket(text: str, i: int) -> int:
    """`text[i]` 是 `[`，返回配对 `]` 的后一位；不配对返回 -1。"""
    depth = 0
    while i < len(text):
        if text[i] == "[":
            depth += 1
        elif text[i] == "]":
            depth -= 1
            if depth == 0:
                return i + 1
        i += 1
    return -1


def _match_brace(text: str, i: int) -> int | None:
    """`text[i]` 是 `{`，返回配对 `}` 的位置；不配平返回 None。"""
    depth = 0
    while i < len(text):
        if text[i] == "{":
            depth += 1
        elif text[i] == "}":
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return None


def test_regions(masked: str) -> list[tuple[int, int]]:
    """`#[cfg(test)] mod <ident> { … }` 的块范围：其中函数一律按测试豁免。"""
    out: list[tuple[int, int]] = []
    for m in _CFG_TEST.finditer(masked):
        i = _skip_ws(masked, m.end())
        while masked.startswith("#[", i):
            after = _close_bracket(masked, i + 1)
            if after < 0:
                break
            i = _skip_ws(masked, after)
        if not _MOD.match(masked, i):
            continue
        open_pos = masked.find("{", i)
        close = _match_brace(masked, open_pos)
        if close is not None:
            out.append((open_pos, close))
    return out


def _attr_start(masked: str, fn_start: int) -> int:
    """fn 前属性块的起点：上一个语句边界（`;` `{` `}`）之后。"""
    i = fn_start - 1
    while i >= 0 and masked[i] not in ";{}":
        i -= 1
    return i + 1


def _is_test_fn(masked: str, pos: int) -> bool:
    block = masked[_attr_start(masked, pos) : pos]
    return bool(_TEST_ATTR.search(block) or _CFG_TEST.search(block))


def scan_source(src: str, max_len: int, test_path: bool = False) -> list[dict]:
    if test_path:
        return []
    masked = mask_rust(src)
    regions = test_regions(masked)
    out: list[dict] = []
    for m in FN.finditer(masked):
        name = m.group(1)
        if len(name) <= max_len:
            continue
        if _is_test_fn(masked, m.start()):
            continue
        if any(open_pos < m.start() < close for open_pos, close in regions):
            continue
        out.append(
            {
                "name": name,
                "length": len(name),
                "start": src.count("\n", 0, m.start()) + 1,
            }
        )
    return out


def scan_file(path: Path, max_len: int) -> list[dict]:
    src = path.read_text(encoding="utf-8", errors="ignore")
    test_path = "tests" in path.parts
    return [{"path": str(path), **v} for v in scan_source(src, max_len, test_path)]


SELF_TEST = """\
// 注释里的 fn 长名不计
/* 块注释 fn also_ignored_long_name_in_comment() { } */
const S: &str = "fn ignored_long_name_in_string_literal() { }";
fn ok_name() {}
fn this_name_is_definitely_longer_than_thirty_two() {}
#[test]
fn test_this_long_name_is_exempt_because_it_is_a_test_function() {}
#[tokio::test(flavor = "multi_thread")]
async fn another_exempt_long_test_name_with_attribute() {}
#[cfg(test)]
mod tests {
    fn this_helper_inside_cfg_test_mod_is_exempt_too() {}
    #[test]
    fn test_inner() {}
}
"""


def self_test() -> int:
    got = [v["name"] for v in scan_source(SELF_TEST, 32)]
    want = ["this_name_is_definitely_longer_than_thirty_two"]
    if got != want:
        print(f"self-test FAIL: 违例应为 {want}，实得 {got}", file=sys.stderr)
        return 1
    if scan_source(SELF_TEST, 32, test_path=True):
        print("self-test FAIL: tests/ 目录未豁免", file=sys.stderr)
        return 1
    if scan_source("fn exactly_thirty_two_characters_ok() {}", 32):
        print("self-test FAIL: 32 字符应通过", file=sys.stderr)
        return 1
    if not scan_source("fn thirty_three_characters_long_name() {}", 32):
        print("self-test FAIL: 33 字符应报违例", file=sys.stderr)
        return 1
    # 路径排除：`.yushan/worktree` 下的副本跳过，同名「worktree」目录不得误伤
    if not skip_path(Path("crates/x/.yushan/worktree/pr-3/src/a.rs")):
        print("self-test FAIL: `.yushan/worktree` 副本未排除", file=sys.stderr)
        return 1
    bad = [k for k in ("crates/x/src/a.rs", "crates/worktree/src/a.rs") if skip_path(Path(k))]
    if bad:
        print(f"self-test FAIL: 被误排除 {bad}", file=sys.stderr)
        return 1
    print("self-test OK")
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="函数名长度 lint：非测试 fn 名超过阈值即失败（测试函数豁免）")
    ap.add_argument("--max", type=int, default=32, help="非测试 fn 名最大字符数（默认 32）")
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
    violations.sort(key=lambda v: (-v["length"], v["path"], v["start"]))

    if args.json:
        print(json.dumps(violations, ensure_ascii=False, indent=2))
        return 1 if violations else 0

    shown = violations[: args.limit] if args.limit else violations
    for v in shown:
        print(f"{v['length']:3d}  {v['path']}:{v['start']}  fn {v['name']}")
    if violations:
        print(
            f"\n函数名 lint: {len(violations)} 个非测试函数名超过 {args.max} 字符（测试函数已豁免）",
            file=sys.stderr,
        )
        return 1
    print(f"函数名 lint: 非测试函数名全部 ≤ {args.max} 字符（测试函数已豁免）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
