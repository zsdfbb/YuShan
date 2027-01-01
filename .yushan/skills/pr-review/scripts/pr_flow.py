#!/usr/bin/env python3
"""PR 审核里确定性的那几步：取事实 / 重排成两条线性 commit / 校验。

三个子命令都在受管 worktree 里跑（`bash` 的 `worktree` 入参）。每个子命令开头自证
「在受管树里」—— 主仓的 `--git-dir` 与 `--git-common-dir` 相同，受管树不同；
不在受管树 ⇒ 退 15，一个字节都不写。

判定只走退出码：脚本不打印「你必须怎样」，只打印事实与 `停止[N]: <原因>`。退出码表：

    0   通过
    10  缺 gh（请用户在自己终端跑 setup_env.py，它用 cli.github.com 官方源）
    11  user.email 未配置（不猜作者）
    12  主线分支名定不出（origin/HEAD 缺失，master / main 也不存在）
    13  git fetch 失败 / 取不到 PR ref / 参考分支不存在
    14  树脏、或树无法移到 PR head
    15  不在受管 worktree 里
    17  重放「非我」提交时冲突（树已退回基线，列了冲突文件）
    18  重放「我的」提交时冲突（同上）
    19  PR 里没有非我的提交（建不出第一条）
    30  origin/<主线>..HEAD 不是严格两条
    31  区间内有 merge 提交，或第一条的作者是我的邮箱
    32  第二条的作者不是我的邮箱
    33  工作区不干净
    34  基线不是 HEAD 的祖先（主线动了，重跑 prep）

只写树（`restack`）。不写主线、不推远端：这两个动作不在本脚本里。
"""
from __future__ import annotations

import argparse
import shutil
import subprocess
import sys

SETUP_ENV = ".yushan/skills/pr-review/scripts/setup_env.py"


def git(*args: str) -> tuple[int, str, str]:
    """跑一条 git。返回 (退出码, stdout, stderr)，不抛异常。"""
    p = subprocess.run(["git", *args], capture_output=True, text=True)
    return p.returncode, p.stdout.strip(), p.stderr.strip()


def in_managed_tree() -> tuple[bool, str]:
    """受管树的 `--git-dir` 是 `<common>/worktrees/<名>`，与 `--git-common-dir` 不同。"""
    rc1, d, _ = git("rev-parse", "--git-dir")
    rc2, c, _ = git("rev-parse", "--git-common-dir")
    if rc1 or rc2:
        return False, "git 定位不到仓库"
    return d != c, f"git-dir={d} common={c}"


def mainline() -> tuple[str, str]:
    """主线分支名。`origin/HEAD` 不一定存在（新 clone 常见）⇒ 三路兜底。"""
    rc, out, _ = git("symbolic-ref", "--short", "refs/remotes/origin/HEAD")
    if rc == 0 and out:
        return out.removeprefix("origin/"), "origin/HEAD"
    for name in ("master", "main"):
        rc, _, _ = git("rev-parse", "--verify", "--quiet", f"refs/remotes/origin/{name}")
        if rc == 0:
            return name, f"探测 origin/{name}"
    _, out, _ = git("remote", "show", "origin")
    for line in out.splitlines():
        if "HEAD" in line and ("分支" in line or "branch" in line):
            name = line.rsplit("：", 1)[-1].rsplit(":", 1)[-1].strip()
            if name:
                return name, "remote show origin"
    return "", "三路兜底都失败"


def identity() -> tuple[str, str]:
    return git("config", "user.email")[1], git("config", "user.name")[1]


def group_commits(base: str, email: str) -> tuple[list[tuple[str, ...]], list[tuple[str, ...]]]:
    """`base..HEAD` 按作者邮箱分两组，每条是 (sha, 作者, 首行, 正文)。"""
    _, out, _ = git("log", "--reverse", "--format=%H%x1f%an <%ae>%x1f%s%x1f%b%x1e", f"{base}..HEAD")
    others: list[tuple[str, ...]] = []
    mine: list[tuple[str, ...]] = []
    for rec in out.split("\x1e"):
        parts = rec.strip("\n").split("\x1f")
        if len(parts) < 3:
            continue
        sha, author, subject = parts[0], parts[1], parts[2]
        body = parts[3] if len(parts) > 3 else ""
        who = author.split("<", 1)[-1].rstrip(">").strip()
        row = (sha, author, subject, body)
        (mine if who == email else others).append(row)
    return others, mine


def first_paragraph(body: str) -> str:
    for para in body.split("\n\n"):
        if para.strip():
            return " ".join(para.split())
    return ""


