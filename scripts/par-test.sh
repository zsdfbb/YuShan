#!/bin/sh
# 全量测试的**默认入口**。
#
# # 为什么不用 `cargo test --workspace`
#
# `cargo test` 对各个测试二进制是**串行**的（先 lib 单测，再逐个 `tests/*.rs`），
# 于是总耗时 = 各二进制耗时**之和**。而单个二进制内部的用例本来就已经并行
# （libtest 默认 `test-threads` = CPU 核数）。本脚本补上**跨二进制**的并行。
#
# 实测（8 核 Android，1545 用例，热缓存）：
#   cargo test --workspace       ≈ 34s   （串行二进制）
#   ./scripts/par-test.sh 8      ≈ 7.4s  （本脚本默认；快 4.6 倍）
#   cargo nextest run --workspace ≈ 14.1s（每**用例**独立进程；本机 fork 贵）
#
# 用例完全相同 —— 差别只在调度方式，不是「少跑了」。
#
# # 用法
#
#   ./scripts/par-test.sh                  # 全量，默认 8 路
#   ./scripts/par-test.sh --jobs 4         # 指定并行度（越少越保守）
#   ./scripts/par-test.sh -- --ignored     # 追加参数原样传给每个测试二进制
#   ./scripts/par-test.sh --no-build       # 跳过构建（二进制已是最新时）
#   ./scripts/par-test.sh --no-default-features  # 关掉 `sandbox` feature 构建（排除 ys-seabox，保它的 cli）
#   ./scripts/par-test.sh --no-lint        # 跳过构建：函数长度 / 函数名 lint 与零 warning 门
#
# 测试前先跑四条 lint：函数长度（`scripts/lint-fn-length.py`，超过 100 代码行、
# 排除空行与注释行）、函数名长度（`scripts/lint-fn-name.py`，非测试 fn 名 > 32 字符；
# 测试函数豁免）、注释块（`scripts/lint-comments.py`，连续注释块与裸 TODO 超基线）
# —— 一律失败，免得超长函数 / 超长名在测试全绿时照样长起来。
# 第三条是提示词文本 lint（`scripts/lint-prompt-text.py`）：硬违规总数不得高于
# `--baseline 0`（硬违规清零；逐条历史见 `docs/design-final/prompt-style.md`），
# 另带 `AGENTS.md` 15,360 字节尺寸门。
#
# 构建后还要求**零 warning**（`scripts/lint-warnings.py`）：复用 `--message-format=json`
# 那份输出，不额外编译。有告警就会淹没新告警 —— 「反正一直有」比没有更难发现。
#
# 追加参数用 `--` 分隔，会原样传给**每个**测试二进制（如过滤名、`--nocapture`、
# `--ignored`）。注意：过滤名只匹配到某个二进制里的用例时，其余二进制会报「0 个用例」，
# 那是正常现象（libtest 以 0 退出）。
#
# 退出码：0 = 全部通过；1 = lint 未通过、有构建 warning、有二进制失败或有构建错误。
set -u

JOBS=8
DO_BUILD=1
NO_DEFAULT=0
DO_LINT=1
PASSTHRU=""

while [ $# -gt 0 ]; do
  case "$1" in
    --jobs|-j)
      JOBS="${2:?--jobs 需要一个数值}"
      shift 2
      ;;
    --no-build)
      DO_BUILD=0
      shift
      ;;
    --no-default-features)
      NO_DEFAULT=1
      shift
      ;;
    --no-lint)
      DO_LINT=0
      shift
      ;;
    --)
      shift
      # 剩余全部原样透传
      PASSTHRU="$*"
      break
      ;;
    -h|--help)
      sed -n '2,32p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      # 第一个位置参数兼容旧用法：`par-test.sh 4`
      JOBS="$1"
      shift
      ;;
  esac
done

cd "$(dirname "$0")/.." || exit 1

