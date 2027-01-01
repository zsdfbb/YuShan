#!/bin/sh
# **提交前的唯一验证入口** —— 全量测试 + 全部变异测试。
#
# # 为什么需要它
#
# `python3 scripts/par-test.py` 只跑测试（和开跑前的四条 lint），**不跑变异测试**。而本仓的多次真 bug
# （死锁、UTF-8 损坏、`/new` 失效、拖选被删）都是「测试全绿时依然存在」——
# 拦它们的唯一手段是变异测试。变异脚本此前**没有任何自动化调用**，
# 全靠人记得敲，于是「代码改了、新测试把 bug 写成契约、脚本锚点失效」
# 这条链一路畅通。
#
# 本脚本把两者串起来，作为**发版 / 推送前必须跑过一次**的门。
#
# # 用法
#
#   ./scripts/verify.sh                # 全量：测试 + 全部变异脚本
#   ./scripts/verify.sh --tests-only   # 只跑测试（改动很小、想快速过一遍时）
#   ./scripts/verify.sh --jobs 4       # 传给 par-test 的并行度
#
# # 退出码
#
# 0 = 全部通过；1 = lint 未通过、测试失败、任一变异未被抓到、或脚本锚点失效。
# 锚点失效**必须**算失败：它意味着代码变了而变异脚本没跟上，
# 此后该脚本对这段代码不再有防护力（这正是拖选失守的形态）。
#
# # 变异脚本的前置约束
#
# `scripts/mutation.py` 是唯一的变异入口（83 个变异点分 8 组）。
# `selection` / `theme` 组要求目标源码**无未提交改动**（启动时快照）；其余组靠
# **进程内快照**还原，可以带着未提交改动跑。跑第一个 mutant 之前它会做一遍
# **锚点自检**：任何 `old` 文本不再唯一命中就整体失败（退出码 1）—— 那是「代码变了
# 而脚本没跟上」，必须算失败。
set -u

cd "$(dirname "$0")/.." || exit 1

tests_only=0
par_args=""
for arg in "$@"; do
    case "$arg" in
        --tests-only) tests_only=1 ;;
        *) par_args="$par_args $arg" ;;
    esac
done

fail=0

printf '=== 1/2 全量测试 ===\n'
# shellcheck disable=SC2086
if ! python3 scripts/par-test.py $par_args; then
    printf '\n✗ 全量测试失败\n'
    fail=1
fi

if [ "$tests_only" -eq 0 ]; then
    printf '\n=== 2/2 变异测试（注入 bug，期望测试变红）===\n'
    # 显式检查而非 glob：glob 无匹配时返回字面量，`[ -f ]` 为假就静默跳过，
    # 于是 verify 谎报「通过」而变异测试从未运行。
    mut_runner=scripts/mutation.py
    if [ ! -f "$mut_runner" ]; then
        printf '✗ 找不到 %s —— 变异测试无法运行\n' "$mut_runner"
        fail=1
    else
        printf '\n--- mutation ---\n'
        if python3 "$mut_runner"; then
            printf '✓ mutation\n'
        else
            printf '✗ mutation 有未抓到（或锚点失效）\n'
            fail=1
        fi
    fi
fi

if [ "$fail" -ne 0 ]; then
    printf '\n✗ 验证未通过\n'
    exit 1
fi
printf '\n✓ 验证通过\n'
