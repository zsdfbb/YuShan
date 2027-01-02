#!/usr/bin/env python3
"""从本仓库源码构建并安装二进制（Windows / Linux / macOS 通用）。

# 用法

    python3 scripts/install.py                  # 默认装 ys-agent
    python3 scripts/install.py weixin-channel   # 装 ys-weixin-channel
    python3 scripts/install.py hooks            # 装 git 钩子（改 core.hooksPath，不构建）
    python3 scripts/install.py all              # 两个二进制（钩子有单独目标）
    python3 scripts/install.py --dest DIR       # 换安装目录（等价 --prefix DIR）
    python3 scripts/install.py --dry-run        # 只报告将做什么，不构建、不落盘
    python3 scripts/install.py --uninstall      # 删除已安装的二进制
    python3 scripts/install.py --no-deps        # 构建依赖只检查、不自动装
    python3 scripts/install.py --optional-deps  # 顺带装可选运行期依赖（rg/fd/tesseract）
    python3 scripts/install.py --no-path        # 不把安装目录写进用户 PATH（仅 Windows）

# 设计取舍

- **不联网下载二进制**：只从当前 checkout 构建（ADR-0015 的自我定位）。升级 = `git pull`
  后重跑本脚本，它会原地覆盖安装。
- **一份代码三平台**：原先 `install.sh` / `install.ps1` / `install.cmd` 三份实现各自
  会漂移（Windows 侧漏了可选依赖报告、`ys-seabox` 也没跟着装）；合并后平台差异只在
  工具链检查、替换方式与 PATH 三处按 `IS_WIN` / `IS_MAC` 分支。
- **默认只装一个目标**：`weixin-channel` 要 spawn `ys-agent` 才能工作，两个组件的
  安装时机由用户决定；要两个都装就显式写 `all`。git 钩子不在 `all` 里 ——
  它改的是仓库 git 配置，与装二进制无关，各自单独跑。
- **可重复执行**：构建走 cargo 增量，安装用 临时文件 + `os.replace` 原子替换
  （Windows 上正在运行的 .exe 不能覆盖，改成先改名成 `.old` 再写）。
- 二进制名 = crate 名，都带 `ys-` 前缀；目录名不带，故 `dir`（目录）与 `crate` 分开。
- `ys-agent` 目标顺带构建安装 `ys-seabox`（独立 CLI crate，给其他服务用；
  `ys-agent` 自己走库，不 fork 它）—— `extra` 字段。
- **构建依赖缺了就装，可选依赖默认只报告**：Linux 上缺 `build-essential` /
  `pkg-config` / `libssl-dev` 时自动 `apt-get install`（`--no-deps` 关掉，别的发行版
  不猜包管理器、只给命令）；`rg` / `fd` / `tesseract` 缺了只是能力降级（ADR-0015
  明确不下载），默认列出缺口与命令，要本脚本装就加 `--optional-deps`。
"""
from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

MIN_RUST = (1, 88)  # 与 Cargo.toml 的 `rust-version` 一致
IS_WIN = os.name == "nt"
IS_MAC = sys.platform == "darwin"
EXE = ".exe" if IS_WIN else ""
SELF = "scripts\\install.py" if IS_WIN else "scripts/install.py"

# 目标短名 → 规范名。`all` 展开成两个二进制目标（顺序即执行顺序）。
ALIASES = {
    "ys-agent": ("ys-agent",),
    "coding-agent": ("ys-agent",),
    "coding": ("ys-agent",),
    "weixin-channel": ("weixin-channel",),
    "weixin": ("weixin-channel",),
    "hooks": ("hooks",),
    "all": ("ys-agent", "weixin-channel"),
}

# 目标表：目录名 → crate 名 / 附加二进制 / 状态目录 / 是否靠 spawn ys-agent 工作。
# 目录名与 crate 名不一致（`apps/weixin-channel` vs `ys-weixin-channel`），故两者分开。
BINARIES = {
    "ys-agent": {
        "dir": "apps/ys-agent",
        "crate": "ys-agent",
        "extra": ("ys-seabox",),
        "state": ".yushan",
        "needs_agent": False,
    },
    "weixin-channel": {
        "dir": "apps/weixin-channel",
        "crate": "ys-weixin-channel",
        "extra": (),
        "state": ".ys-weixin-channel",
        "needs_agent": True,
    },
}