# ── 0) 函数长度 / 函数名长度 lint ──
#
# 在构建之前跑：只读源码、秒级完成，不必等 cargo；失败就立刻停，
# 免得白花一分钟编译再把「超大函数」和测试结果混在一起看。
if [ "$DO_LINT" -eq 1 ]; then
  # 先跑扫描器自测：lint 自己坏了（漏报 / 误报）比没有它更危险。
  if ! python3 scripts/lint-fn-length.py --self-test >/dev/null; then
    echo "par-test: ✗ 函数长度 lint 自测失败（scripts/lint-fn-length.py 自身坏了）" >&2
    exit 1
  fi
  if ! python3 scripts/lint-fn-length.py; then
    echo "par-test: ✗ 函数长度 lint 未通过（超过 100 代码行的函数，见上）" >&2
    echo "par-test:   拆函数后重跑；只跑测试可加 --no-lint" >&2
    exit 1
  fi
  if ! python3 scripts/lint-fn-name.py --self-test >/dev/null; then
    echo "par-test: ✗ 函数名 lint 自测失败（scripts/lint-fn-name.py 自身坏了）" >&2
    exit 1
  fi
  if ! python3 scripts/lint-fn-name.py; then
    echo "par-test: ✗ 函数名 lint 未通过（非测试 fn 名超过 32 字符，见上）" >&2
    echo "par-test:   改名或折平参数表后重跑；只跑测试可加 --no-lint" >&2
    exit 1
  fi
  if ! python3 scripts/lint-prompt-text.py --self-test >/dev/null; then
    echo "par-test: ✗ 提示词文本 lint 自测失败（scripts/lint-prompt-text.py 自身坏了）" >&2
    exit 1
  fi
  if ! python3 scripts/lint-prompt-text.py --baseline 0 --no-soft; then
    echo "par-test: ✗ 提示词文本 lint 未通过（硬违规超过当前基线或 AGENTS.md 超尺寸，见上）" >&2
    echo "par-test:   改文案后重跑并调低基线；只跑测试可加 --no-lint" >&2
    exit 1
  fi
  if ! python3 scripts/lint-comments.py --self-test >/dev/null; then
    echo "par-test: ✗ 注释块 lint 自测失败（scripts/lint-comments.py 自身坏了）" >&2
    exit 1
  fi
  if ! python3 scripts/lint-comments.py --baseline 840; then
    echo "par-test: ✗ 注释块 lint 未通过（连续注释块或裸 TODO 超过当前基线，见上）" >&2
    echo "par-test:   拆短注释后重跑并调低基线；只跑测试可加 --no-lint" >&2
    exit 1
  fi
fi

# `par-test` 自己直接跑测试二进制（不经 `cargo test` 的 runner）⇒ 平台约定要在这里也钉一遍：
# `TMPDIR` 指仓库 `./tmp/tmpdir`；`GIT_CEILING_DIRECTORIES` 同指 `./tmp`，否则仓内的临时目录会让「非 git 目录」类用例向上找到本仓 `.git`。
REPO=$(cd "$(dirname "$0")/.." && pwd)
TEST_TMP="$REPO/tmp/tmpdir"
OUTSIDE_TMP="$REPO/tmp/outside"
mkdir -p "$TEST_TMP" "$OUTSIDE_TMP" || exit 1
# 测试夹具不得落在仓库根；发现残留就报错，避免未跟踪目录污染工作区。
strays=$(find "$REPO" -maxdepth 1 -type d \( -name 'yushan_rel_tmp*' -o -name 'yushan_rel_fetched*' -o -name 'yushan_rel_tmpdir*' \) -print)
if [ -n "$strays" ]; then
  echo "par-test: 仓库根存在相对路径测试夹具残留" >&2
  echo "$strays" >&2
  exit 1
fi
export TMPDIR="$TEST_TMP"
export GIT_CEILING_DIRECTORIES="$REPO/tmp"

WORK="$TEST_TMP"
EXES="$WORK/yushan-par-test-exes.$$"
# 缓存名带 feature 形态后缀 —— 两种形态的清单不同，共用会跑错二进制。
EXES_CACHE="$WORK/yushan-par-test-exes.cache"
[ "$NO_DEFAULT" -eq 1 ] && EXES_CACHE="$WORK/yushan-par-test-exes.cache.nodefault"
FAILED="$WORK/yushan-par-test-failed.$$"
BUILD_OUT="$WORK/yushan-par-test-build.$$.json"
BUILD_ERR="$WORK/yushan-par-test-build.$$.err"
mkdir -p "$FAILED" || exit 1
trap 'rm -f "$EXES" "$BUILD_OUT" "$BUILD_ERR"; rm -rf "$FAILED"' EXIT

