#!/usr/bin/env python3
"""全量测试的**默认入口**（跨平台：unix 与 Windows 用同一条命令）。

    python3 scripts/par-test.py                  # 全量
    python3 scripts/par-test.py --jobs 4         # 指定并行度
    python3 scripts/par-test.py --no-build       # 跳过构建（二进制已是最新时）
    python3 scripts/par-test.py --no-lint        # 跳过四条 lint 与零 warning 门
    python3 scripts/par-test.py --no-default-features
    python3 scripts/par-test.py -- --ignored     # 追加参数原样传给每个测试二进制

# 为什么不用 `cargo test --workspace`

`cargo test` 对各个测试二进制是**串行**的（先 lib 单测，再逐个 `tests/*.rs`），
于是总耗时 = 各二进制耗时**之和**。而单个二进制内部的用例本来就已经并行
（libtest 默认 `test-threads` = CPU 核数）。本脚本补上**跨二进制**的并行。

实测（8 核 Android，1545 用例，热缓存）：`cargo test --workspace` ≈ 34s，
本脚本 8 路 ≈ 7.4s。用例完全相同 —— 差别只在调度方式，不是「少跑了」。

# 开跑前先过四条 lint

函数长度（超过 100 代码行、排除空行与注释行）、函数名长度（非测试 fn 名 > 32 字符，
测试函数豁免）、提示词文本（硬违规不得高于 `--baseline 0`，另带 `AGENTS.md` 15,360 字节
尺寸门）、注释块（连续注释块与裸 TODO 超基线 840）—— 一律失败，免得超长函数 /
超长名在测试全绿时照样长起来。每条都先跑它自己的 `--self-test`：lint 自己坏了
（漏报 / 误报）比没有它更危险。

构建后还要求**零 warning**（`scripts/lint-warnings.py`）：复用 `--message-format=json`
那份输出，不额外编译。有告警就会淹没新告警 —— 「反正一直有」比没有更难发现。

# 跨平台的两处差别

· **临时目录**：`TMPDIR` 是 unix 的写法，Windows 上 Rust 的 `std::env::temp_dir()` 读
  `TEMP`（回落 `TMP`）。三个一律钉到仓库 `./tmp/tmpdir`，`GIT_CEILING_DIRECTORIES`
  同 unix 钉 `./tmp`（否则仓内临时目录会让「非 git 目录」类用例向上找到本仓 `.git`）。
  unix 上 `.cargo/config.toml` 的 runner 也做同一件事，重复设无害。
· **默认并行度**：unix 8，Windows 2。Windows 上并发子进程互相拖慢（实测单进程
  `ys-agent --json` 8s、6 个并发时每个 19s）⇒ 取 2 路保守值。

构建走 `scripts/cargo-build.sh`（AGENTS.md：不裸 cargo —— 它管 `target/debug/deps`
的 `.rcgu.o` 条目数，超阈值先清 workspace 成员）。Windows 上没有 `sh`，故优先找
Git Bash 来跑它，找不到才退回直接 `cargo`（此时那条门禁不生效）。

退出码：0 = 全部通过；1 = lint 未通过、有构建 warning、有二进制失败或有构建错误。
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORK = ROOT / "tmp" / "tmpdir"
OUTSIDE = ROOT / "tmp" / "outside"

# Windows 上并发子进程互相拖慢（6 个并发时每个 19s），故默认 2 路。
DEFAULT_JOBS = 2 if sys.platform == "win32" else 8

# (脚本名, 额外参数, 中文名) —— 顺序即报告顺序。
LINTS = [
    ("lint-fn-length", [], "函数长度 lint"),
    ("lint-fn-name", [], "函数名 lint"),
    ("lint-prompt-text", ["--baseline", "0", "--no-soft"], "提示词文本 lint"),
    ("lint-comments", ["--baseline", "840"], "注释块 lint"),
]

# 仓库根残留的相对路径测试夹具：它们本该落在 `./tmp` 里。
STRAY_PREFIXES = ("yushan_rel_tmp", "yushan_rel_fetched", "yushan_rel_tmpdir")


def say(msg: str = "") -> None:
    print(msg, flush=True)


def fail(msg: str) -> None:
    print(msg, file=sys.stderr, flush=True)
    sys.exit(1)


def child_env() -> dict[str, str]:
    """测试二进制要继承的环境：临时目录与本仓边界都钉在 `./tmp` 内。"""
    env = os.environ.copy()
    tmp = str(WORK)
    env["TMPDIR"] = tmp
    env["TEMP"] = tmp
    env["TMP"] = tmp
    env["GIT_CEILING_DIRECTORIES"] = str(ROOT / "tmp")
    return env


def find_posix_shell() -> str | None:
    """能跑 `scripts/cargo-build.sh` 的 POSIX shell（Windows 上只有 Git Bash 算）。"""
    gate = ROOT / "scripts" / "cargo-build.sh"
    if not gate.exists():
        return None
    if sys.platform != "win32":
        return "/bin/sh"
    candidates: list[str] = []
    for base in (os.environ.get("ProgramFiles"), os.environ.get("ProgramFiles(x86)"),
                 os.path.join(os.environ.get("LOCALAPPDATA", ""), "Programs")):
        if base:
            candidates.append(os.path.join(base, "Git", "bin", "bash.exe"))
    # Git for Windows 常常只把 `cmd\git.exe` 放进 PATH ⇒ 从它反推 Git 根。
    git = _which("git")
    if git:
        git_root = str(Path(git).resolve().parent.parent)
        candidates.append(os.path.join(git_root, "bin", "bash.exe"))
        candidates.append(os.path.join(git_root, "usr", "bin", "bash.exe"))
    for cand in candidates:
        # 系统 `System32\bash.exe` 是 WSL，会编出 Linux 产物 —— 不能给它这个脚本。
        if os.path.isfile(cand) and "system32" not in cand.lower():
            return cand
    return None


def _which(name: str) -> str | None:
    for dirpath in os.environ.get("PATH", "").split(os.pathsep):
        cand = os.path.join(dirpath, name)
        if os.path.isfile(cand):
            return cand
        if sys.platform == "win32":
            for ext in (".exe", ".cmd", ".bat"):
                if os.path.isfile(cand + ext):
                    return cand + ext
    return None


def run(argv: list[str], env: dict[str, str] | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(
        argv, cwd=str(ROOT), env=env, capture_output=True,
        text=True, encoding="utf-8", errors="replace",
    )


def run_lints() -> None:
    py = sys.executable
    for name, extra, label in LINTS:
        script = str(ROOT / "scripts" / f"{name}.py")
        st = run([py, script, "--self-test"])
        if st.returncode != 0:
            fail(f"par-test: ✗ {label}自测失败（scripts/{name}.py 自身坏了）")
        r = run([py, script] + extra)
        if r.returncode != 0:
            if r.stdout:
                print(r.stdout, end="")
            if r.stderr:
                print(r.stderr, end="", file=sys.stderr)
            fail(f"par-test: ✗ {label}未通过（见上）；只跑测试可加 --no-lint")
    say("par-test: 四条 lint 通过")


def build_args(no_default: bool) -> list[str]:
    argv = ["test", "--workspace", "--no-run", "--message-format=json"]
    if no_default:
        # workspace 级 `--no-default-features` 会连带关掉 ys-seabox 自己的 `cli`，
        # 它的 tests/macos_config_test.rs 就编译不过 ⇒ 必须把它排掉。
        argv += ["--no-default-features", "--exclude", "ys-seabox"]
    return argv


def cargo_argv(no_default: bool) -> list[str]:
    """构建命令：优先走 `cargo-build.sh` 那道门，没有 shell 才直接 cargo。"""
    args = build_args(no_default)
    shell = find_posix_shell()
    if shell:
        return [shell, "scripts/cargo-build.sh"] + args
    return ["cargo"] + args


def parse_build_output(raw: str) -> list[str]:
    exes: list[str] = []
    for line in raw.splitlines():
        try:
            item = json.loads(line)
        except ValueError:
            continue
        if item.get("reason") != "compiler-artifact":
            continue
        if not (item.get("profile") or {}).get("test"):
            continue
        exe = item.get("executable")
        if exe:
            exes.append(exe)
    return exes


def print_build_errors(raw: str) -> None:
    """`--message-format=json` 会把 rustc / 链接器的 error 写进 stdout，必须单独摘出来。"""
    for line in raw.splitlines():
        try:
            item = json.loads(line)
        except ValueError:
            continue
        if item.get("reason") != "compiler-message":
            continue
        msg = item.get("message") or {}
        if msg.get("level") != "error":
            continue
        text = msg.get("rendered") or msg.get("message") or ""
        if text:
            print(text, end="" if text.endswith("\n") else "\n", file=sys.stderr)


def build(no_default: bool, do_lint: bool) -> list[str]:
    say("par-test: 构建测试二进制")
    res = run(cargo_argv(no_default))
    if res.returncode != 0:
        print(f"par-test: 构建失败（退出码 {res.returncode}）", file=sys.stderr)
        if res.stderr:
            print(res.stderr, end="", file=sys.stderr)
        print_build_errors(res.stdout)
        sys.exit(1)

    exes = parse_build_output(res.stdout)
    if not exes:
        fail("par-test: 没有找到测试二进制")

    if do_lint:
        warnings = ROOT / "tmp" / "tmpdir" / f"yushan-par-test-build.{os.getpid()}.json"
        warnings.parent.mkdir(parents=True, exist_ok=True)
        warnings.write_text(res.stdout, encoding="utf-8")
        w = run([sys.executable, str(ROOT / "scripts" / "lint-warnings.py"), str(warnings)])
        try:
            warnings.unlink()
        except OSError:
            pass
        if w.returncode != 0:
            if w.stdout:
                print(w.stdout, end="")
            if w.stderr:
                print(w.stderr, end="", file=sys.stderr)
            sys.exit(1)
    return exes


def check_strays() -> None:
    stray = sorted(
        p.name for p in ROOT.iterdir()
        if p.is_dir() and p.name.startswith(STRAY_PREFIXES)
    )
    if stray:
        fail("par-test: 仓库根存在相对路径测试夹具残留\n  " + "\n  ".join(stray))


def run_one(exe: str, passthru: list[str], env: dict[str, str], keep: Path) -> str | None:
    """跑一个测试二进制；失败时把完整输出留档并返回它的名字。"""
    try:
        res = subprocess.run(
            [exe] + passthru, cwd=str(ROOT), env=env, capture_output=True,
            text=True, encoding="utf-8", errors="replace",
        )
    except OSError as exc:
        (keep / f"{Path(exe).name}.log").write_text(str(exc), encoding="utf-8")
        return Path(exe).name
    if res.returncode == 0:
        return None
    name = Path(exe).name
    (keep / f"{name}.log").write_text(res.stdout + "\n" + res.stderr, encoding="utf-8")
    return name


def summarize(failed: list[str], keep: Path) -> None:
    if not failed:
        say("par-test: 全部通过")
        return
    print(f"par-test: {len(failed)} 个测试二进制失败", file=sys.stderr)
    marks = ("test ", "failures:", "---- ", "thread ", "assertion", "error:")
    for name in sorted(failed):
        print(f"===== {name} =====", file=sys.stderr)
        log = keep / f"{name}.log"
        if not log.exists():
            continue
        shown = 0
        for line in log.read_text(encoding="utf-8", errors="replace").splitlines():
            if not line.startswith(marks) or shown >= 20:
                continue
            # libtest 先把通过的用例逐行打完，再用同一个 `test X ... ` 前缀报失败。
            # 不过滤 ok 行，20 行额度会被通过用例占满，失败用例的名字反而看不到。
            if line.startswith("test ") and line.rstrip().endswith("... ok"):
                continue
            print(f"  {line}", file=sys.stderr)
            shown += 1
    print(f"完整输出已保留在 {keep}/*.log", file=sys.stderr)


def main() -> int:
    argv = sys.argv[1:]
    passthru: list[str] = []
    if "--" in argv:
        cut = argv.index("--")
        passthru = argv[cut + 1:]
        argv = argv[:cut]

    parser = argparse.ArgumentParser(add_help=True, prog="par-test.py")
    parser.add_argument("--jobs", "-j", type=int, default=None)
    parser.add_argument("--no-build", action="store_true")
    parser.add_argument("--no-lint", action="store_true")
    parser.add_argument("--no-default-features", action="store_true")
    parser.add_argument("legacy_jobs", nargs="?", type=int)
    opts = parser.parse_args(argv)
    explicit = opts.jobs if opts.jobs is not None else opts.legacy_jobs
    if explicit is not None and explicit < 1:
        fail("par-test: --jobs 必须 ≥ 1")
    jobs = explicit if explicit is not None else DEFAULT_JOBS

    WORK.mkdir(parents=True, exist_ok=True)
    OUTSIDE.mkdir(parents=True, exist_ok=True)
    check_strays()
    env = child_env()

    if not opts.no_lint:
        run_lints()

    cache = WORK / ("yushan-par-test-exes.cache.nodefault" if opts.no_default_features
                    else "yushan-par-test-exes.cache")
    if opts.no_build:
        if not cache.exists():
            fail("par-test: --no-build 但没有缓存清单，先跑一次不带它的")
        # `utf-8-sig`：缓存文件带 BOM 时首个路径前会粘上一个不可见字符，找不到文件。
        exes = [line for line in cache.read_text(encoding="utf-8-sig").splitlines() if line.strip()]
    else:
        exes = build(opts.no_default_features, not opts.no_lint)
        cache.write_text("\n".join(exes) + "\n", encoding="utf-8")

    if not exes:
        fail("par-test: 没有找到测试二进制")

    extra = ("，透传参数: " + " ".join(passthru)) if passthru else ""
    say(f"par-test: {len(exes)} 个测试二进制，并行度 {jobs}{extra}")

    keep = WORK / f"yushan-par-test-keep.{os.getpid()}"
    keep.mkdir(parents=True, exist_ok=True)
    for old in keep.glob("*.log"):
        try:
            old.unlink()
        except OSError:
            pass

    with ThreadPoolExecutor(max_workers=jobs) as pool:
        results = list(pool.map(lambda e: run_one(e, passthru, env, keep), exes))
    failed = [name for name in results if name]

    summarize(failed, keep)
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