# 缺了只是降级（ADR-0015：不下载）的运行期可选依赖。
OPTIONAL_DEPS = (
    {
        "name": "git",
        "check": lambda: shutil.which("git"),
        "apt": "git",
        "brew": "git",
        "winget": "Git.Git",
        "effect": "依赖 git 的功能不可用（git 钩子 / worktree / 提交相关）",
    },
    {
        "name": "ripgrep",
        "check": lambda: shutil.which("rg"),
        "apt": "ripgrep",
        "brew": "ripgrep",
        "winget": "BurntSushi.ripgrep.MSVC",
        "effect": "grep 降级为 POSIX grep（不读 .gitignore，大仓库慢）",
    },
    {
        "name": "fd",
        "check": lambda: shutil.which("fd") or shutil.which("fdfind"),
        "apt": "fd-find",
        "brew": "fd",
        "winget": "sharkdp.fd",
        "effect": "find 降级为 POSIX find（不读 .gitignore）",
    },
    {
        "name": "tesseract",
        "check": lambda: shutil.which("tesseract"),
        "apt": "tesseract-ocr tesseract-ocr-chi-sim",
        "brew": "tesseract tesseract-lang",
        "winget": "UB-Mannheim.TesseractOCR",
        "effect": "ocr 工具不可用（无 OCR 后端）",
    },
)

EXAMPLES = """\
例：
  python3 scripts/install.py                     # 默认装 ys-agent
  python3 scripts/install.py weixin-channel all  # 也可一次给多个目标
  python3 scripts/install.py --dest ~/bin        # 换安装目录
  python3 scripts/install.py --dry-run           # 只看计划
  python3 scripts/install.py hooks --status      # 查 git 钩子
  python3 scripts/install.py ys-agent --uninstall
"""


def say(msg: str = "") -> None:
    print(msg, flush=True)


def step(msg: str) -> None:
    print(f"\n==> {msg}", flush=True)


def die(msg: str) -> None:
    print(f"错误: {msg}", file=sys.stderr, flush=True)
    raise SystemExit(1)


# ---- 参数 ------------------------------------------------------------------
def parse_args(argv: list[str]) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        prog="install.py",
        description="从本仓库源码构建并安装 ys-agent / ys-weixin-channel（Windows / Linux / macOS）。",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=EXAMPLES,
    )
    p.add_argument("targets", nargs="*", metavar="目标",
                   help="ys-agent（默认）/ weixin-channel / hooks / all，可给多个")
    p.add_argument("--dest", "--prefix", "-Dest", dest="dest", metavar="DIR",
                   help="换安装目录")
    p.add_argument("--dry-run", "-DryRun", action="store_true",
                   help="只报告将做什么，不构建、不落盘")
    p.add_argument("--uninstall", "-Uninstall", action="store_true",
                   help="删除已安装的二进制（不碰状态目录）")
    p.add_argument("--no-deps", "-NoDeps", action="store_true",
                   help="构建依赖只检查、不自动装")
    p.add_argument("--optional-deps", action="store_true",
                   help="顺带装可选运行期依赖（rg / fd / tesseract）")
    p.add_argument("--no-path", "-NoPath", action="store_true",
                   help="不把安装目录写进用户 PATH（仅 Windows）")
    p.add_argument("--status", action="store_true", help="hooks：查看 core.hooksPath")
    p.add_argument("--install", dest="hk_install", action="store_true",
                   help="hooks：安装（默认动作）")
    try:
        return p.parse_intermixed_args(argv)
    except AttributeError:  # Python < 3.7 没有 intermixed：目标名写在选项后面才需要它
        return p.parse_args(argv)