# ── 1) 构建并取出全部测试二进制 ──
#
# 走 `cargo-build.sh` 而不是裸 `cargo`：测试构建同样是 `.rcgu.o` 的生产者，
# 而它是 agent 最常跑的一类命令（一次 `--tests` 就净增数千条目）。
if [ "$DO_BUILD" -eq 1 ]; then
  # 构建输出先落盘再解析：管道会把退出码交给最后一个命令（python3），
  # cargo 的失败会被静默吞掉（本脚本刻意不开 `set -e`，见文件头）。
  # `--exclude ys-seabox` 必须带：workspace 级 `--no-default-features` 会连带关掉
  # `ys-seabox` 自己的 `cli`，其 `tests/macos_config_test.rs` 就编译不过。
  if [ "$NO_DEFAULT" -eq 1 ]; then
    ./scripts/cargo-build.sh test --workspace --no-run --message-format=json \
      --no-default-features --exclude ys-seabox >"$BUILD_OUT" 2>"$BUILD_ERR"
  else
    ./scripts/cargo-build.sh test --workspace --no-run --message-format=json \
      >"$BUILD_OUT" 2>"$BUILD_ERR"
  fi
  build_status=$?
  if [ "$build_status" -ne 0 ]; then
    echo "par-test: 构建失败（退出码 ${build_status}）" >&2
    # stderr 只装 cargo 自己的提示（如 `Blocking waiting for file lock`）；
    # **`--message-format=json` 会把真正的 error 诊断写进 stdout**，故两路都要打。
    # 只打 stderr 时，链接器 / rustc 的报错会完全丢失，日志里只剩一行「构建失败」，
    # 无从定位。
    cat "$BUILD_ERR" >&2 2>/dev/null
    # `SIGXFSZ`（signal 25）不是代码错误：链接器在 `ftruncate` 把输出文件撑到最终
    # 大小时撞上 `RLIMIT_FSIZE`。本仓的测试二进制（带调试符号）实测已达 65 MiB，
    # 若进程的 `ulimit -f` 小于此值就必然失败 —— rust-lld 只报一句
    # 「PLEASE submit a bug report」加堆栈，极易被误判为编译器 bug。
    if grep -q 'SIGXFSZ' "$BUILD_ERR" 2>/dev/null || \
       grep -q 'signal 25' "$BUILD_OUT" 2>/dev/null; then
      fsize=$(ulimit -f)
      echo "par-test: ⚠ 构建遇到 SIGXFSZ（文件大小超限）" >&2
      echo "par-test:   当前 ulimit -f = $fsize 块 = $((fsize * 512)) 字节" >&2
      echo "par-test:   本仓测试二进制实测已到 65 MiB；请用 `ulimit -f unlimited` 重试" >&2
    fi
    # 注意：**不能**写 `>&2 2>/dev/null` —— 那会把 stderr 重定向到 /dev/null，
    # 顺序是左到右生效的。python 自己把诊断写到 stderr 即可。
    python3 -c '
import sys, json
for line in sys.stdin:
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get("reason") != "compiler-message":
        continue
    d = m.get("message") or {}
    if d.get("level") != "error":
        continue
    print(d.get("rendered") or d.get("message") or "", file=sys.stderr)
' <"$BUILD_OUT"
    exit 1
  fi
  python3 -c '
import sys, json
for line in sys.stdin:
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get("reason") != "compiler-artifact":
        continue
    if not m.get("profile", {}).get("test"):
        continue
    exe = m.get("executable")
    if exe:
        print(exe)
' <"$BUILD_OUT" >"$EXES"
  parse_status=$?
  if [ "$parse_status" -ne 0 ]; then
    echo "par-test: 解析构建输出失败（退出码 ${parse_status}）" >&2
    exit 1
  fi
  # 构建告警同样算失败：复用上面那份 JSON 流，不额外编译。
  if [ "$DO_LINT" -eq 1 ]; then
    if ! python3 scripts/lint-warnings.py "$BUILD_OUT"; then
      rm -f "$BUILD_OUT" "$BUILD_ERR"
      exit 1
    fi
  fi
  rm -f "$BUILD_OUT" "$BUILD_ERR"
else
  # 不构建时直接复用上一次的清单（最快的路径：改完代码忘了构建会跑到旧二进制，
  # 故仅在显式要求时使用）。
  if [ ! -f "$EXES_CACHE" ]; then
    echo "par-test: --no-build 但没有缓存清单，先跑一次不带它的" >&2
    exit 1
  fi
  cp "$EXES_CACHE" "$EXES"
fi

if [ ! -s "$EXES" ]; then
  echo "par-test: 没有找到测试二进制" >&2
  exit 1
fi
cp "$EXES" "$EXES_CACHE"

n_bins=$(grep -c '' "$EXES")
echo "par-test: $n_bins 个测试二进制，并行度 $JOBS${PASSTHRU:+，透传参数: $PASSTHRU}"

# ── 2) 跨二进制并行 ──
# 正常路径不打印输出（避免上千行刷屏）；失败才留档。
export YUSHAN_PAR_FAILED="$FAILED"
export YUSHAN_PAR_PASSTHRU="$PASSTHRU"
xargs -P "$JOBS" -I{} sh -c '
  # shellcheck disable=SC2086
  out=$("$1" $YUSHAN_PAR_PASSTHRU 2>&1) || printf "%s\n" "$out" > "$YUSHAN_PAR_FAILED/$(basename "$1").log"
' _ {} < "$EXES"

# ── 3) 汇总 ──
n_fail=$(ls "$FAILED" 2>/dev/null | wc -l | tr -d ' ')
if [ "$n_fail" -eq 0 ]; then
  echo "par-test: 全部通过"
  exit 0
fi

echo "par-test: $n_fail 个测试二进制失败" >&2
for f in "$FAILED"/*.log; do
  echo "===== $(basename "$f") =====" >&2
  # 只摘失败用例名与 panic 首行，完整输出落盘
  grep -E '^(test .* FAILED|failures:|---- |thread .* panicked|assertion)' "$f" | head -20 >&2
  cp "$f" "$WORK/yushan-par-test-keep-$(basename "$f")" 2>/dev/null
done
echo "完整输出已保留在 $WORK/yushan-par-test-keep-*.log" >&2
exit 1
