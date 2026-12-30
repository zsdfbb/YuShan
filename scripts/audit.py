#!/usr/bin/env python3
"""只读审计工具，四个子命令，不改任何源码。

comments  查违反「注释最多一行」的位置，--json 输出结构化结果供派发（扫描跳过 target 与 `.yushan/worktree` 副本）
cost      按单价把真实会话的 token 拆成金额，指出钱花在哪
cd-rate   统计真实会话里 bash 调用的 cd 前缀率，量「冗余 cd」的尺子
ram       在伪终端里起各个 coding CLI，对比启动 RSS，零 API 调用
"""
from __future__ import annotations

import argparse
import glob
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import time
from collections import Counter, defaultdict
from pathlib import Path

# ---------------------------------------------------------------- comments

COMMENTS_ROOTS = ("crates", "adapters", "apps")
DOC = re.compile(r"^\s*///")
INNER = re.compile(r"^\s*//!")
INLINE = re.compile(r"^\s*//(?!/)")
BARE_TODO = re.compile(r"^\s*//+\s*(TODO|FIXME|XXX|HACK)\s*$")
CLOSER = re.compile(r"^\s*(//[^/!]|///|//!)")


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
        m = CLOSER.match(line)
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


def comments_main(args: argparse.Namespace) -> int:
    files: list[Path] = []
    for root in args.paths:
        p = Path(root)
        if p.is_file():
            files.append(p)
        else:
            files.extend(sorted(p.rglob("*.rs")))
    files = [f for f in files if not skip_path(f)]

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


# ---------------------------------------------------------------- cost

PRICE_HIT = 0.02
PRICE_MISS = 1.00
PRICE_OUT = 4.00

COST_DEFAULT_LOG_DIR = os.path.expanduser("~/.yushan/logs")
COST_DEFAULT_SESSION_DIR = os.path.expanduser("~/.yushan/sessions")


def read_round_usage(log_dir: str) -> tuple[dict[str, Counter], dict[str, str], dict[str, str]]:
    per_session: dict[str, Counter] = {}
    models: dict[str, str] = {}
    providers: dict[str, str] = {}
    for path in sorted(glob.glob(os.path.join(log_dir, "debug-*.jsonl"))):
        session = os.path.basename(path)[len("debug-") : -len(".jsonl")]
        acc: Counter = Counter()
        with open(path, errors="ignore") as fh:
            for line in fh:
                try:
                    rec = json.loads(line)
                except ValueError:
                    continue
                ev = rec.get("ev")
                # 模型名 / provider 只在 run_start 里；一个会话可能多次 run（`/new`、resume）。
                if ev == "run_start":
                    if name := rec.get("gen_ai.request.model"):
                        models.setdefault(session, name)
                    if system := rec.get("gen_ai.system"):
                        providers.setdefault(session, system)
                    continue
                if ev != "round_usage":
                    continue
                acc["rounds"] += 1
                for key, field in (
                    ("in", "gen_ai.usage.input_tokens"),
                    ("out", "gen_ai.usage.output_tokens"),
                    ("reason", "gen_ai.usage.reasoning.output_tokens"),
                    ("hit", "gen_ai.usage.cache_read.input_tokens"),
                ):
                    value = rec.get(field)
                    if isinstance(value, int):
                        acc[key] += value
        if acc["rounds"]:
            per_session[session] = acc
    return per_session, models, providers


def read_content_split(session_dir: str, sessions: set[str]) -> Counter:
    acc = Counter()
    for path in sorted(glob.glob(os.path.join(session_dir, "*.jsonl"))):
        session = os.path.basename(path)[: -len(".jsonl")]
        if sessions and session not in sessions:
            continue
        with open(path, errors="ignore") as fh:
            for line in fh:
                try:
                    rec = json.loads(line)
                except ValueError:
                    continue
                if rec.get("type") == "meta":
                    continue
                role = rec.get("role")
                for block in rec.get("content") or []:
                    if "Text" in block:
                        key = "assistant_text" if role == "Assistant" else "user_text"
                        acc[key] += len(block["Text"].get("text") or "")
                    elif "ToolUse" in block:
                        acc["tool_args"] += len(json.dumps(block["ToolUse"].get("arguments")))
                    elif "ToolResult" in block:
                        acc["tool_result"] += len(block["ToolResult"].get("content") or "")
    return acc