def stop(code: int, text: str) -> int:
    print(f"停止[{code}]: {text}")
    return code


def cmd_prep(args: argparse.Namespace) -> int:
    """取齐本轮事实：主线、我的邮箱、提交分组、需求原文。写树 HEAD（移到 PR head）。"""
    ok, why = in_managed_tree()
    if not ok:
        return stop(15, f"不在受管 worktree 里（{why}）—— bash 要带 worktree 入参")
    if not shutil.which("gh"):
        print(f"停止[10]: 没有 gh。请用户在自己的终端（沙箱外）跑 python3 {SETUP_ENV}")
        print("它按平台用 cli.github.com 官方源装 gh，并提示 gh auth login")
        return 10
    email, name = identity()
    if not email:
        return stop(11, "git config user.email 为空 —— 不猜作者，先配置邮箱")
    rc, _, err = git("fetch", "origin")
    if rc:
        return stop(13, f"git fetch origin 失败：{err.splitlines()[0] if err else '无输出'}")
    branch, source = mainline()
    if not branch:
        return stop(12, "取不到主线分支名（origin/HEAD 没有，master / main 也没有）")
    base = f"origin/{branch}"
    print(f"主线: {branch}（{source}）")
    print(f"我的邮箱: {email}")
    print(f"我的姓名: {name}")
    if args.ref:
        rc, _, _ = git("rev-parse", "--verify", "--quiet", f"refs/remotes/origin/{args.ref}")
        if rc:
            return stop(13, f"参考分支 origin/{args.ref} 不存在")
        print(f"参考分支: origin/{args.ref}")
    rc, _, err = git("fetch", "origin", f"refs/pull/{args.pr}/head")
    if rc:
        return stop(13, f"取不到 refs/pull/{args.pr}/head：{err.splitlines()[0] if err else '无输出'}")
    rc, _, err = git("reset", "--hard", "FETCH_HEAD")
    if rc:
        return stop(14, f"无法把树移到 PR head：{err}")
    _, head, _ = git("rev-parse", "--short", "HEAD")
    print(f"PR #{args.pr} head: {head}")
    rc, mbase, _ = git("merge-base", base, "HEAD")
    if rc:
        return stop(14, f"算不出 merge-base({base}, HEAD)")
    print(f"merge-base({base}, HEAD): {mbase[:8]}")
    others, mine = group_commits(base, email)
    print("提交分组（重排前）:")
    print(f"  非我的提交: {len(others)} 条")
    for sha, author, subject, _ in others:
        print(f"    {sha[:8]} {author} | {subject}")
    print(f"  我的提交: {len(mine)} 条")
    for sha, author, subject, _ in mine:
        print(f"    {sha[:8]} {author} | {subject}")
    if not others and not mine:
        print("注意: 区间内无提交 —— PR 是空的，或改动已在主线里")
    elif not others:
        print("注意: 没有非我的提交 —— 重排建不出第一条（restack 会退 19）")
    if others:
        print("需求原文候选（非我首条）:")
        print(f"  作者: {others[0][1]}")
        print(f"  首行: {others[0][2]}")
        para = first_paragraph(others[0][3])
        print(f"  正文第一段: {para if para else '（无正文）'}")
    print(f"下一步: restack --pr {args.pr}")
    return 0


def cmd_restack(args: argparse.Namespace) -> int:
    """以 origin/<主线> 为基线重排成两条线性 commit。只写树。"""
    ok, why = in_managed_tree()
    if not ok:
        return stop(15, f"不在受管 worktree 里（{why}）—— bash 要带 worktree 入参")
    email, _ = identity()
    if not email:
        return stop(11, "git config user.email 为空 —— 不猜作者")
    branch, _ = mainline()
    if not branch:
        return stop(12, "取不到主线分支名")
    base = f"origin/{branch}"
    _, dirty, _ = git("status", "--porcelain")
    if dirty:
        print(f"停止[14]: 树脏，重排会抹掉未提交改动：\n{dirty}")
        return 14
    others, mine = group_commits(base, email)
    if not others:
        print("停止[19]: PR 里没有非我的提交 —— 建不出第一条，停在重排前报告")
        for sha, author, subject, _ in mine:
            print(f"  我的: {sha[:8]} {author} | {subject}")
        return 19
    rc, _, err = git("reset", "--hard", base)
    if rc:
        return stop(14, f"reset --hard {base} 失败：{err}")
    rc, _, err = git("cherry-pick", "--no-commit", *[row[0] for row in others])
    if rc:
        return abort_conflict(base, 17, "非我", "第一条")
    rc, _, err = git("commit", "-C", others[0][0])
    if rc:
        return stop(14, f"第一条提交失败：{err}")
    if mine:
        rc, _, err = git("cherry-pick", "--no-commit", *[row[0] for row in mine])
        if rc:
            return abort_conflict(base, 18, "我的", "第二条")
        rc, _, err = git("commit", "-C", mine[0][0])
    else:
        rc, _, err = git("commit", "--allow-empty", "-m", f"review: 审核 PR #{args.pr}")
        print("注意: PR 里没有我的提交 —— 第二条建成空提交，审核与快测的修复往它并入")
    if rc:
        return stop(14, f"第二条提交失败：{err}")
    print(f"基线: {base}")
    print("两条 commit:")
    _, log, _ = git("log", "--reverse", "--format=  %h %an <%ae> | %s", f"{base}..HEAD")
    print(log)
    print(f"下一步: check --pr {args.pr}")
    return 0


