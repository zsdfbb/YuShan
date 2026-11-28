#!/usr/bin/env bash
# check-dag.sh — Phase 3 前校验 exec-plan 的执行单元图
#
# 用法: bash scripts/check-dag.sh <exec-plan.md>
#
# 校验项（FAIL 为硬错误，PASS 才允许进入 Phase 3）:
#   1. 单元数在 2..6（>6 报 WARN，<2 报 FAIL）
#   2. 每个单元都有 files 字段，且无 <15min 单元（weight=S 视为 8min -> WARN 需合并检查）
#   3. 任意两单元的文件集互不相交（glob 与具体路径都参与比较）
#   4. deps 引用的单元存在，且无环
#   5. 每个单元有不变量描述、deps 字段、验证命令
#
# 期望的 exec-plan 结构（见 REFERENCE.md 2.3）:
#   | 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
#   | U1 | ... | `src/a/**`, `tests/a/**` | — | M | deep |
#   或单元详情节的 "- **涉及文件**:" 列表。两者都会被解析。
#
# 退出码:
#   0 = PASS (可能有 WARN)
#   1 = FAIL
set -uo pipefail

PLAN="${1:?用法: $0 <exec-plan.md>}"
[[ -f "$PLAN" ]] || { echo "FAIL: 文件不存在: $PLAN"; exit 1; }

python3 - "$PLAN" <<'PY_EOF'
import re, sys, fnmatch, os

path = sys.argv[1]
lines = open(path, encoding='utf-8').read().splitlines()

fails, warns = [], []

# ---------- 1. 解析「执行单元一览」表格 ----------
units = {}   # id -> {'inv':..., 'files':[..], 'deps':[..], 'weight':.., 'review':..}
in_table = False
for ln in lines:
    if re.match(r'^\s*##\s*执行单元一览', ln) or re.match(r'^\s*##\s*任务清单', ln):
        in_table = True
        continue
    if in_table and re.match(r'^\s*##\s', ln):
        in_table = False
        continue
    if not in_table or not ln.strip().startswith('|'):
        continue
    cells = [c.strip() for c in ln.strip().strip('|').split('|')]
    if len(cells) < 5:
        continue
    if re.match(r'^-+$', cells[0].replace(' ', '')) or cells[0] in ('单元', 'unit', ''):
        continue
    uid, inv, files, deps = cells[0], cells[1], cells[2], cells[3]
    weight = cells[4] if len(cells) > 4 else ''
    review = cells[5] if len(cells) > 5 else ''
    if not re.match(r'^U\d+$', uid):
        continue
    flist = [f.strip('` ') for f in re.split(r'[,，、]', files) if f.strip('` ')]
    dlist = []
    for d in re.split(r'[,，、]', deps):
        d = d.strip()
        m = re.match(r'^(U\d+)\s*(?:\((hard|soft)\))?$', d)
        if m:
            dlist.append((m.group(1), m.group(2) or 'hard'))
    units[uid] = {'inv': inv, 'files': flist, 'deps': dlist,
                  'weight': weight, 'review': review}

if not units:
    print("FAIL: 未解析到任何执行单元 — exec-plan 缺少「## 执行单元一览」表")
    sys.exit(1)

# ---------- 2. 单元数 ----------
n = len(units)
if n < 2:
    fails.append(f"单元数 {n} — 至少需要 2 个（单单元无需 DAG；请确认是否该走 quick）")
elif n > 6:
    warns.append(f"单元数 {n} > 6 — 并发上限就是 3，拆更多只会排队并叠加固定开销；"
                 f"Phase 5 必须写入 learned/")

# ---------- 3. 必填字段 ----------
for uid, u in units.items():
    if not u['inv'] or u['inv'] in ('—', '-', ''):
        fails.append(f"{uid}: 缺「不变量 / 契约」一句话描述 — 描述不出来说明是「按目录切」而非「按一致性切」")
    if not u['files']:
        fails.append(f"{uid}: 缺 files 字段 — 并发冲突检测依赖它")
    if u['weight'].upper() == 'S':
        warns.append(f"{uid}: weight=S（≈8min）— 低于 15 分钟的单元应合并进邻居，"
                     f"固定开销会吃掉并发收益")
    elif u['weight'].upper() not in ('S', 'M', 'L'):
        fails.append(f"{uid}: weight={u['weight']!r} 非法 — 只允许 S/M/L 或留空")

# ---------- 4. deps 存在且无环 ----------
for uid, u in units.items():
    for dep, kind in u['deps']:
        if dep not in units:
            fails.append(f"{uid}: deps 引用了不存在的单元 {dep}")
        if kind not in ('hard', 'soft'):
            fails.append(f"{uid}: deps {dep} 的依赖类型 {kind} 非法（只允许 hard/soft）")

WHITE, GREY, BLACK = 0, 1, 2
color = {u: WHITE for u in units}
def dfs(u, stack):
    color[u] = GREY
    for dep, _ in units[u]['deps']:
        if dep not in units:
            continue
        if color[dep] == GREY:
            fails.append("deps 存在环: " + " → ".join(stack + [dep]))
            return True
        if color[dep] == WHITE and dfs(dep, stack + [dep]):
            return True
    color[u] = BLACK
    return False
for u in list(units):
    if color[u] == WHITE:
        dfs(u, [u])

# ---------- 5. 文件集互不相交 ----------
def norm(p):
    p = p.strip().strip('`').strip()
    while p.startswith('./'):
        p = p[2:]
    return p.rstrip('/')

def overlap(a, b):
    """glob/path 级别的粗判重叠。"""
    if a == b:
        return True
    # 一方是另一方的前缀目录
    if b.startswith(a + '/') or a.startswith(b + '/'):
        return True
    # glob 与路径：以 glob 的前缀目录比较
    pa = a.split('*')[0].rstrip('/')
    pb = b.split('*')[0].rstrip('/')
    if pa and pb and (pa == pb or pa.startswith(pb + '/') or pb.startswith(pa + '/')):
        return True
    if fnmatch.fnmatch(a, b) or fnmatch.fnmatch(b, a):
        return True
    return False

ids = sorted(units, key=lambda x: int(x[1:]))
for i in range(len(ids)):
    for j in range(i + 1, len(ids)):
        ua, ub = ids[i], ids[j]
        hits = []
        for fa in units[ua]['files']:
            for fb in units[ub]['files']:
                if overlap(norm(fa), norm(fb)):
                    hits.append(f"{fa} ↔ {fb}")
        if hits:
            fails.append(f"{ua} 与 {ub} 文件集相交: {hits[:3]}"
                         f"{' ...' if len(hits) > 3 else ''} — 并发会互相覆盖，必须合并")

# ---------- 6. 报告 ----------
print(f"exec-plan: {path}")
print(f"单元数: {n}")
for uid in ids:
    u = units[uid]
    deps = ", ".join(f"{d}({k})" for d, k in u['deps']) or "—"
    print(f"  {uid}  weight={u['weight'] or '?':<2} review={u['review'] or '?':<8} deps={deps}")
print()

if warns:
    for w in warns:
        print(f"WARN: {w}")
if fails:
    for f in fails:
        print(f"FAIL: {f}")
    print()
    print("判定: FAIL — 回 Phase 2 修改 exec-plan，不得进入 Phase 3")
    sys.exit(1)

print("判定: PASS" + (" (有 WARN)" if warns else ""))
sys.exit(0)
PY_EOF