def resolve_targets(raw: list[str]) -> list[str]:
    parts: list[str] = [] if raw else ["ys-agent"]
    for item in raw:
        parts += [s.strip().lower() for s in item.split(",") if s.strip()]
    if not parts:
        parts = ["ys-agent"]
    if "all" in parts and len(parts) > 1:
        die("all 不能与其它目标同时给（它已包含 ys-agent / weixin-channel）")
    out: list[str] = []
    for name in parts:
        if name not in ALIASES:
            die(f"未知目标: {name}（可选 ys-agent / weixin-channel / hooks / all）")
        for canon in ALIASES[name]:
            if canon not in out:
                out.append(canon)
    return out


def check_repo(targets: list[str]) -> None:
    cargo_toml = ROOT / "Cargo.toml"
    if not cargo_toml.is_file():
        die(f"找不到 {cargo_toml} —— 请在仓库的 checkout 里运行（git clone 后执行 "
            f"{'python' if IS_WIN else 'python3'} {SELF}）")
    members = cargo_toml.read_text(encoding="utf-8", errors="ignore")
    for t in targets:
        if t == "hooks":
            if not (ROOT / "scripts" / "git-hooks").is_dir():
                die(f"找不到 {ROOT / 'scripts' / 'git-hooks'}")
        elif BINARIES[t]["dir"] not in members:
            die(f"{ROOT} 不是 YuShan 仓库（workspace 成员表里没有 {BINARIES[t]['dir']}）")


def read_version() -> str:
    path = ROOT / "Cargo.toml"
    if not path.is_file():
        return ""
    m = re.search(r'^version\s*=\s*"(.+?)"', path.read_text(encoding="utf-8", errors="ignore"), re.M)
    return m.group(1) if m else ""


# ---- 安装目录 --------------------------------------------------------------
def resolve_dest(explicit: str | None) -> Path:
    raw = explicit or os.environ.get("YUSHAN_INSTALL_DIR")
    if not raw and IS_WIN:
        on_path = shutil.which("ys-agent.exe")
        if on_path:
            return Path(on_path).parent
        local = os.environ.get("LOCALAPPDATA")
        if local:
            return Path(local) / "Programs" / "yushan" / "bin"
    if not raw:
        return Path.home() / ".local" / "bin"
    return Path(os.path.abspath(os.path.expanduser(raw)))


def in_path(dirpath: Path) -> bool:
    want = os.path.normcase(str(dirpath).rstrip("\\/"))
    for part in os.environ.get("PATH", "").split(os.pathsep):
        if part and os.path.normcase(part.rstrip("\\/")) == want:
            return True
    return False


def add_to_user_path(dirpath: Path) -> bool:
    """把 dirpath 追加进用户级 PATH。原值可能是 REG_SZ / REG_EXPAND_SZ，按原类型写回。"""
    import winreg

    key = winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Environment", 0,
                         winreg.KEY_READ | winreg.KEY_SET_VALUE)
    try:
        try:
            raw, kind = winreg.QueryValueEx(key, "Path")
        except FileNotFoundError:
            raw, kind = "", winreg.REG_EXPAND_SZ
        parts = [p for p in str(raw).split(";") if p]
        want = str(dirpath).rstrip("\\")
        if any(p.rstrip("\\") == want for p in parts):
            return False
        parts.append(str(dirpath))
        winreg.SetValueEx(key, "Path", 0, kind, ";".join(parts))
        return True
    finally:
        key.Close()


# ---- 系统依赖 --------------------------------------------------------------
def os_release_ids() -> list[str]:
    path = Path("/etc/os-release")
    if not path.is_file():
        return []
    ids: list[str] = []
    for line in path.read_text(encoding="utf-8", errors="ignore").splitlines():
        if line.startswith(("ID=", "ID_LIKE=")):
            ids += line.split("=", 1)[1].replace('"', "").split()
    return ids


def is_debian_like() -> bool:
    return any(i in ("debian", "ubuntu") for i in os_release_ids())


