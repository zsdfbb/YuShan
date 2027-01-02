#!/usr/bin/env python3
"""把策划类技能从 docs/arch/ 迁到 tmp/<slug>/。

为什么要有它：docs/arch/ 已删（过程材料不进 git），技能里的产出路径不改，
下个需求照旧产出 docs/arch/<slug>/ 的六份过程文档，目录就长回来了。

技能本体在 `~/.yushan/skills/` 的软链背后（`JackCC` 仓），不在本仓。
本仓的 `docs/` 改了以后跑一次，把技能侧对齐。

    python3 scripts/patch-skills.py            # 应用
    python3 scripts/patch-skills.py --dry-run  # 只报会改哪些文件
    python3 scripts/patch-skills.py --skills <dir>   # 换技能目录（默认 ~/.yushan/skills）

幂等：改过一次之后所有替换都不命中，脚本静默退出。
"""
from __future__ import annotations

import sys
from pathlib import Path

SKILLS = Path.home() / ".yushan" / "skills"


def _skills_dir(argv: list[str]) -> Path:
    """`--skills <dir>` 可以换技能目录（技能本体在别的仓、换个装法时用）。"""
    if "--skills" in argv:
        i = argv.index("--skills")
        if i + 1 < len(argv):
            return Path(argv[i + 1]).expanduser()
    return SKILLS


def sub(path: Path, pairs: list[tuple[str, str]], dry: bool) -> None:
    """把 pairs 逐条替换。任何一条没命中就报出来 —— 没命中说明技能文本已经变了。"""
    s = path.read_text()
    orig = s
    for a, b in pairs:
        if a not in s:
            print(f"  未命中 {path.name}: {a[:60]}")
            continue
        s = s.replace(a, b)
    if s != orig and not dry:
        path.write_text(s)