def cost_main(args: argparse.Namespace) -> int:
    factor = 2.0 if args.peak else 1.0
    p_hit = args.price_hit * factor
    p_miss = args.price_miss * factor
    p_out = args.price_out * factor

    per_session, models, providers = read_round_usage(args.log_dir)
    if not per_session:
        print(f"没有找到带 usage 读数的日志（{args.log_dir}）", file=sys.stderr)
        return 1

    # 筛模型名而非 provider 名：`deepseek-*` 可能经内置 `deepseek` 或 `opencode-go` 网关接入。
    if not args.provider_all:
        per_session = {
            s: v
            for s, v in per_session.items()
            if (models.get(s) or "").startswith(args.model_prefix)
        }
    if args.model:
        keep = {s for s, m in models.items() if args.model in m}
        per_session = {s: v for s, v in per_session.items() if s in keep}
    if not per_session:
        print(
            f"没有模型名以 {args.model_prefix!r} 开头的会话读数"
            "（用 --provider-all 看全量）",
            file=sys.stderr,
        )
        return 1

    total = Counter()
    silent: list[str] = []  # 有轮但没有 usage 读数（provider 未上报）
    for session, acc in per_session.items():
        if acc["in"] == 0 and acc["out"] == 0 and acc["hit"] == 0:
            silent.append(f"{session} ({models.get(session, '?')})")
            continue
        for key in ("in", "out", "reason", "hit", "rounds"):
            total[key] += acc[key]

    hit = total["hit"]
    miss = max(0, total["in"] - hit)
    out = total["out"]
    reason = total["reason"]

    content = read_content_split(args.session_dir, set(per_session))
    # 字符比例折算到 provider 报的 output 上，只用于输出内部排序，不改总额。
    args_tok = content["tool_args"] // 3
    text_tok = content["assistant_text"] // 3
    denom = reason + args_tok + text_tok
    scale = out / denom if denom else 0.0
    args_est = args_tok * scale
    text_est = text_tok * scale

    cost_hit = hit * p_hit / 1e6
    cost_miss = miss * p_miss / 1e6
    cost_reason = reason * p_out / 1e6
    cost_args = args_est * p_out / 1e6
    cost_text = text_est * p_out / 1e6
    cost_out = out * p_out / 1e6
    grand = cost_hit + cost_miss + cost_out

    def pct(value: float) -> float:
        return 100.0 * value / grand if grand else 0.0

    rows = [
        ("输入 · 缓存命中", hit, p_hit, cost_hit),
        ("输入 · 未命中", miss, p_miss, cost_miss),
        ("输出 · reasoning", reason, p_out, cost_reason),
        ("输出 · 工具调用参数", args_est, p_out, cost_args),
        ("输出 · 可见正文", text_est, p_out, cost_text),
    ]

    if args.json:
        print(
            json.dumps(
                {
                    "sessions": len(per_session) - len(silent),
                    "rounds": total["rounds"],
                    "peak": args.peak,
                    "rows": [
                        {"name": n, "tokens": round(t), "price": p, "cost": round(c, 4), "pct": round(pct(c), 2)}
                        for n, t, p, c in rows
                    ],
                    "total_cost": round(grand, 4),
                    "silent_sessions": silent,
                },
                ensure_ascii=False,
                indent=2,
            )
        )
        return 0

    print(f"会话 {len(per_session) - len(silent)} 个 / {total['rounds']} 轮　"
          f"单价：缓存命中 {p_hit} / 未命中 {p_miss} / 输出 {p_out} 元每百万"
          f"{'（高峰 ×2）' if args.peak else '（闲置时段）'}")
    print()
    print(f"{'构成':22}{'token':>14}{'单价':>8}{'元':>9}{'占比':>8}")
    print("-" * 61)
    for name, tokens, price, cost in rows:
        print(f"{name:22}{tokens:14,.0f}{price:8.2f}{cost:9.2f}{pct(cost):7.1f}%")
    print("-" * 61)
    print(f"{'合计':22}{'':14}{'':8}{grand:9.2f}  100.0%")
    print()
    print(f"缓存命中率 {100 * hit / total['in'] if total['in'] else 0:.1f}%　"
          f"reasoning 占 output {100 * reason / out if out else 0:.1f}%")
    print(f"★ 全部关闭思考可省 {cost_reason:.2f} 元（{pct(cost_reason):.1f}%）")
    print(f"△ 少调工具（参数随之减少）最多省 {cost_args:.2f} 元（{pct(cost_args):.1f}%）")
    print(f"✗ 削减叙述与正文最多省 {cost_text:.2f} 元（{pct(cost_text):.1f}%）—— 不值得优先动")
    if silent:
        print()
        print(f"⚠️ {len(silent)} 个会话无 usage 读数（provider 未上报，不计入、不当 0）：")
        for item in silent[:8]:
            print(f"   - {item}")
        if len(silent) > 8:
            print(f"   …… 另 {len(silent) - 8} 个")
    return 0