def missing_build_pkgs() -> list[str]:
    """Linux 缺哪些构建包（判定条件与包名必须分开写：libssl-dev 看头文件，不是看命令）。"""
    if not sys.platform.startswith("linux"):
        return []
    missing: list[str] = []
    if not shutil.which("cc"):
        missing.append("build-essential")
    if not shutil.which("pkg-config"):
        missing.append("pkg-config")
    has_openssl = False
    if shutil.which("pkg-config"):
        # reqwest 默认 native-tls ⇒ openssl-sys 要头文件；pkg-config 自己缺时也把 libssl-dev 算上。
        has_openssl = subprocess.run(["pkg-config", "--exists", "openssl"],
                                     capture_output=True).returncode == 0
    if not has_openssl:
        missing.append("libssl-dev")
    return missing


def apt_install(pkgs: list[str]) -> None:
    prefix: list[str] = []
    if os.geteuid() != 0:
        if not shutil.which("sudo"):
            die(f"装包需要 root 但找不到 sudo。请以 root 执行：apt-get install -y {' '.join(pkgs)}")
        prefix = ["sudo"]
    env_prefix = [*prefix, "env", "DEBIAN_FRONTEND=noninteractive"]
    say(f"    {' '.join(prefix)} apt-get update")
    if subprocess.run([*env_prefix, "apt-get", "update", "-qq"]).returncode != 0:
        die("apt-get update 失败（看上面的 apt 输出：源或网络问题）")
    say(f"    {' '.join(prefix)} apt-get install -y {' '.join(pkgs)}")
    if subprocess.run([*env_prefix, "apt-get", "install", "-y", *pkgs]).returncode != 0:
        die(f"apt-get install {' '.join(pkgs)} 失败（看上面的 apt 输出）")


def ensure_build_deps(no_deps: bool, dry_run: bool) -> None:
    if IS_WIN:
        return
    if IS_MAC:
        if not shutil.which("cc"):
            die("找不到 C 链接器 cc。macOS：xcode-select --install")
        return

    missing = missing_build_pkgs()
    if not missing:
        say("    构建依赖齐备（cc / pkg-config / openssl 头文件）")
        return
    pkgs = " ".join(missing)
    # 只认 Debian/Ubuntu 的 apt；别的发行版不猜包管理器（包名还各不相同）。
    if not is_debian_like():
        die(f"缺少构建依赖：{pkgs}。本脚本只在 Debian/Ubuntu 上自动装包，"
            "别的发行版请自己装这些的 -dev / devel 包。")
    if no_deps:
        die(f"缺少构建依赖：{pkgs}。--no-deps 下不自动装，请执行：sudo apt-get install -y {pkgs}")
    if dry_run:
        say(f"    缺少构建依赖：{pkgs}")
        say(f"    dry-run 下不执行：sudo apt-get install -y {pkgs}")
        return

    step(f"安装构建依赖（{pkgs}）")
    apt_install(missing)
    # 装完复查：apt 部分成功时，故障得现在报，不要拖到编译期成为怪错。
    still = missing_build_pkgs()
    if still:
        die(f"apt 跑完仍缺：{' '.join(still)}。检查 apt 源 / 权限后重跑。")
    say("    构建依赖已就位")


def report_optional_deps(optional_deps: bool, dry_run: bool) -> None:
    missing = [d for d in OPTIONAL_DEPS if not d["check"]()]
    if not missing:
        return
    step("可选运行期依赖（缺了只降级，不影响安装）")
    for d in missing:
        say(f"    缺 {d['name']:<14} {d['effect']}")

    key = "winget" if IS_WIN else "brew" if IS_MAC else "apt"
    names = " ".join(d[key] for d in missing)
    if optional_deps and not IS_WIN and not IS_MAC and is_debian_like():
        apt_pkgs = [p for d in missing for p in d["apt"].split()]
        if dry_run:
            say(f"    dry-run 下不执行：sudo apt-get install -y {' '.join(apt_pkgs)}")
            return
        step(f"安装可选运行期依赖（{' '.join(apt_pkgs)}）")
        apt_install(apt_pkgs)
        return

    if IS_MAC:
        say(f"    装它们：brew install {names}")
    elif IS_WIN:
        say(f"    装它们：winget install {names}")
    elif is_debian_like():
        say(f"    装它们：sudo apt-get install -y {names}")
        if not optional_deps:
            say("    或加 --optional-deps 让本脚本装（仅 Debian/Ubuntu）。")
    else:
        say(f"    装它们：用你的包管理器装 {names}")


