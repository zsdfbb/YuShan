#!/bin/sh
# **提交前的唯一验证入口** —— 跑全量测试（含开跑前的各条 lint 与零 warning 门）。
#
# # 用法
#
#   ./scripts/verify.sh            # 全量测试（约 10–12s）
#   ./scripts/verify.sh --jobs 4   # 传给 par-test.sh 的并行度
#
# 剩下的参数原样传给 `scripts/par-test.sh`。
#
# # 退出码
#
# 0 = 全部通过；1 = lint 未通过、有构建 warning 或有用例失败。
set -u

cd "$(dirname "$0")/.." || exit 1

if ! ./scripts/par-test.sh "$@"; then
    printf '\n✗ 全量测试失败\n'
    exit 1
fi
printf '\n✓ 验证通过\n'