# ---------------------------------------------------------------- cd-rate

CD_RATE_DOC = """统计真实会话里 `bash` 调用的 `cd` 前缀率 —— 量「冗余 `cd`」这件事的尺子。

用法：
    python3 scripts/audit.py cd-rate                       # 默认 ~/.yushan/sessions
    python3 scripts/audit.py cd-rate --dir <目录>
    python3 scripts/audit.py cd-rate --workspace /Users/zs/Develop/YuShan
    python3 scripts/audit.py cd-rate --json

为什么要它：此前判断「模型还加不加 `cd <工作目录> &&`」只能靠临时接缝跑变体实验 ——
每格 n=1、花 API 额度、还曾被 429 打断。而**真实会话本来就落盘**，里面有全部调用
原文。这个脚本把那把尺子换成零成本的长期度量。

度量边界（结论强度全靠它，别越过）：
  1. **跨模型不可比** —— 实测 MiniMax-M3 44 次调用 0 次前缀，deepseek-flash 则九成
     带前缀。这是两个对象，不是两张配置。
  2. **跨任务不可比** —— 单问句任务与开放式探索任务的调用数、钉位置倾向都不同。
  3. 只能**同模型、同任务型、改动前后**对照，且采集多个会话。
  4. 旧格式会话没有 meta 行（首行就是 `{"role":…}`）⇒ provider/model 记为 `?`，
     不得并入任何模型的分组。
  5. 会话里过长的工具结果可能被省略（`[[earlier tool result elided …]]`）⇒
     `after_note` 是**下界**。

输出列：
  calls      该会话的 bash 调用数（只数 Assistant 消息里的 ToolUse，不数结果回显）
  cd         以 `cd` 开头的调用数
  first_cd   第一个带 `cd` 的调用是第几次（1-based；0 = 全程没有）
  cd_root    其中 `cd <workspace> && …` 形态的次数（只在传了 --workspace 时有意义）
  after_note 首个含注记的结果之后，仍以 `cd` 开头的调用数
             （只在改动落地后的会话里可能非零；用于判定「给了事实之后行为变没变」）
"""

# 与 `adapters/tools-basic/src/bash.rs` 里的注记文案同源（改动文案时这里要跟着改）
NOTE_MARK = "[bash: this shell already started in"

# `cd` 之后的第一个词：引号形态，或到空白 / shell 元字符为止的裸词
CD_ARG = re.compile(r"""^\s*cd\s+("[^"]*"|'[^']*'|[^\s&;|<>]+)""")


