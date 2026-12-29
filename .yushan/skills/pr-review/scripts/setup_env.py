#!/usr/bin/env python3
"""PR skill 的环境准备：按平台用官方维护方式安装 gh，并检查 git 与认证。

用法：
    python3 .yushan/skills/pr-review/scripts/setup_env.py
    python3 .yushan/skills/pr-merge/scripts/setup_env.py

幂等：依赖齐备时直接返回 0。装不上（无权限、沙箱拒绝、无包管理器）就打印
官方手动安装命令并返回 1，由用户放开权限或自己安装；不自行关沙箱或换写根绕路。
"""

from __future__ import annotations

import os
import platform
import shutil
import subprocess
import sys
from pathlib import Path

OFFICIAL_LINUX_DOCS = "https://github.com/cli/cli/blob/trunk/docs/install_linux.md"
OFFICIAL_WINDOWS_DOCS = "https://github.com/cli/cli/blob/trunk/docs/install_windows.md"


def run(cmd: list[str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(cmd, check=check, capture_output=True, text=True)


def run_bytes(cmd: list[str], *, check: bool = True) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(cmd, check=check, capture_output=True)


def say(msg: str) -> None:
    print(msg, flush=True)


def is_admin() -> bool:
    if os.name == "nt":
        try:
            return bool(run(["net", "session"], check=False).returncode == 0)
        except OSError:
            return False
    return os.geteuid() == 0


def sudo_prefix() -> list[str]:
    if is_admin():
        return []
    if shutil.which("sudo"):
        return ["sudo"]
    return []


def install_debian_official() -> bool:
    """Debian/Ubuntu/Mint：加 cli.github.com 官方 apt 源（系统自带 2.45.x 已失效）。"""
    su = sudo_prefix()
    if not su and not is_admin():
        return False
    keyring = "/etc/apt/keyrings/githubcli-archive-keyring.gpg"
    list_file = "/etc/apt/sources.list.d/github-cli.list"
    arch = run(["dpkg", "--print-architecture"]).stdout.strip()
    key_url = "https://cli.github.com/packages/githubcli-archive-keyring.gpg"
    try:
        run(su + ["mkdir", "-p", "-m", "755", "/etc/apt/keyrings"])
        data = run_bytes(["curl", "-fsSL", key_url]).stdout
        subprocess.run(
            su + ["tee", keyring], input=data, capture_output=True, check=True
        )
        run(su + ["chmod", "go+r", keyring])
        run(su + ["mkdir", "-p", "-m", "755", "/etc/apt/sources.list.d"])
        repo = f"deb [arch={arch} signed-by={keyring}] https://cli.github.com/packages stable main\n"
        subprocess.run(
            su + ["tee", list_file], input=repo, capture_output=True, text=True, check=True
        )
        run(su + ["apt-get", "update", "-qq"])
        run(su + ["env", "DEBIAN_FRONTEND=noninteractive", "apt-get", "install", "-y", "gh"])
        return True
    except (OSError, subprocess.CalledProcessError) as exc:
        say(f"  Debian 官方源安装失败：{exc}")
        return False


def install_rpm_official() -> bool:
    """Fedora/RHEL/CentOS/openSUSE：加 cli.github.com 官方 rpm 源。"""
    su = sudo_prefix()
    if not su and not is_admin():
        return False
    repo = "https://cli.github.com/packages/rpm/gh-cli.repo"
    try:
        if shutil.which("dnf5"):
            run(su + ["dnf5", "install", "dnf5-plugins"])
            run(su + ["dnf5", "config-manager", "addrepo", f"--from-repofile={repo}"])
            run(su + ["dnf5", "install", "gh"])
        elif shutil.which("dnf"):
            run(su + ["dnf", "install", "dnf-command(config-manager)"])
            run(su + ["dnf", "config-manager", "--add-repo", repo])
            run(su + ["dnf", "install", "gh"])
        elif shutil.which("yum"):
            if not shutil.which("yum-config-manager"):
                run(su + ["yum", "install", "yum-utils"])
            run(su + ["yum-config-manager", "--add-repo", repo])
            run(su + ["yum", "install", "gh"])
        elif shutil.which("zypper"):
            run(su + ["zypper", "addrepo", repo])
            run(su + ["zypper", "ref"])
            run(su + ["zypper", "install", "gh"])
        else:
            return False
        return True
    except (OSError, subprocess.CalledProcessError) as exc:
        say(f"  RPM 官方源安装失败：{exc}")
        return False


def install_homebrew() -> bool:
    if not shutil.which("brew"):
        return False
    try:
        run(["brew", "install", "gh"])
        return True
    except (OSError, subprocess.CalledProcessError) as exc:
        say(f"  Homebrew 安装失败：{exc}")
        return False


def install_winget() -> bool:
    if not shutil.which("winget"):
        return False
    try:
        run(["winget", "install", "--exact", "GitHub.cli", "--accept-source-agreements",
             "--accept-package-agreements"])
        return True
    except (OSError, subprocess.CalledProcessError) as exc:
        say(f"  winget 安装失败：{exc}")
        return False


def install_scoop() -> bool:
    if not shutil.which("scoop"):
        return False
    try:
        run(["scoop", "install", "gh"])
        return True
    except (OSError, subprocess.CalledProcessError) as exc:
        say(f"  scoop 安装失败：{exc}")
        return False


def install_choco() -> bool:
    if not shutil.which("choco"):
        return False
    su = sudo_prefix()
    try:
        run(su + ["choco", "install", "gh", "-y"])
        return True
    except (OSError, subprocess.CalledProcessError) as exc:
        say(f"  Chocolatey 安装失败：{exc}")
        return False


def os_family() -> str:
    system = platform.system()
    if system == "Darwin":
        return "macos"
    if system == "Windows":
        return "windows"
    if system != "Linux":
        return "unknown"
    text = ""
    for candidate in ("/etc/os-release", "/usr/lib/os-release"):
        if Path(candidate).is_file():
            text = Path(candidate).read_text(encoding="utf-8", errors="replace")
            break
    low = text.lower()
    if "id_like=" in low or "id=" in low:
        for line in low.splitlines():
            if line.startswith(("id_like=", "id=")):
                val = line.split("=", 1)[1].strip('"').strip("'")
                if any(k in val for k in ("debian", "ubuntu")):
                    return "debian"
                if any(k in val for k in ("rhel", "fedora", "suse", "amzn", "centos")):
                    return "rpm"
    return "linux-other"


def try_install(family: str) -> bool:
    if family == "debian":
        return install_debian_official()
    if family == "rpm":
        return install_rpm_official()
    if family == "macos":
        return install_homebrew()
    if family == "windows":
        return install_winget() or install_scoop() or install_choco()
    if family == "linux-other":
        return install_homebrew()
    return False


def manual_hints(family: str) -> None:
    say("")
    say("请放开权限或按官方维护方式手动安装后重跑本 skill：")
    if family == "debian":
        say("  Debian/Ubuntu/Mint（官方源，勿用系统自带 2.45.x）：")
        say("    sudo mkdir -p -m 755 /etc/apt/keyrings")
        say("    curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg \\")
        say("      | sudo tee /etc/apt/keyrings/githubcli-archive-keyring.gpg")
        say('    echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/githubcli-archive-keyring.gpg] \\')
        say('      https://cli.github.com/packages stable main" | sudo tee /etc/apt/sources.list.d/github-cli.list')
        say("    sudo apt update && sudo apt install gh")
        say(f"  详见 {OFFICIAL_LINUX_DOCS}")
    elif family == "rpm":
        say("  Fedora/RHEL/CentOS/openSUSE（官方源）：")
        say(f"    sudo dnf config-manager --add-repo https://cli.github.com/packages/rpm/gh-cli.repo && sudo dnf install gh")
        say(f"  详见 {OFFICIAL_LINUX_DOCS}")
    elif family == "macos":
        say("  macOS（官方 Homebrew）：brew install gh")
        say("  或下载官方安装包：https://github.com/cli/cli/releases/latest")
    elif family == "windows":
        say("  Windows（官方维护）：")
        say("    winget install --exact GitHub.cli")
        say("    scoop install gh  或  choco install gh")
        say("    或下载官方 MSI：https://github.com/cli/cli/releases/latest")
        say(f"  详见 {OFFICIAL_WINDOWS_DOCS}")
    else:
        say(f"  官方安装文档：{OFFICIAL_LINUX_DOCS}（或 Homebrew：brew install gh）")
    say("  装完执行 gh auth login 完成认证。")


def main() -> int:
    family = os_family()
    if not shutil.which("git"):
        say("✗ 缺少 git，请先安装 git 后重跑本 skill。")
        return 1
    say(f"平台：{platform.system()} / {family}")
    if shutil.which("gh"):
        ver = run(["gh", "--version"], check=False).stdout.splitlines()
        say(f"✓ gh 已安装：{ver[0] if ver else '未知版本'}")
    else:
        say("未找到 gh，尝试按官方维护方式安装…")
        if not try_install(family) or not shutil.which("gh"):
            manual_hints(family)
            say("✗ gh 安装失败，停下等待用户放开权限或手动安装。")
            return 1
        ver = run(["gh", "--version"], check=False).stdout.splitlines()
        say(f"✓ gh 安装成功：{ver[0] if ver else '未知版本'}")
    if run(["gh", "auth", "status"], check=False).returncode != 0:
        say("! gh 尚未认证，请执行 gh auth login；pr-merge 删除 PR 需要认证。")
    say("✓ 环境准备完成")
    return 0


if __name__ == "__main__":
    sys.exit(main())
