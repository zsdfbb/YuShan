#!/usr/bin/env python3
"""提示词文本 lint：扫中文提示词里的分号串句、超长句、虚动词、营销词与套话。

扫描源：`apps/ys-agent/src/prompt.rs`、`apps/ys-agent/src/tool_prompts.rs` 的**中文
字符串字面量**（跳过注释与 `#[cfg(test)]` 块），以及 `AGENTS.md` 全文。
硬违规总数 > `--baseline` 即失败（退出码 1）；建议类只报告、永不导致失败。
另有尺寸门：被扫到的 `AGENTS.md` 超过 15,360 字节即失败（不受 `--baseline` 影响）。
只读、无第三方依赖。

    python3 scripts/lint-prompt-text.py
    python3 scripts/lint-prompt-text.py --baseline 30
    python3 scripts/lint-prompt-text.py --json --paths apps/ys-agent/src/tool_prompts.rs
    python3 scripts/lint-prompt-text.py --max-chars 25 --disable semicolon,dash-join
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import re
import sys
from pathlib import Path

ROOTS = (
    "apps/ys-agent/src/prompt.rs",
    "apps/ys-agent/src/tool_prompts.rs",
    "apps/ys-agent/src/subagent.rs",
    "adapters/tools-basic/src",
    "adapters/tools-todo/src",
    "adapters/tools-memory/src",
    "adapters/tools-web/src",
    "AGENTS.md",
)
# 这些文件 / 目录只扫 `ToolSpec` 的描述字面量（错误文案、日志不属于模型可见的提示词）。
SPEC_ONLY_DIRS = (
    "adapters/tools-basic/src",
    "adapters/tools-todo/src",
    "adapters/tools-memory/src",
    "adapters/tools-web/src",
)
SPEC_ONLY_FILES = ("apps/ys-agent/src/subagent.rs",)
SIZE_LIMIT_BYTES = 15_360
DEFAULT_MAX_CHARS = 40
ALL_RULES = (
    "semicolon",
    "long-sentence",
    "nominalization",
    "marketing-adjective",
    "empty-phrase",
    "passive-voice",
    "compound-aspect",
    "vague-word",
    "dash-join",
)
SOFT_RULES = ("passive-voice", "compound-aspect", "vague-word", "dash-join")

# 情态是内容，不是含糊：这些词永不标记（`请求可能已失败。` 必须干净）。
MODALS = ("可能", "也许", "有时", "倾向于", "似乎", "大概", "或许")
# 含情态词，但匹配时被 MODALS 豁免。
VAGUE_WORDS = ("若干", "一些", "相关", "适当", "必要时", "可能", "也许")

_CJK = re.compile(r"[\u4e00-\u9fff]")
_FENCE = re.compile(r"```.*?```", re.S)
_INLINE_CODE = re.compile(r"`[^`\n]*`")
_URL = re.compile(r"https?://\S+")
_SEMI = re.compile("；")
_NOM = re.compile(
    r"(?:进行|加以|作出|予以|给予|开展)[^，。；！？、\n]{0,12}?"
    r"(?:分析|检查|处理|验证|确认|评估|判断|修改|更新|删除|配置|设置|构建|编译|测试|"
    r"检索|扫描|说明|记录|汇报|比较|对比|优化|清理|统计|整理|管理|查看|读取|写入|"
    r"加载|渲染|生成)"
)
_MKT = re.compile(
    "无缝|强大|赋能|极致|丝滑|一站式|全方位|颠覆|领先|顶级|完美|优雅|卓越"
)
_EMPTY = re.compile(
    "需要注意的是|值得一提的是|需要说明的是|众所周知|不难看出|在一定程度上|"
    "某种意义上|综上所述|总的来说|总而言之"
)
_COMPOUND = re.compile("已经[^。！？\n]{0,12}?了|正在[^。！？\n]{0,12}?中")
_PASSIVE = re.compile("被")
_DASH = re.compile("—+")
_LEN_SKIP = set(" \t\r\n*_`")
_STOP = set("。！？\n")


def _load(filename: str, modname: str):
    """按路径加载兄弟脚本，取其顶层函数复用（与 `lint-fn-name.py` 同法）。"""
    path = Path(__file__).with_name(filename)
    spec = importlib.util.spec_from_file_location(modname, path)
    if spec is None or spec.loader is None:
        raise ImportError(f"无法载入 {path}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


mask_rust = _load("lint-fn-length.py", "lint_fn_length").mask_rust
test_regions = _load("lint-fn-name.py", "lint_fn_name").test_regions


def _slice_lines(src: str, start: int, end: int) -> tuple[str, list[int]]:
    """逐字符记录源行号（原始字符串用：内容不做转义展开）。"""
    line = src.count("\n", 0, start) + 1
    chars: list[str] = []
    lines: list[int] = []
    for ch in src[start:end]:
        if ch == "\n":
            line += 1
        chars.append(ch)
        lines.append(line)
    return "".join(chars), lines


def _decode_literal(src: str, quote: int) -> tuple[str, list[int], int]:
    """`src[quote] == '"'`：返回 (展开转义后的内容, 每字符源行号, 闭引号后一位)。"""
    n = len(src)
    line = src.count("\n", 0, quote) + 1
    chars: list[str] = []
    lines: list[int] = []
    k = quote + 1
    while k < n:
        ch = src[k]
        if ch == "\\" and k + 1 < n:
            nxt = src[k + 1]
            # 行续接：`\` + 换行 + 后随空白整段消失（Rust 语义）
            if nxt == "\n":
                k += 2
                line += 1
                while k < n and src[k] in " \t\r\n":
                    if src[k] == "\n":
                        line += 1
                    k += 1
                continue
            chars.append("\n" if nxt == "n" else (" " if nxt == "t" else nxt))
            lines.append(line)
            k += 2
            continue
        if ch == '"':
            return "".join(chars), lines, k + 1
        if ch == "\n":
            line += 1
        chars.append(ch)
        lines.append(line)
        k += 1
    return "".join(chars), lines, n


def rust_strings(src: str) -> list[dict]:
    """扫出 Rust 源码里的字符串字面量（含 `r#"…"#` 原始串），跳过注释与字符字面量。"""
    out: list[dict] = []
    i, n = 0, len(src)
    while i < n:
        if src.startswith("//", i):
            j = src.find("\n", i)
            i = n if j == -1 else j
            continue
        if src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            i = j
            continue
        c = src[i]
        prev_ident = i > 0 and (src[i - 1].isalnum() or src[i - 1] == "_")
        if not prev_ident and c in "brc":
            p = 1 if c in "bc" else 0
            if p and (i + 1 >= n or src[i + 1] != "r"):
                p = 0
            if src.startswith("r", i + p):
                k = i + p + 1
                hashes = 0
                while k < n and src[k] == "#":
                    hashes, k = hashes + 1, k + 1
                if k < n and src[k] == '"':
                    closing = '"' + "#" * hashes
                    end = src.find(closing, k + 1)
                    if end == -1:
                        end, after = n, n
                    else:
                        after = end + len(closing)
                    text, lines = _slice_lines(src, k + 1, end)
                    out.append({"text": text, "lines": lines, "offset": k})
                    i = after
                    continue
        if c == '"' or (c in "bc" and not prev_ident and i + 1 < n and src[i + 1] == '"'):
            quote = i if c == '"' else i + 1
            text, lines, after = _decode_literal(src, quote)
            out.append({"text": text, "lines": lines, "offset": i})
            i = after
            continue
        if c == "'" or (c in "bc" and not prev_ident and i + 1 < n and src[i + 1] == "'"):
            k = i + (1 if c == "'" else 2)
            if k < n and src[k] == "\\":
                if src.startswith("u{", k + 1):
                    end = src.find("}", k + 3)
                    k = n if end == -1 else end + 1
                else:
                    k += 2
            else:
                k += 1
            if k < n and src[k] == "'":
                i = k + 1
                continue
        i += 1
    return out


def rust_prompt_texts(src: str) -> list[dict]:
    """只留中文字符串字面量，且跳过 `#[cfg(test)] mod` 块。"""
    regions = test_regions(mask_rust(src))
    return [
        s
        for s in rust_strings(src)
        if _CJK.search(s["text"]) and not any(a < s["offset"] < b for a, b in regions)
    ]


def scrub(text: str) -> str:
    """把代码块 / 行内代码 / URL 换成等长空白（位置与行号不变，规则不吃它们）。"""
    keep = [True] * len(text)
    for rx in (_FENCE, _INLINE_CODE, _URL):
        for m in rx.finditer(text):
            for k in range(m.start(), m.end()):
                keep[k] = False
    return "".join(
        ch if keep[i] or ch == "\n" else " " for i, ch in enumerate(text)
    )


def sentences(text: str) -> list[tuple[int, str]]:
    """按 `。！？` 与换行切句，返回 (起始偏移, 句文本)。"""
    out: list[tuple[int, str]] = []
    start = 0
    for i, ch in enumerate(text):
        if ch in _STOP:
            out.append((start, text[start:i]))
            start = i + 1
    if start < len(text):
        out.append((start, text[start:]))
    return [(s, t) for s, t in out if t.strip(" \t*-+>#")]


def _measure(sentence: str) -> int:
    return sum(1 for ch in sentence.lstrip(" \t*#->+") if ch not in _LEN_SKIP)


def _spans(text: str, rx: re.Pattern) -> list[tuple[int, int, str]]:
    return [(m.start(), m.end(), m.group(0)) for m in rx.finditer(text)]


def _vague_spans(text: str) -> list[tuple[int, int, str]]:
    """含糊词命中；落在情态词里的（可能 / 也许）豁免。"""
    modal = [(a, b) for a, b, _ in _spans(text, re.compile("|".join(MODALS)))]
    out: list[tuple[int, int, str]] = []
    for word in VAGUE_WORDS:
        for m in re.finditer(re.escape(word), text):
            if any(a <= m.start() and m.end() <= b for a, b in modal):
                continue
            out.append((m.start(), m.end(), word))
    return sorted(out)


def scan_text(text: str, max_chars: int, disabled: set[str]) -> list[dict]:
    """扫一段文本，返回 [{rule, severity, offset, match}]（按偏移升序）。"""
    out: list[dict] = []

    def add(rule: str, offset: int, match: str) -> None:
        if rule in disabled:
            return
        sev = "soft" if rule in SOFT_RULES else "hard"
        out.append({"rule": rule, "severity": sev, "offset": offset, "match": match})

    clean = scrub(text)
    for offset, _, m in _spans(clean, _SEMI):
        add("semicolon", offset, m)
    for offset, sent in sentences(clean):
        if _measure(sent) > max_chars:
            # 展示用原文（`clean` 里反引号内容已置空白）
            add("long-sentence", offset, text[offset : offset + len(sent)].strip()[:80])
    for offset, _, m in _spans(clean, _NOM):
        add("nominalization", offset, m)
    for offset, _, m in _spans(clean, _MKT):
        add("marketing-adjective", offset, m)
    for offset, _, m in _spans(clean, _EMPTY):
        add("empty-phrase", offset, m)
    for offset, _, m in _spans(clean, _PASSIVE):
        add("passive-voice", offset, m)
    for offset, _, m in _spans(clean, _COMPOUND):
        add("compound-aspect", offset, m)
    for offset, _, m in _vague_spans(clean):
        add("vague-word", offset, m)
    for offset, _, m in _spans(clean, _DASH):
        add("dash-join", offset, m)
    out.sort(key=lambda f: (f["offset"], f["rule"]))
    return out


def oversized(name: str, size: int, limit: int) -> bool:
    """尺寸门：`AGENTS.md` 超限即失败（其它文件不受限）。"""
    return name == "AGENTS.md" and size > limit


def _fn_spec_spans(src: str) -> list[tuple[int, int]]:
    """`fn spec(&self) -> ToolSpec` 函数体的字节区间（大括号配对，在掩码后的源上找）。

    不能只看 `ToolSpec::new(` 后的字面量：`grep.rs` 把描述先 `let description =
    format!(…)` 再传变量，那样会整块漏掉。
    """
    masked = mask_rust(src)
    out: list[tuple[int, int]] = []
    for m in re.finditer(r"fn\s+spec\s*\(\s*&?self\s*\)\s*->\s*ToolSpec", masked):
        k = masked.find("{", m.end())
        if k == -1:
            continue
        depth, j = 0, k
        while j < len(masked):
            if masked[j] == "{":
                depth += 1
            elif masked[j] == "}":
                depth -= 1
                if depth == 0:
                    out.append((m.start(), j + 1))
                    break
            j += 1
    return out


def spec_descriptions(src: str) -> list[dict]:
    """只取 `fn spec(&self) -> ToolSpec` 函数体内的中文字符串字面量（工具描述与 schema）。

    只扫这里，不扫错误文案与日志 —— 后者不进模型提示词。
    """
    regions = test_regions(mask_rust(src))
    spans = _fn_spec_spans(src)
    return [
        s
        for s in rust_strings(src)
        if _CJK.search(s["text"])
        and not any(a < s["offset"] < b for a, b in regions)
        and any(a < s["offset"] < b for a, b in spans)
    ]


def is_spec_only(path: Path) -> bool:
    """只扫 `ToolSpec` 描述的源文件（错误文案、日志不进模型提示词）。"""
    s = path.as_posix()
    return any(s.startswith(d) for d in SPEC_ONLY_DIRS) or any(
        s.endswith(f) for f in SPEC_ONLY_FILES
    )


def scan_path(path: Path, max_chars: int, disabled: set[str]) -> tuple[list[dict], bool]:
    """返回 (findings, 是否触发 AGENTS.md 尺寸门)。"""
    size_bad = oversized(path.name, path.stat().st_size, SIZE_LIMIT_BYTES)
    text = path.read_text(encoding="utf-8", errors="ignore")
    found: list[dict] = []
    if path.suffix == ".rs":
        picked = spec_descriptions(text) if is_spec_only(path) else rust_prompt_texts(text)
        for s in picked:
            lines = s["lines"]
            for f in scan_text(s["text"], max_chars, disabled):
                off = f["offset"]
                line = lines[off] if off < len(lines) else (lines[-1] if lines else 1)
                found.append({**f, "path": str(path), "line": line})
        return found, size_bad
    for f in scan_text(text, max_chars, disabled):
        line = text.count("\n", 0, f["offset"]) + 1
        found.append({**f, "path": str(path), "line": line})
    return found, size_bad


def collect(paths: list[str]) -> list[Path]:
    files: list[Path] = []
    for root in paths:
        p = Path(root)
        if not p.exists():
            continue
        if p.is_file():
            files.append(p)
        else:
            files.extend(
                sorted(f for f in p.rglob("*") if f.suffix in (".rs", ".md"))
            )
    return [f for f in files if "target" not in f.parts]


def verdict(hard_count: int, baseline: int, size_bad: bool) -> int:
    """退出码：尺寸门或硬违规超基线即 1。"""
    return 1 if size_bad or hard_count > baseline else 0


SELF_TEST_SRC = """\
// 注释里的中文；不该被扫到。
/* 块注释：进行无缝分析 */
const A: &str = "先构建；再测试。";
const B: &str = "english only.";
const C: &str = "读文件前先确认路径。\\
             不要猜。";