def iter_records(path):
    with open(path, "r", encoding="utf-8", errors="replace") as fh:
        for line in fh:
            line = line.strip()
            if not line:
                continue
            try:
                yield json.loads(line)
            except json.JSONDecodeError:
                continue


def scan_session(path, workspace):
    provider = model = "?"
    calls = cds = cd_root = first_cd = after_note = 0
    note_seen = False  # 是否已经出现过「冗余 cd 注记」的工具结果

    for rec in iter_records(path):
        if rec.get("type") == "meta":
            provider = rec.get("provider") or "?"
            model = rec.get("model") or "?"
            continue

        for block in rec.get("content") or []:
            if not isinstance(block, dict):
                continue

            # 调用：Assistant 消息里的 ToolUse（结果回显不在其中，不会重复计数）
            use = block.get("ToolUse")
            if use and use.get("name") == "bash":
                cmd = (use.get("arguments") or {}).get("command")
                if not isinstance(cmd, str):
                    continue
                calls += 1
                if re.match(r"^\s*cd(\s|$)", cmd):
                    cds += 1
                    if first_cd == 0:
                        first_cd = calls
                    if note_seen:
                        after_note += 1
                    if workspace:
                        m = CD_ARG.match(cmd)
                        if m:
                            arg = m.group(1).strip("\"'")
                            cand = arg if os.path.isabs(arg) else os.path.join(workspace, arg)
                            if os.path.realpath(cand) == os.path.realpath(workspace):
                                cd_root += 1
                continue

            # 结果：User 消息里的 ToolResult（注记在这里，不在调用那一侧）
            result = block.get("ToolResult")
            if result and NOTE_MARK in (result.get("content") or ""):
                note_seen = True

    return provider, model, {
        "calls": calls,
        "cd": cds,
        "first_cd": first_cd,
        "cd_root": cd_root,
        "after_note": after_note,
    }


def cd_rate_main(args: argparse.Namespace) -> int:
    if not os.path.isdir(args.dir):
        print(f"会话目录不存在：{args.dir}", file=sys.stderr)
        return 2

    rows = []
    for name in sorted(os.listdir(args.dir)):
        if name.endswith(".jsonl"):
            provider, model, st = scan_session(os.path.join(args.dir, name), args.workspace)
            rows.append({"session": name, "provider": provider, "model": model, **st})

    if args.as_json:
        print(json.dumps(rows, ensure_ascii=False, indent=2))
        return 0

    print(f"{'session':30} {'provider/model':26} {'calls':>5} {'cd':>4} {'rate':>6} "
          f"{'cd_root':>7} {'first_cd':>8} {'after_note':>10}")
    for r in rows:
        rate = f"{100 * r['cd'] / r['calls']:.0f}%" if r["calls"] else "-"
        print(f"{r['session']:30} {r['provider'] + '/' + r['model']:26} {r['calls']:5} "
              f"{r['cd']:4} {rate:>6} {r['cd_root']:7} {r['first_cd']:8} {r['after_note']:10}")

    print("\n按模型分组（跨模型不可比，只能同模型看改动前后）：")
    groups = defaultdict(lambda: {"sessions": 0, "calls": 0, "cd": 0, "cd_root": 0, "first_cd": []})
    for r in rows:
        if r["calls"] == 0:
            continue
        g = groups[f"{r['provider']}/{r['model']}"]
        g["sessions"] += 1
        g["calls"] += r["calls"]
        g["cd"] += r["cd"]
        g["cd_root"] += r["cd_root"]
        g["first_cd"].append(r["first_cd"])
    for key, g in sorted(groups.items()):
        rate = f"{100 * g['cd'] / g['calls']:.0f}%" if g["calls"] else "-"
        print(f"  {key:30} sessions={g['sessions']} calls={g['calls']:4} cd={g['cd']:4} "
              f"({rate}) cd_root={g['cd_root']:4} first_cd={g['first_cd']}")
    return 0


# ---------------------------------------------------------------- ram

