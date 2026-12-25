#!/bin/sh
# 测试运行器（`.cargo/config.toml` 的 `runner`）：把 TMPDIR 钉到仓库 `./tmp`，测试产物一律在仓内闭环，不写用户 `$HOME` 或系统临时目录。
#
# `GIT_CEILING_DIRECTORIES` 同设仓库 `./tmp`：临时目录在仓库内，不设它时 `git rev-parse`
# 会向上找到本仓的 `.git`，让「非 git 目录应报 NotARepo」这类用例失效。
#
# 只对测试二进制生效（它们落在 `target/*/deps/`）：`cargo run` 的真跑不受影响。
set -e
repo=$(cd "$(dirname "$0")/.." && pwd)
case "${1:-}" in
  */deps/*) ;;
  *) exec "$@" ;;
esac
tmp="$repo/tmp"
mkdir -p "$tmp/tmpdir" "$tmp/outside"
TMPDIR="$tmp/tmpdir" GIT_CEILING_DIRECTORIES="$tmp" exec "$@"