def main(argv: list[str]) -> int:
    dry = "--dry-run" in argv
    global SKILLS
    SKILLS = _skills_dir(argv)

    # 四个策划类技能：产出路径从 docs/arch/<需求名>/ 改成 tmp/<slug>/
    sub(SKILLS / "arch-research" / "SKILL.md", [
        ("写入 `docs/arch/<需求名>/research.md`", "写入 `tmp/<slug>/research.md`"),
        ("**产出文件**：`docs/arch/<需求名>/research.md`（只有这一个）",
         "**产出文件**：`tmp/<slug>/research.md`（只有这一个；`tmp/` 不进 git）"),
        ("**硬规则：绝不覆盖已存在的 `docs/arch/<需求名>/`。**",
         "**硬规则：绝不覆盖已存在的 `tmp/<slug>/research.md`。**"),
        ("换新需求名（如 `<原需求名>-<本轮主题>`）", "换新 slug（如 `<原slug>-<本轮主题>`）"),
        ("不得改写该目录下任何既有文件", "不得改写该目录下任何既有文件"),
    ], dry)

    sub(SKILLS / "arch-explore" / "SKILL.md", [
        ("**产出目录**：`docs/arch/<需求名>/`，`<需求名>` 即目录名。",
         "**产出目录**：`tmp/<slug>/`，`<slug>` 即目录名。**`tmp/` 不进 git** —— 探索记录、"
         "候选对比、评审都在这里；结论只有两处：取舍落 `docs/adr/` 一条，不变量进 `docs/design.md`。"),
        ("**硬规则：绝不覆盖已存在的 `docs/arch/<需求名>/`。**",
         "**硬规则：绝不覆盖已存在的 `tmp/<slug>/`。**"),
        ("**然后写入 `docs/arch/<需求名>/context.md`**",
         "**然后写入 `tmp/<slug>/context.md`**"),
    ], dry)

    # arch-explore 加一条：需求决定不做 ⇒ 写 TODO.md 一条，不留 context.md。
    explore = SKILLS / "arch-explore" / "SKILL.md"
    s = explore.read_text()
    anchor = "**然后写入 `tmp/<slug>/context.md`**"
    extra = ("**需求决定不做时**：不要在 `tmp/` 留一份没人读的 context.md，也别写进 `docs/`。\n"
             "只往 `docs/TODO.md` 加一条待办 —— 背景一句话、要做什么一句话、为什么现在不做。\n"
             "待办是台账，谁排期谁读；探索记录没人读。\n\n")
    if extra not in s and anchor in s:
        s = s.replace(anchor, extra + anchor, 1)
        if not dry:
            explore.write_text(s)

    sub(SKILLS / "arch-validate" / "SKILL.md", [
        ("**产出文件**（写入 `docs/arch/<需求名>/`）：",
         "**产出文件**（写入 `tmp/<slug>/`，不进 git）："),
        ("- 写入 `docs/arch/<需求名>/review.md`", "- 写入 `tmp/<slug>/review.md`"),
    ], dry)

    sub(SKILLS / "arch-context" / "SKILL.md", [
        ("`arch-explore` 产出 `docs/arch/<需求名>/context.md` —— **单次需求**的上下文（模块边界、约束、需求范围）。",
         "`arch-explore` 产出 `tmp/<slug>/context.md` —— **单次需求**的上下文（模块边界、约束、需求范围），不进 git。"),
    ], dry)

    # arch-design：产出路径 + 一条新硬要求（设计定稿时每个取舍落一条 ADR）
    sub(SKILLS / "arch-design" / "SKILL.md", [
        ("**产出文件**（写入 `docs/arch/<需求名>/`，**只有这两个**）：\n"
         "- `design.md` — 最终方案（候选方案作为节内嵌），骨架见 **[templates/design.md](templates/design.md)**\n"
         "- `adr-<slug>.md` — 决策记录",
         "**产出文件**（写入 `tmp/<slug>/`，不进 git）：\n"
         "- `design.md` — 最终方案（候选方案作为节内嵌），骨架见 **[templates/design.md](templates/design.md)**\n"
         "\n"
         "**设计定稿时，每个取舍落一条 `docs/adr/` 的 ADR**（`NNNN-<slug>.md`，编号取目录里"
         "最大的加一）。这是硬要求，不是「必要时记」——\n"
         "过程材料不进 git，ADR 是「为什么这么定」唯一的落点。写清三件事：谁提的、什么场景\n"
         "撞上了、不解决会怎样；再写选了什么、否决了什么。\n"
         "\n"
         "**不变量与必须满足的契约**另写进 `docs/design.md` 对应章节。两处之外不要再留第三份。"),
    ], dry)

    patch_dev_workflow(dry)
    return 0