RAM_DOC = """对比同类 coding agent CLI 的启动内存。

每个 CLI 在 `script(1)` 分配的伪终端里起 TUI，等固定秒数后采一次样，不发起任何模型调用。

# 统计口径

**RSS 合计**，含目标进程的全部相关进程。两个容易踩的坑：

1. **有的 CLI 会把辅助进程重新挂到 init / systemd 下**（Codex 的 `app-server` daemon
   就是这样，200 MiB 左右）。只按 `ppid` 往下走会漏掉它，数字少一半。
   所以除了进程树，还要把「名字匹配目标」的进程一并计入。
2. **匹配必须带边界**。`pi` 这个裸词会撞上 `pipewire`、`pipewire-pulse` 之类。

只算进程、不算线程 —— 线程与进程共享 RSS，逐个计入会重复计数。

用法：
    python3 scripts/audit.py ram                  # 默认清单，每个跑 1 遍
    python3 scripts/audit.py ram --rounds 3       # 每个跑 3 遍看稳定性
    python3 scripts/audit.py ram -v               # 逐个进程打印
    python3 scripts/audit.py ram yushan:./target/release/ys-agent

每条参数形态 `<标签>:<命令>`。每轮会先清掉上一轮残留的同名进程，否则会把旧进程算进来。
某个 CLI 没装就跳过并说明，不算失败。
"""

RAM_HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# (标签, 命令, 进程匹配正则)。正则要用进程命令行去匹配，带边界。
RAM_DEFAULT = [
    ("yushan", os.path.join(RAM_HERE, "target/release/ys-agent"), r"ys-agent"),
    ("codewhale", "codewhale", r"codewhale"),
    ("pi", "pi", r"(^|[\s/])pi(\s|$)"),
    ("claude", "claude", r"claude"),
    ("codex", "codex", r"codex"),
    ("opencode", "opencode", r"opencode"),
]