# ---- 工具链 ----------------------------------------------------------------
def ver_tuple(text: str) -> tuple[int, ...]:
    return tuple(int(n) for n in re.findall(r"\d+", text)) or (0,)


def has_msvc_linker() -> bool:
    """rustc 自己找链接器，但缺 VS Build Tools 时只会在构建末尾扔个 link.exe 报错。"""
    base = os.environ.get("ProgramFiles(x86)") or os.environ.get("ProgramFiles")
    if base:
        vswhere = Path(base) / "Microsoft Visual Studio" / "Installer" / "vswhere.exe"
        if vswhere.is_file():
            p = subprocess.run(
                [str(vswhere), "-products", "*", "-latest", "-property", "installationPath",
                 "-requires", "Microsoft.VisualStudio.Component.VC.Tools.x86.x64"],
                capture_output=True, text=True)
            if p.stdout.strip():
                return True
    return shutil.which("link.exe") is not None


def check_toolchain(no_deps: bool, dry_run: bool) -> None:
    if not shutil.which("cargo"):
        install_hint = ("https://rustup.rs" if IS_WIN else
                        "\n  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
                        '\n  source "$HOME/.cargo/env"')
        die(f"找不到 cargo。先装 Rust 工具链：{install_hint}")
    if not shutil.which("rustc"):
        die("找不到 rustc（cargo 存在但 rustc 缺失，检查 PATH）")

    p = subprocess.run(["rustc", "-vV"], capture_output=True, text=True)
    fields = dict(line.split(": ", 1) for line in p.stdout.splitlines() if ": " in line)
    rv = fields.get("release", "")
    if not rv:
        die("rustc 起不来（cargo 在 PATH 里但 rustc 无法运行）。常见原因：HOME 被改写"
            "（sudo / env -i），rustup 找不到已装工具链 —— 用普通用户、正常的 $HOME 重跑，"
            "或 rustup default stable")
    if ver_tuple(rv) < MIN_RUST:
        die(f"rustc {rv} 过旧，需 >= {MIN_RUST[0]}.{MIN_RUST[1]}（edition 2024）。"
            "升级：rustup update stable")

    ensure_build_deps(no_deps, dry_run)

    host = fields.get("host", "")
    if IS_WIN and host.endswith("-windows-msvc") and not has_msvc_linker():
        die("\n".join((
            "找不到 MSVC 链接器（VS Build Tools）。rustup 只装编译器，链接器靠 VS Build Tools：",
            "    winget install Microsoft.VisualStudio.2022.BuildTools",
            "    或装 Visual Studio 时勾「使用 C++ 的桌面开发」。装完先关掉再重开终端。",
            '    已装但仍报这个错：用 "x64 Native Tools Command Prompt" 重跑本脚本。')))

    cargo_ver = subprocess.run(["cargo", "--version"], capture_output=True,
                               text=True).stdout.split()
    say(f"    rustc {rv} / cargo {cargo_ver[1] if len(cargo_ver) > 1 else '未知'}")
    if host:
        say(f"    host {host}")
    if IS_WIN and host.endswith("-windows-msvc"):
        say("    MSVC 链接器已找到（rustc 自己调 link.exe，不需要 cc）")


# ---- 构建 ------------------------------------------------------------------
def find_git_bash() -> Path | None:
    """Git Bash 才跑得动 scripts/cargo-build.sh —— System32\\bash.exe 是 WSL，会编出 Linux 产物。"""
    candidates: list[Path] = []
    for base in (os.environ.get("ProgramFiles"), os.environ.get("ProgramFiles(x86)"),
                 os.path.join(os.environ.get("LOCALAPPDATA", ""), "Programs")):
        if base:
            candidates.append(Path(base) / "Git" / "bin" / "bash.exe")
    on_path = shutil.which("bash")
    if on_path:
        candidates.append(Path(on_path))
    # Git for Windows 常只把 cmd\git.exe 放进 PATH ⇒ 从它反推 Git 根目录。
    git = shutil.which("git")
    if git:
        git_root = Path(git).parent.parent
        candidates += [git_root / "bin" / "bash.exe", git_root / "usr" / "bin" / "bash.exe"]
    for cand in candidates:
        if cand.is_file() and not re.search(r"(?i)system32\\bash\.exe$", str(cand)):
            return cand
    return None