def abort_conflict(base: str, code: int, which: str, label: str) -> int:
    """冲突：先列文件，再把树退回基线。冲突取舍是真判断，脚本不自动解。"""
    _, files, _ = git("diff", "--name-only", "--diff-filter=U")
    print(f"停止[{code}]: 重放「{which}」提交时冲突（{label}），冲突文件:")
    for name in files.splitlines():
        print(f"  {name}")
    git("cherry-pick", "--abort")
    git("reset", "--hard", base)
    print("树已退回基线。冲突要人来看 —— 按主线防线取舍，脚本不自动解")
    return code


def cmd_check(args: argparse.Namespace) -> int:
    """校验：严格两条线性 commit、作者边界、工作区干净、基线是 HEAD 祖先。"""
    ok, why = in_managed_tree()
    if not ok:
        return stop(15, f"不在受管 worktree 里（{why}）—— bash 要带 worktree 入参")
    email, _ = identity()
    if not email:
        return stop(11, "git config user.email 为空")
    branch, _ = mainline()
    if not branch:
        return stop(12, "取不到主线分支名")
    base = f"origin/{branch}"
    _, count, _ = git("rev-list", "--count", f"{base}..HEAD")
    _, merges, _ = git("rev-list", "--count", "--merges", f"{base}..HEAD")
    _, log, _ = git("log", "--reverse", "--format=%h %ae|%s", f"{base}..HEAD")
    _, status, _ = git("status", "--porcelain")
    print(f"主线: {branch}    我的邮箱: {email}")
    print(f"{base}..HEAD: {count} 条（merge 提交 {merges} 条）")
    rows = [line.split("|", 1) for line in log.splitlines() if "|" in line]
    for sha_email, subject in rows:
        sha, who = sha_email.split(" ", 1)
        print(f"  {sha} {who} | {subject}")
    print("工作区:", "干净" if not status else status)
    if count != "2":
        return stop(30, f"要求严格两条线性 commit，实际 {count} 条")
    if merges != "0":
        return stop(31, f"区间内有 {merges} 条 merge 提交，不是线性")
    emails = [row[0].split(" ", 1)[1] for row in rows]
    if emails[0] == email:
        return stop(31, f"第一条的作者是我的邮箱 {email}（应为原作者）")
    if emails[1] != email:
        return stop(32, f"第二条的作者不是我的邮箱：{emails[1]}")
    if status:
        return stop(33, "工作区不干净")
    rc, _, _ = git("merge-base", "--is-ancestor", base, "HEAD")
    if rc:
        return stop(34, f"{base} 不是 HEAD 的祖先 —— 主线动了，重跑 prep")
    print("判定: 通过（两条线性 commit，第一条非我、第二条我，工作区干净）")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="pr_flow.py", description="PR 审核的确定性步骤")
    sub = parser.add_subparsers(dest="cmd", required=True)
    p_prep = sub.add_parser("prep", help="取 PR 与事实：主线 / 邮箱 / 提交分组 / 需求原文")
    p_prep.add_argument("--pr", type=int, required=True)
    p_prep.add_argument("--ref", default="", help="参考分支名（不带 origin/）")
    p_prep.set_defaults(func=cmd_prep)
    p_restack = sub.add_parser("restack", help="以 origin/<主线> 为基线重排成两条线性 commit")
    p_restack.add_argument("--pr", type=int, required=True)
    p_restack.set_defaults(func=cmd_restack)
    p_check = sub.add_parser("check", help="校验两条线性 commit、作者边界、工作区干净")
    p_check.add_argument("--pr", type=int, required=True)
    p_check.set_defaults(func=cmd_check)
    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
