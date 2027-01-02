#!/usr/bin/env bash
#
# 文档一致性检查 —— 为「运行期 /resume」这批文档订正建立可复跑的对账点。
#
# 纯 bash + grep，无新依赖；可反复运行；任一断言失败即打印诊断并以非零码退出。
# 断言只钉「这批改动引入/消灭的措辞」，不是全文校验 —— 详见 docs 内各节。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

ARCH="docs/architecture.md"

fail=0

ok()  { printf 'ok   %s\n' "$1"; }
bad() { printf 'FAIL %s\n' "$1"; fail=1; }

# 断言：$1 文件命中扩展正则 $2（$3 为描述）。失败打印命中/未命中诊断。
must_have() {
    local file="$1" pat="$2" desc="$3"
    if grep -Eq -- "$pat" "$file"; then
        ok "$desc"
    else
        bad "$desc"
        printf '     %s 未匹配 /%s/（期望命中）\n' "$file" "$pat" >&2
    fi
}

# 断言：$1 文件**不**命中扩展正则 $2。
must_not_have() {
    local file="$1" pat="$2" desc="$3"
    if grep -Eq -- "$pat" "$file"; then
        bad "$desc"
        printf '     %s 命中 /%s/（期望为零）：\n' "$file" "$pat" >&2
        grep -nE -- "$pat" "$file" >&2 || true
    else
        ok "$desc"
    fi
}

# 6. U2 契约：Listing 类型已整体退场，apps / crates 下零残留。
hits="$(grep -rn -- 'Listing' apps crates || true)"
if [ -n "$hits" ]; then
    bad "apps / crates 下仍存在 Listing"
    printf '%s\n' "$hits" >&2
else
    ok "apps / crates 下 grep Listing 零命中"
fi

# 7. 文档引用：指向不存在文件的路径、零引用的 docs/arch 目录。
#    基线写在 scripts/doc-links.py 里（只许降不许涨）。
if python3 scripts/doc-links.py >/tmp/yushan-doc-links.out 2>&1; then
    ok "文档引用检查（$(head -1 /tmp/yushan-doc-links.out)）"
else
    bad "文档引用检查未过"
    cat /tmp/yushan-doc-links.out >&2
fi

echo
if [ "$fail" -ne 0 ]; then
    echo "doc-consistency: FAILED"
    exit 1
fi
echo "doc-consistency: OK"