def cargo_build_args(pkgs: list[str]) -> list[str]:
    args = ["build", "--release", "--locked"]
    for pkg in pkgs:
        args += ["-p", pkg]
    return args


def build(pkgs: list[str]) -> None:
    """走仓库的统一入口（AGENTS.md：不裸 cargo build），没 Git Bash 时退回直接 cargo。"""
    gate = ROOT / "scripts" / "cargo-build.sh"
    bash = find_git_bash() if (IS_WIN and gate.is_file()) else None
    if not IS_WIN and gate.is_file() and os.access(gate, os.X_OK):
        cmd = [str(gate), *cargo_build_args(pkgs)]
    elif bash:
        cmd = [str(bash), "-c", 'cd "$1" || exit 1; shift; ./scripts/cargo-build.sh "$@"',
               "_", ROOT.as_posix(), *cargo_build_args(pkgs)]
    else:
        if IS_WIN:
            say("    （没找到 Git Bash，改用 cargo build 直跑）")
        cmd = ["cargo", *cargo_build_args(pkgs)]
    if subprocess.run(cmd, cwd=str(ROOT)).returncode != 0:
        die("构建失败")


# ---- 安装 / 自检 -----------------------------------------------------------
def place_binary(src: Path, dst: Path) -> str:
    dst.parent.mkdir(parents=True, exist_ok=True)
    if IS_WIN:
        return _place_windows(src, dst)
    tmp = dst.parent / f".{dst.name}.tmp.{os.getpid()}"
    try:
        shutil.copy2(src, tmp)
        os.chmod(tmp, 0o755)
        os.replace(tmp, dst)  # 原子替换：正在运行的旧二进制也能换掉
    finally:
        if tmp.exists():
            tmp.unlink()
    return f"已安装：{dst}"


def _place_windows(src: Path, dst: Path) -> str:
    aside = Path(str(dst) + ".old")
    # 上次留下的 .old 若已不被占用就顺手清掉（被占用时删不掉，留着不碍事）。
    if aside.exists():
        try:
            aside.unlink()
        except OSError:
            pass
    if not dst.exists():
        shutil.copy2(src, dst)
        return f"已安装：{dst}"
    try:
        shutil.copy2(src, dst)
        return f"已覆盖：{dst}"
    except OSError:
        # 运行中的 .exe 不能覆盖、但能改名 —— 先改名再写新文件。
        os.replace(dst, aside)
        shutil.copy2(src, dst)
        return f"已替换：{dst}（旧文件留在 {aside}，占用它的进程退出后可删）"


def self_test(path: Path) -> None:
    """`--help` 不联网、不读状态文件，适合做冒烟测试。"""
    code = subprocess.run([str(path), "--help"], capture_output=True).returncode
    if code != 0:
        die(f"{path} 自检失败（--help 退出码 {code}）")


def build_names(target: str) -> list[str]:
    info = BINARIES[target]
    return [info["crate"], *info["extra"]]


def install_target(target: str, dest: Path, version: str) -> None:
    info = BINARIES[target]
    step(f"安装 {info['crate']}")
    say(f"    源目录 : {ROOT}")
    say(f"    安装到 : {dest}")
    say(f"    版本   : {version or '未知'}")
    step("构建 release（首次全量编译约 2~5 分钟）")
    build(build_names(target))
    for name in build_names(target):
        built = ROOT / "target" / "release" / (name + EXE)
        if not built.is_file():
            die(f"构建结束但找不到 {built}")
        step(f"安装 {name} 到 {dest}")
        final = dest / (name + EXE)
        say("    " + place_binary(built, final))
        self_test(final)
        say(f"    已安装：{final}")