#[cfg(test)]
mod tests {
    const D: &str = "测试里的中文；不扫。";
}
"""


def self_test() -> int:
    fails: list[str] = []

    def expect(name: str, cond: bool) -> None:
        if not cond:
            fails.append(name)

    def rules(text: str, max_chars: int = 40, disabled: tuple[str, ...] = ()) -> list[str]:
        return [f["rule"] for f in scan_text(text, max_chars, set(disabled))]

    def hard(text: str, max_chars: int = 40, disabled: tuple[str, ...] = ()) -> list[str]:
        return [
            f["rule"]
            for f in scan_text(text, max_chars, set(disabled))
            if f["severity"] == "hard"
        ]

    expect("情态句必须干净", rules("请求可能已失败。") == [])
    expect("情态句（也许 / 倾向于）也必须干净", rules("也许会超时，工具倾向于先重试。") == [])
    expect("空文本不炸", scan_text("", 40, set()) == [])
    expect("白文本不炸", rules("   \n\t \n") == [])
    expect("semicolon 必须命中", "semicolon" in hard("先构建；再测试。"))
    expect(
        "long-sentence 必须命中",
        "long-sentence" in hard("这一句故意写得很长把它撑过四十个字符以致于一定会被这条规则抓到。", 20),
    )
    expect("短句不误报", hard("读文件前先确认路径。") == [])
    expect("nominalization 必须命中", "nominalization" in hard("对日志进行分析。"))
    expect("marketing-adjective 必须命中", "marketing-adjective" in hard("提供无缝的体验。"))
    expect("empty-phrase 必须命中", "empty-phrase" in hard("需要注意的是，这里要小心。"))
    expect("行内代码内不扫", rules("运行 `a；b 进行无缝分析` 再看。") == [])
    expect("代码块内不扫", rules("```\n先构建；进行无缝分析\n```\n") == [])
    expect("URL 内不扫", rules("见 https://example.com/a；b 的说明。") == [])
    expect(
        "建议类只报不拦",
        hard("文件被删除。") == [] and "passive-voice" in rules("文件被删除。"),
    )
    # 每条建议规则都必须同时满足两件事：命中、且绝不进 hard（否则会变成会拦的硬规则）。
    for text, rule in [
        ("已经完成了。", "compound-aspect"),
        ("先读文件 —— 再写。", "dash-join"),
        ("检查相关文件。", "vague-word"),
    ]:
        expect(f"{rule} 是建议（命中）", rule in rules(text))
        expect(f"{rule} 永不拦截", rule not in hard(text))
        expect(f"{rule} 在 SOFT_RULES 里", rule in SOFT_RULES)
    expect("--disable 生效", hard("先构建；再测试。", disabled=("semicolon",)) == [])
    texts = [s["text"] for s in rust_prompt_texts(SELF_TEST_SRC)]
    expect("只摘中文字符串（注释 / 英文 / cfg(test) 排除）", len(texts) == 2)
    expect("行续接被合并", any(t == "读文件前先确认路径。不要猜。" for t in texts))
    expect("baseline 边界：等于基线通过", verdict(3, 3, False) == 0)
    expect("baseline 边界：超基线失败", verdict(4, 3, False) == 1)
    expect("尺寸门：超限即失败", verdict(0, 99, True) == 1)
    expect(
        "尺寸门阈值：AGENTS.md 超 15360 字节才算超限",
        oversized("AGENTS.md", SIZE_LIMIT_BYTES + 1, SIZE_LIMIT_BYTES)
        and not oversized("AGENTS.md", SIZE_LIMIT_BYTES, SIZE_LIMIT_BYTES)
        and not oversized("other.md", 99_999, SIZE_LIMIT_BYTES),
    )
    if fails:
        print("self-test FAIL: " + " / ".join(fails), file=sys.stderr)
        return 1
    print("self-test OK")
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description="提示词文本 lint：硬违规超基线或 AGENTS.md 超尺寸即失败"
    )
    ap.add_argument("--baseline", type=int, default=0, help="允许的硬违规总数上限（默认 0）")
    ap.add_argument(
        "--max-chars", type=int, default=DEFAULT_MAX_CHARS, help="单句最大字符数（默认 40）"
    )
    ap.add_argument("--paths", nargs="*", default=list(ROOTS), help="扫描路径（默认三条提示词文本）")
    ap.add_argument("--disable", default="", help="禁用规则（逗号分隔）")
    ap.add_argument("--json", action="store_true", help="输出 JSON")
    ap.add_argument("--no-soft", action="store_true", help="不列出建议类（只报不拦）")
    ap.add_argument("--limit", type=int, default=0, help="只显示前 N 条硬违规（0=全部）")
    ap.add_argument("--self-test", action="store_true", help="跑内置扫描器自测")
    args = ap.parse_args(argv)

    if args.self_test:
        return self_test()

    disabled = {r.strip() for r in args.disable.split(",") if r.strip()}
    unknown = disabled - set(ALL_RULES)
    if unknown:
        print(f"未知规则: {', '.join(sorted(unknown))}", file=sys.stderr)
        return 2

    findings: list[dict] = []
    size_bad = False
    for f in collect(args.paths):
        got, bad = scan_path(f, args.max_chars, disabled)
        findings.extend(got)
        size_bad = size_bad or bad
    findings.sort(key=lambda v: (v["path"], v["line"], v["rule"]))
    hardv = [f for f in findings if f["severity"] == "hard"]
    soft = [f for f in findings if f["severity"] == "soft"]
    code = verdict(len(hardv), args.baseline, size_bad)

    if args.json:
        print(
            json.dumps(
                {
                    "hard": len(hardv),
                    "soft": len(soft),
                    "baseline": args.baseline,
                    "size_failed": size_bad,
                    "findings": findings,
                },
                ensure_ascii=False,
                indent=2,
            )
        )
        return code

    shown = hardv[: args.limit] if args.limit else hardv
    for v in shown:
        print(f"hard  {v['path']}:{v['line']}  {v['rule']:18s} {v['match']}")
    if not args.no_soft:
        for v in soft:
            print(f"soft  {v['path']}:{v['line']}  {v['rule']:18s} {v['match']}")
    if size_bad:
        print(f"\n尺寸门: 某个 AGENTS.md 超过 {SIZE_LIMIT_BYTES} 字节", file=sys.stderr)
    if len(hardv) > args.baseline:
        print(
            f"\n提示词文本 lint: 硬违规 {len(hardv)} 条，超过基线 {args.baseline}"
            f"（另有建议 {len(soft)} 条）",
            file=sys.stderr,
        )
    else:
        print(
            f"提示词文本 lint: 硬违规 {len(hardv)} 条 ≤ 基线 {args.baseline}，单句上限 {args.max_chars}"
            f"（建议 {len(soft)} 条只报不拦）"
        )
    return code


if __name__ == "__main__":
    sys.exit(main())
