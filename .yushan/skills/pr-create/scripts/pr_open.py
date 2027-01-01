#!/usr/bin/env python3
"""提 PR 的确定性步骤：取改动清单 / 压成一条 commit / 推分支并开 PR。

三个子命令都在当前仓库里跑（主仓或受管树都行）：

    prep                              打印主线、base、要合入的改动清单
    squash --message-file <路径>      把工作区与本地全部改动压成一条 commit 并校验
    open --body-file <路径>           推远端分支并开 GitHub PR

退出码（判定只走退出码，正文不写判据散文）：

    0   通过
    10  缺 gh（请用户在自己终端跑 setup_env.py，它用 cli.github.com 官方源）
    11  user.email 未配置（不猜作者）
    12  主线分支名定不出（origin/HEAD 缺失，master / main 也不存在）
    14  没有可提的改动（工作区干净且不领先 base）
    15  当前在主线分支上（先切一个新分支）
    20  commit message 为空
    21  squash 后不是恰好一条 commit，或工作区不干净
    30  PR 正文缺段（为什么 / 改了什么 / 怎么验的 / 文档同步）
    31  git push 失败
    32  gh pr create 失败
    33  该分支已有开着的 PR

不写主线：不合入、不 --force、不改写别人已推送的提交。
"""
from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
from pathlib import Path

SETUP_ENV = ".yushan/skills/pr-review/scripts/setup_env.py"
# 主线探测与身份取法与 pr-review 共用一份实现。两个 skill 同目录并列，按相对位置导入。
PR_REVIEW_SCRIPTS = Path(__file__).resolve().parents[2] / "pr-review" / "scripts"
# PR 正文必须含的四段标签：CONTRIBUTING 的「提 PR」三段，加改动清单。
BODY_SECTIONS = ("为什么", "改了什么", "怎么验的", "文档同步")


def _load_shared():
    """取 pr_flow 的 `git` / `identity` / `mainline`，避免第二份主线兜底实现。"""
    sys.path.insert(0, str(PR_REVIEW_SCRIPTS))
    try:
        import pr_flow  # noqa: PLC0415
    except ImportError as exc:  # pragma: no cover - 目录被拆分时报错
        raise SystemExit(f"找不到共用的 pr_flow.py（应在 {PR_REVIEW_SCRIPTS}）：{exc}")
    return pr_flow.git, pr_flow.identity, pr_flow.mainline


git, identity, mainline = _load_shared()


def stop(code: int, text: str) -> int:
    print(f"停止[{code}]: {text}")
    return code


def gh(*args: str) -> tuple[int, str, str]:
    """跑一条 gh。与 `git` 同形：返回 (退出码, stdout, stderr)。"""
    p = subprocess.run(["gh", *args], capture_output=True, text=True)
    return p.returncode, p.stdout.strip(), p.stderr.strip()


def need_gh() -> bool:
    if shutil.which("gh"):
        return True
    print(f"停止[10]: 没有 gh。请用户在自己的终端（沙箱外）跑 python3 {SETUP_ENV}")
    return False


def base_commit(main: str) -> tuple[str, str]:
    """`origin/<主线>` 与 HEAD 的分叉点；它就是这一条 commit 要落上去的基线。"""
    rc, out, _ = git("merge-base", f"origin/{main}", "HEAD")
    return (out, "") if rc == 0 and out else ("", "算不出 merge-base")


def current_branch() -> str:
    return git("branch", "--show-current")[1]


def pending(main: str) -> tuple[str, list[str], list[str], list[str]]:
    """返回 (base, 领先 base 的提交, 未提交改动, 合并后的改动清单)。"""
    base, why = base_commit(main)
    if not base:
        return "", [], [], [why]
    _, log, _ = git("log", "--oneline", f"{base}..HEAD")
    _, porcelain, _ = git("status", "--porcelain")
    commits = [line for line in log.splitlines() if line.strip()]
    dirty = [line for line in porcelain.splitlines() if line.strip()]
    # 合并后要落进那一条 commit 的内容：已提交 + 未提交一起看。
    _, tracked, _ = git("diff", "--name-status", base)
    _, untracked, _ = git("ls-files", "--others", "--exclude-standard")
    files = [f"{line.strip()}" for line in tracked.splitlines() if line.strip()]
    files += [f"A  {name}" for name in untracked.splitlines() if name.strip()]
    return base, commits, dirty, files


def cmd_prep(args: argparse.Namespace) -> int:
    if not need_gh():
        return 10
    email, name = identity()
    if not email:
        return stop(11, "git config user.email 为空 —— 不猜作者")
    main, source = mainline()
    if not main:
        return stop(12, "取不到主线分支名（origin/HEAD 没有，master / main 也没有）")
    branch = current_branch()
    if branch == main:
        return stop(15, f"当前在主线分支 {main} 上 —— 先切一个新分支再提 PR")
    base, commits, dirty, files = pending(main)
    if not base:
        return stop(14, f"算不出 merge-base(origin/{main}, HEAD)：{files[0] if files else '无输出'}")
    if not commits and not dirty:
        return stop(14, "没有可提的改动（工作区干净，且不领先 base）")
    print(f"主线: {main}（{source}）")
    print(f"我的邮箱: {email}")
    print(f"我的姓名: {name}")
    print(f"当前分支: {branch}")
    print(f"base: {base[:8]}")
    print(f"要压成一条 commit 的提交: {len(commits)} 条")
    for line in commits:
        print(f"  {line}")
    print(f"未提交的改动: {len(dirty)} 项")
    for line in dirty:
        print(f"  {line}")
    print("合并后的改动清单（写 PR 正文的「改了什么」用这个）:")
    for line in files:
        print(f"  {line}")
    _, prs, _ = gh("pr", "list", "--head", branch, "--state", "open", "--json", "number")
    if prs.strip() not in ("", "[]"):
        print(f"注意: 该分支已有开着的 PR：{prs.strip()}")
    print("下一步: 写 commit message 与 PR 正文 → squash → open")
    return 0