def uninstall_all(targets: list[str], dest: Path, dry_run: bool) -> None:
    """只删二进制，不碰状态目录（会话 / 凭证 / skill 属用户数据）。"""
    for t in targets:
        if t == "hooks":
            if dry_run:
                say("将清除 git 配置 core.hooksPath")
            else:
                subprocess.run(["git", "config", "--unset", "core.hooksPath"],
                               cwd=str(ROOT), capture_output=True)
                say("已卸载 git 钩子（core.hooksPath 已清除）")
            continue
        info = BINARIES[t]
        for name in build_names(t):
            path = dest / (name + EXE)
            if dry_run:
                say(f"将删除：{path}")
                continue
            if not path.exists():
                say(f"{path} 不存在，无需卸载")
            else:
                try:
                    path.unlink()
                    say(f"已删除：{path}")
                except OSError as e:
                    say(f"删不掉 {path}（正被占用？先关掉在跑的那个进程）：{e}")
            aside = Path(str(path) + ".old")
            if aside.exists():
                try:
                    aside.unlink()
                except OSError:
                    pass
        say(f"（未改动 ~/{info['state']}：用户数据保留）")


# ---- git 钩子 --------------------------------------------------------------
# git 不会自动加载仓库里的钩子（`.git/hooks/` 不受版本控制），故 clone 后必须跑一次。
def git_hooks(action: str, dry_run: bool) -> None:
    target = "scripts/git-hooks"
    if action == "status":
        p = subprocess.run(["git", "config", "--get", "core.hooksPath"],
                           cwd=str(ROOT), capture_output=True, text=True)
        current = p.stdout.strip()
        if current == target:
            say(f"已安装：core.hooksPath = {target}")
        else:
            say(f"未安装：core.hooksPath = {current or '（未设置）'}")
        return
    if dry_run:
        say("将设置 git 配置 core.hooksPath = scripts/git-hooks")
        return

    step("安装 git 钩子（core.hooksPath）")
    hooks_dir = ROOT / target
    files = sorted(f for f in hooks_dir.iterdir() if f.is_file())
    if not IS_WIN:
        for f in files:
            f.chmod(0o755)  # 钩子必须可执行，否则 git 静默跳过 —— 最容易踩的坑
    if subprocess.run(["git", "config", "core.hooksPath", target],
                      cwd=str(ROOT)).returncode != 0:
        die("写 git 配置失败（core.hooksPath）")
    say(f"已安装：core.hooksPath = {target}")
    say("  生效的钩子：" + " ".join(f.name for f in files))
    say("  跳过用 git push --no-verify")


# ---- 收尾：PATH + 下一步 ---------------------------------------------------
def report_path(dest: Path, added: bool, err: str, was_in_path: bool, no_path: bool) -> None:
    if IS_WIN:
        manual = ("[Environment]::SetEnvironmentVariable('Path', '" + str(dest) + ";' + "
                  "[Environment]::GetEnvironmentVariable('Path','User'), 'User')")
        if added:
            say("")
            say(f"已把 {dest} 写进用户级 PATH —— 新开的终端直接敲 ys-agent 就能用。")
        elif err:
            say("")
            say(f"写用户级 PATH 失败：{err}")
            say(f"  手动加： {manual}")
        elif not was_in_path:
            say("")
            say(f"提示：{dest} 不在 PATH 里（--no-path：没自动写）。要能直接敲 ys-agent，把它加进去：")
            say(f"  {manual}")
    elif not was_in_path:
        say("")
        say(f"提示：{dest} 不在 PATH 里。加一行到 ~/.zshrc 或 ~/.bashrc：")
        say(f'  export PATH="{dest}:$PATH"')


def report_next_steps(targets: list[str]) -> None:
    say("")
    say("下一步：")
    for t in targets:
        if t == "ys-agent":
            say("  [ys-agent]")
            say("    1) 启动后输入 /login 选 provider 并填 API key（凭证存在 ~/.yushan）")
            say('    2) ys-agent -p "这个项目是做什么的"    # 一次性输出')
        elif t == "weixin-channel":
            crate = BINARIES[t]["crate"]
            say("  [weixin-channel]")
            say(f"    1) {crate} login                 # 终端里出现二维码，手机微信扫它")
            say(f"    2) {crate} allow <你的 wxid>     # 白名单默认全拒，加自己")
            say(f"    3) {crate} run                   # 前台长轮询，手机给这个 ClawBot 发消息即可")
            check_agent_binary(crate)