def snapshot():
    """pid -> (ppid, rss_kb, cmdline)。只看进程（Tgid == pid）。"""
    table = {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        try:
            with open(f"/proc/{pid}/status") as f:
                status = f.read()
            if int(re.search(r"Tgid:\s*(\d+)", status).group(1)) != pid:
                continue  # 线程
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                cmd = f.read().replace(b"\0", b" ").decode("utf-8", "replace").strip()
        except (OSError, AttributeError):
            continue  # 采样途中退出
        rss = re.search(r"VmRSS:\s*(\d+)", status)
        table[pid] = (
            int(re.search(r"PPid:\s*(\d+)", status).group(1)),
            int(rss.group(1)) if rss else 0,
            cmd,
        )
    return table


def ancestors():
    """本脚本及其祖先链。命令行里含目标名字（比如脚本参数），必须排除。"""
    table, chain, pid = snapshot(), set(), os.getpid()
    while pid:
        chain.add(pid)
        pid = table[pid][0] if pid in table else 0
    return chain


def matched(pattern, skip):
    """名字匹配目标的进程。`script(1)` 只是分配伪终端的脚手架，不算。"""
    return {
        pid: v
        for pid, v in snapshot().items()
        if pid not in skip and "script -qec" not in v[2] and re.search(pattern, v[2], re.I)
    }


def measure(cmd, pattern, settle):
    skip = ancestors()
    for pid in matched(pattern, skip):  # 清场：上一轮的残留会把数字抬高
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass
    time.sleep(1.5)
    subprocess.Popen(
        ["script", "-qec", cmd, "/dev/null"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    try:
        time.sleep(settle)
        return matched(pattern, ancestors())
    finally:
        for pid in matched(pattern, ancestors()):
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass


def ram_main(args: argparse.Namespace) -> int:
    targets = []
    for spec in args.targets or [f"{label}:{cmd}" for label, cmd, _ in RAM_DEFAULT]:
        label, _, cmd = spec.partition(":")
        if not cmd:
            label, cmd = spec, spec
        pattern = next((p for l, _, p in RAM_DEFAULT if l == label), re.escape(label))
        targets.append((label, cmd, pattern))

    for label, cmd, pattern in targets:
        exe = cmd.split()[0]
        if os.sep in exe and not os.access(exe, os.X_OK):
            print(f"{label}: 跳过（{exe} 不存在或不可执行）")
            continue
        if os.sep not in exe and shutil.which(exe) is None:
            print(f"{label}: 跳过（PATH 上无 {exe}）")
            continue
        for i in range(args.rounds):
            procs = measure(cmd, pattern, args.settle)
            tag = f"{label} #{i + 1}" if args.rounds > 1 else label
            total = sum(v[1] for v in procs.values()) / 1024
            print(f"{tag}: {total:.0f} MiB, {len(procs)} 个进程")
            if args.verbose:
                for pid, (_, rss, c) in sorted(procs.items(), key=lambda x: -x[1][1]):
                    print(f"   {rss / 1024:6.0f} MiB  {pid:>7}  {c[:80]}")
    return 0


# ---------------------------------------------------------------- 入口


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        description="只读审计工具集；各子命令的参数见 audit.py <子命令> --help",
    )
    sub = ap.add_subparsers(dest="command", required=True, metavar="{comments,cost,cd-rate,ram}")

    p = sub.add_parser("comments", help="注释规则审计：定位违反「最多一行」的位置")
    p.add_argument("--json", action="store_true")
    p.add_argument("--paths", nargs="*", default=list(COMMENTS_ROOTS))
    p.add_argument("--limit", type=int, default=0, help="只显示前 N 条（0=全部）")
    p.set_defaults(func=comments_main)

    p = sub.add_parser("cost", help="按单价拆解会话成本构成", description="按单价拆解会话成本构成")
    p.add_argument("--log-dir", default=COST_DEFAULT_LOG_DIR)
    p.add_argument("--session-dir", default=COST_DEFAULT_SESSION_DIR)
    p.add_argument("--model", default="", help="只统计模型名含该子串的会话")
    p.add_argument(
        "--model-prefix",
        default="deepseek",
        help="只统计模型名以该前缀开头的会话（默认 deepseek —— 唯一优化标准）",
    )
    p.add_argument(
        "--provider-all",
        action="store_true",
        help="不限模型（金额列不可信，仅看 token 分布）",
    )
    p.add_argument("--peak", action="store_true", help="高峰时段（单价 ×2）")
    p.add_argument("--price-hit", type=float, default=PRICE_HIT)
    p.add_argument("--price-miss", type=float, default=PRICE_MISS)
    p.add_argument("--price-out", type=float, default=PRICE_OUT)
    p.add_argument("--json", action="store_true")
    p.set_defaults(func=cost_main)

    p = sub.add_parser(
        "cd-rate",
        help="统计 bash 调用的 cd 前缀率",
        description=CD_RATE_DOC,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    p.add_argument(
        "--dir",
        default=os.environ.get("YUSHAN_SESSIONS_DIR") or os.path.expanduser("~/.yushan/sessions"),
    )
    p.add_argument(
        "--workspace",
        default=None,
        help="用于把前缀分成「cd 到工作目录本身」与其他（不传则 cd_root 恒 0）",
    )
    p.add_argument("--json", action="store_true", dest="as_json")
    p.set_defaults(func=cd_rate_main)

    p = sub.add_parser(
        "ram",
        help="对比 coding CLI 启动内存",
        description=RAM_DOC,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    p.add_argument("targets", nargs="*", help="<标签>:<命令>；缺省跑内置清单")
    p.add_argument("--settle", type=float, default=6, help="启动后等多少秒采样（默认 6）")
    p.add_argument("--rounds", type=int, default=1, help="每个跑几遍（默认 1）")
    p.add_argument("-v", "--verbose", action="store_true", help="逐个进程打印")
    p.set_defaults(func=ram_main)

    return ap


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    rc = args.func(args)
    return 0 if rc is None else rc


if __name__ == "__main__":
    sys.exit(main())