def patch_dev_workflow(dry: bool) -> None:
    """dev-workflow：产出路径改 tmp/，Phase 4 从五步缩成两步，删 archive.sh。"""
    p = SKILLS / "dev-workflow" / "SKILL.md"
    s = p.read_text()

    # Phase 4 整节替换：不再写 final.md / report.md 到仓库，只上卷 + 回写台账。
    head = "## Phase 4 — Finalize"
    tail = "## Phase 5 — Check"
    if head in s and tail in s:
        a, b = s.index(head), s.index(tail)
        s = s[:a] + PHASE4 + s[b:]

    for old, new in (
        ("| 档案目录 | `docs/arch/<slug>/` | 按项目的 |",
         "| 过程材料 | `tmp/<slug>/`（不进 git） | 按项目的 |"),
        ("| 文件名 | `design-plan.md` / `exec-plan.md` / `report.md` / `final.md` | 按项目的 |",
         "| 文件名 | `design-plan.md` / `exec-plan.md` / `report.md` | 按项目的 |"),
        ("| 归档 | **无**（目录即档案，不搬） | 按项目的 |",
         "| 仓库产出 | 一条 ADR + `docs/design.md` 的几段 | 按项目的 |"),
        ("| `scripts/init-workflow.sh` | 建需求档案目录 `docs/arch/<slug>/`（幂等） | Phase 2 |",
         "| `scripts/init-workflow.sh` | 建过程材料目录 `tmp/<slug>/`（幂等） | Phase 2 |"),
        ("| `scripts/archive.sh` | 核对 Phase 4 落盘齐全（不 mv 归档） | Phase 4 |\n", ""),
        ("4. `bash scripts/archive.sh [ROOT] <slug>` 核对落盘齐全（一个需求一个目录，**不 mv 归档**）\n",
         ""),
        ("2. 找不到就读 `[ROOT]/docs/arch/README.md`（若存在）；",
         "2. 找不到就看 `[ROOT]/docs/adr/README.md` 与 `[ROOT]/docs/TODO.md` 的写法；"),
        ("1. **探**: `ls docs/arch/*/` — 有 design.md + review.md 则消费，无则从零设计",
         "1. **探**: `ls tmp/*/` — 有 design.md + review.md 则消费，无则从零设计"),
        ("1. **Step 0 设计产物探测**：`ls [ROOT]/docs/arch/*/`",
         "1. **Step 0 设计产物探测**：`ls [ROOT]/tmp/*/`"),
        ("docs/arch/<slug>/design-plan.md", "tmp/<slug>/design-plan.md"),
        ("docs/arch/<slug>/exec-plan.md", "tmp/<slug>/exec-plan.md"),
        ("docs/arch/<slug>/final.md", "tmp/<slug>/final.md"),
        ("`docs/arch/<slug>/`", "`tmp/<slug>/`"),
    ):
        if old not in s:
            print(f"  未命中 dev-workflow/SKILL.md: {old[:56]}")
        s = s.replace(old, new)
    if not dry:
        p.write_text(s)

    p = SKILLS / "dev-workflow" / "REFERENCE.md"
    if p.is_file():
        s = p.read_text()

        # Phase 4 整节重写：不再写 final.md / report.md 到仓库，也不再用 archive.sh。
        head = "## Phase 4: Finalize"
        tail = "## Phase 5: Check"
        if head in s and tail in s:
            a, b = s.index(head), s.index(tail)
            s = s[:a] + REF_PHASE4 + s[b:]

        for old, new in (
            ("`docs/arch/<需求名>/{context,design,review}.md`",
             "`tmp/<slug>/{context,design,review}.md`（不进 git）"),
            ("ls -d [ROOT]/docs/arch/*/ 2>/dev/null", "ls -d [ROOT]/tmp/*/ 2>/dev/null"),
            ("docs/arch/<name>/design.md", "tmp/<name>/design.md"),
            ("docs/arch/<name>/review.md", "tmp/<name>/review.md"),
            ("`[ROOT]/docs/arch/<slug>/design-plan.md`", "`[ROOT]/tmp/<slug>/design-plan.md`"),
            ("`[ROOT]/docs/arch/<slug>/exec-plan.md`", "`[ROOT]/tmp/<slug>/exec-plan.md`"),
            ("`docs/arch/<slug>/final.md`", "`tmp/<slug>/final.md`"),
            ("`docs/arch/<slug>/report.md`", "`tmp/<slug>/report.md`"),
            ("docs/arch/<slug>/design-plan.md", "tmp/<slug>/design-plan.md"),
            ("docs/arch/<slug>/exec-plan.md", "tmp/<slug>/exec-plan.md"),
        ):
            if old not in s:
                print(f"  未命中 dev-workflow/REFERENCE.md: {old[:56]}")
            s = s.replace(old, new)
        if not dry:
            p.write_text(s)

    # EXAMPLES.md：示例里的路径同样是 tmp/<slug>/，且 final.md 那段示例已不再写。
    p = SKILLS / "dev-workflow" / "EXAMPLES.md"
    if p.is_file():
        s = p.read_text()
        s = s.replace("docs/arch/<slug>/", "tmp/<slug>/")
        if not dry:
            p.write_text(s)

    # verify-write.sh 的用法注释里也写了 docs/arch 路径。
    p = SKILLS / "dev-workflow" / "scripts" / "verify-write.sh"
    if p.is_file():
        s = p.read_text()
        s = s.replace("docs/arch/<slug>/design-plan.md", "tmp/<slug>/design-plan.md")
        if not dry:
            p.write_text(s)

    # init-workflow.sh 建 tmp/<slug>/；archive.sh 整个删掉（过程材料不归档）。
    init = SKILLS / "dev-workflow" / "scripts" / "init-workflow.sh"
    if init.is_file():
        s = init.read_text()
        s = s.replace("docs/arch/<slug>/", "tmp/<slug>/")
        s = s.replace("dir=\"$ROOT/docs/arch/$slug\"", "dir=\"$ROOT/tmp/$slug\"")
        if not dry:
            init.write_text(s)
    arch = SKILLS / "dev-workflow" / "scripts" / "archive.sh"
    if arch.is_file() and not dry:
        arch.unlink()
        print("  已删 dev-workflow/scripts/archive.sh")