def check_agent_binary(crate: str) -> None:
    """weixin-channel 靠 spawn ys-agent 跑回合，缺了它只提示、不代装。"""
    step("检查运行期依赖 ys-agent")
    found = shutil.which("ys-agent")
    if found:
        say(f"    已找到：{found}")
        return
    say("    警告：PATH 里找不到 ys-agent。")
    say(f"    本通道靠 spawn 它来跑回合，缺了它 `{crate} run` 会直接报错退出。")
    say(f"    装它：{'python' if IS_WIN else 'python3'} {SELF} ys-agent")


# ---- 主流程 ----------------------------------------------------------------
def print_plan(targets: list[str], dest: Path, version: str, bin_targets: list[str]) -> None:
    step("安装计划")
    say(f"    目标   : {' '.join(targets)}")
    say(f"    源目录 : {ROOT}")
    if bin_targets:
        say(f"    安装到 : {dest}")
    say(f"    版本   : {version or '未知'}")


def do_dry_run(args: argparse.Namespace, targets: list[str], dest: Path) -> None:
    bin_targets = [t for t in targets if t != "hooks"]
    if bin_targets:
        step("工具链检查")
        check_toolchain(args.no_deps, dry_run=True)
        report_optional_deps(args.optional_deps, dry_run=True)
        if IS_WIN and not args.no_path and not in_path(dest):
            say(f"将把 {dest} 追加进用户级 PATH（新终端生效）")
    say("")
    for t in targets:
        if t == "hooks":
            say("将设置 git 配置 core.hooksPath = scripts/git-hooks")
        else:
            for name in build_names(t):
                say(f"将构建并安装 {dest / (name + EXE)}")
    say("")
    say("dry-run：未构建、未写入任何文件。")


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    targets = resolve_targets(args.targets)
    check_repo(targets)
    dest = resolve_dest(args.dest)
    version = read_version()
    bin_targets = [t for t in targets if t != "hooks"]
    hook_action = "status" if args.status else "install"

    if args.uninstall:
        uninstall_all(targets, dest, args.dry_run)
        return 0

    if os.environ.get("SUDO_USER"):
        say("警告：正以 sudo 运行。rustup 工具链与 cargo 缓存都在 "
            f"{os.environ['SUDO_USER']} 的家目录，建议去掉 sudo 重跑。")

    # `hooks --status` 只是查询，别用安装计划淹没它。
    if not (hook_action == "status" and targets == ["hooks"]):
        print_plan(targets, dest, version, bin_targets)

    if args.dry_run:
        do_dry_run(args, targets, dest)
        return 0

    if bin_targets:
        step("检查工具链")
        check_toolchain(args.no_deps, dry_run=False)
        report_optional_deps(args.optional_deps, dry_run=False)

    path_added, path_err, was_in_path = False, "", True
    if IS_WIN and bin_targets:
        was_in_path = in_path(dest)
        if not was_in_path:
            if not args.no_path:
                try:
                    path_added = add_to_user_path(dest)
                except OSError as e:
                    path_err = str(e)
            # 当前进程同步一份：后面的 ys-agent 依赖检查靠它才看得到刚装的文件。
            os.environ["PATH"] = f"{dest}{os.pathsep}{os.environ.get('PATH', '')}"
    elif bin_targets:
        was_in_path = in_path(dest)

    for t in targets:
        if t == "hooks":
            git_hooks(hook_action, dry_run=False)
        else:
            install_target(t, dest, version)

    if bin_targets:
        report_path(dest, path_added, path_err, was_in_path, args.no_path)

    report_next_steps(targets)

    if len(targets) > 1:
        say("")
        say(f"已完成：{' '.join(targets)}")
    say("")
    say(f"升级：git pull 后重跑 {'python' if IS_WIN else 'python3'} {SELF} {' '.join(targets)}")
    say(f"卸载：{'python' if IS_WIN else 'python3'} {SELF} {' '.join(targets)} --uninstall")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