def cmd_squash(args: argparse.Namespace) -> int:
    main, _ = mainline()
    if not main:
        return stop(12, "取不到主线分支名")
    branch = current_branch()
    if branch == main:
        return stop(15, f"当前在主线分支 {main} 上 —— 先切一个新分支再提 PR")
    msg_path = Path(args.message_file)
    if not msg_path.is_file():
        return stop(20, f"commit message 文件不存在：{msg_path}")
    if not msg_path.read_text().strip():
        return stop(20, "commit message 为空")
    base, why = base_commit(main)
    if not base:
        return stop(14, why)
    rc, _, err = git("reset", "--soft", base)
    if rc:
        return stop(21, f"reset --soft {base[:8]} 失败：{err}")
    git("add", "-A")
    rc, _, err = git("commit", "-F", str(msg_path))
    if rc:
        return stop(21, f"提交失败：{err}")
    _, count, _ = git("rev-list", "--count", f"{base}..HEAD")
    _, status, _ = git("status", "--porcelain")
    _, log, _ = git("log", "--format=%h %an <%ae> | %s", f"{base}..HEAD")
    print(f"base: {base[:8]}")
    print(f"base..HEAD: {count} 条")
    print(log)
    print("工作区:", "干净" if not status else status)
    if count != "1":
        return stop(21, f"应恰好 1 条 commit，实际 {count} 条")
    if status:
        return stop(21, "工作区不干净")
    print("下一步: 写 PR 正文 → open --body-file <路径>")
    return 0


def cmd_open(args: argparse.Namespace) -> int:
    if not need_gh():
        return 10
    main, _ = mainline()
    if not main:
        return stop(12, "取不到主线分支名")
    branch = current_branch()
    if branch == main:
        return stop(15, f"当前在主线分支 {main} 上 —— 先切一个新分支再提 PR")
    base, why = base_commit(main)
    if not base:
        return stop(14, why)
    _, count, _ = git("rev-list", "--count", f"{base}..HEAD")
    _, status, _ = git("status", "--porcelain")
    if count != "1":
        return stop(21, f"应恰好 1 条 commit，实际 {count} 条 —— 先跑 squash")
    if status:
        return stop(21, f"工作区不干净：\n{status}")
    body_path = Path(args.body_file)
    if not body_path.is_file():
        return stop(30, f"PR 正文文件不存在：{body_path}")
    body = body_path.read_text()
    missing = [s for s in BODY_SECTIONS if s not in body]
    if missing:
        return stop(30, f"PR 正文缺段：{'、'.join(missing)}（应有：{' / '.join(BODY_SECTIONS)}）")
    _, prs, _ = gh("pr", "list", "--head", branch, "--state", "open", "--json", "number")
    if prs.strip() not in ("", "[]"):
        return stop(33, f"该分支已有开着的 PR：{prs.strip()}")
    rc, _, err = git("push", "-u", "origin", f"HEAD:{branch}")
    if rc:
        return stop(31, f"git push 失败：{err.splitlines()[0] if err else '无输出'}")
    title = args.title or git("log", "-1", "--format=%s")[1]
    rc, out, err = gh(
        "pr", "create", "--head", branch, "--base", main, "--title", title, "--body-file", str(body_path)
    )
    if rc:
        return stop(32, f"gh pr create 失败：{err.splitlines()[0] if err else out}")
    _, view, _ = gh("pr", "view", branch, "--json", "number,url,state")
    print(f"分支: {branch}（已推送，1 条 commit）")
    print(f"标题: {title}")
    print(f"PR: {view.strip()}")
    print("下一步: 报告 PR 号与链接")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="pr_open.py", description="提 PR 的确定性步骤")
    sub = parser.add_subparsers(dest="cmd", required=True)
    sub.add_parser("prep", help="打印主线、base 与要合入的改动清单").set_defaults(func=cmd_prep)
    p_squash = sub.add_parser("squash", help="把工作区与本地全部改动压成一条 commit")
    p_squash.add_argument("--message-file", required=True, help="commit message 文件")
    p_squash.set_defaults(func=cmd_squash)
    p_open = sub.add_parser("open", help="推远端分支并开 GitHub PR")
    p_open.add_argument("--body-file", required=True, help="PR 正文文件")
    p_open.add_argument("--title", default="", help="PR 标题（默认取 commit 首行）")
    p_open.set_defaults(func=cmd_open)
    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