PHASE4 = """## Phase 4 — Finalize（上卷 → 回写台账）

过程材料不进仓库：`design-plan.md` / `exec-plan.md` / `report.md` / `final.md` 都留在
`tmp/<slug>/`，不写进 `docs/`。仓库里只有两处产出：

1. **上卷**：把不变量与必须满足的契约写进 `docs/design.md` 对应章节；
   取舍落一条 `docs/adr/NNNN-<slug>.md`（谁提的、什么场景撞上的、不解决会怎样）。
   判据：这条会绊住下一个功能吗？会 → 上卷。写过的细节别在第二处重复。
2. **回写台账**：完成项从 `docs/TODO.md` 删掉。计数、用例数、工具元数这类散文数字
   用 `rg` 全仓搜一遍再改 —— 或者干脆删掉那个数字（读代码就知道的东西不该写在文档里）。

`tmp/<slug>/` 不用归档、不用核对落盘：它不进 git，做完就可以删。

---
> **Phase 4 已完成** → 进入 Phase 5

"""


REF_PHASE4 = """## Phase 4: Finalize（上卷 + 回写台账）

<a id="phase-4"></a>

过程材料不进仓库：`design-plan.md` / `exec-plan.md` / `report.md` 都留在 `tmp/<slug>/`，
不写进 `docs/`。仓库里只有两处产出，做完这两件 Phase 4 就完了 ——
**不再写 final.md**（当前代码是什么样子，读代码就知道），**不再跑 `archive.sh`**。

### 4.1 上卷

把不变量与必须满足的契约写进 `docs/design.md` 对应章节。判据：这条会绊住下一个功能吗？
会 → 上卷。结构级改动另动 `docs/architecture.md`。

**取舍落一条 ADR**：`docs/adr/NNNN-<slug>.md`（编号取目录里最大的加一）。写清谁提的、
什么场景撞上的、不解决会怎样，再写选了什么、否决了什么。ADR 是「为什么这么定」
唯一的落点 —— 过程材料不进 git，除了 ADR 没地方放。

### 4.2 回写台账

- 完成项从 `docs/TODO.md` 删掉（不写「已完成」）。
- 计数、用例数、工具元数这类散文数字：用 `rg` 全仓搜一遍再改，**或者干脆删掉那个数字** ——
  读代码就知道的东西不该写在文档里。
- 跑项目声明的文档一致性门（本仓 `./scripts/doc-consistency.sh`）：断链、定位块、长度上限。

### 4.3 确认状态

- [ ] 不变量已上卷（或确认这次没有）
- [ ] 取舍已落 ADR（或确认这次没有）
- [ ] `docs/TODO.md` 已回写
- [ ] 文档一致性门通过
- [ ] 有 subagent 中断 / review 未通过 / 效果不符预期 → 进 Phase 5 反思

---

"""


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
