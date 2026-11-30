#!/usr/bin/env bash
#
# 从本仓库源码构建并安装 `ys-weixin-channel`（macOS / Ubuntu）。
#
# 用法：
#   ./scripts/install-weixin.sh                 # 构建 release 并装到 ~/.local/bin
#   ./scripts/install-weixin.sh --prefix DIR    # 换安装目录（等价 --dest DIR）
#   ./scripts/install-weixin.sh --dry-run       # 只报告将做什么，不构建、不落盘
#   ./scripts/install-weixin.sh --uninstall     # 删除已安装的二进制
#
# 选项：
#   --dest DIR / --prefix DIR   安装目录（默认 ${YUSHAN_INSTALL_DIR:-$HOME/.local/bin}）
#   --uninstall                 删除安装目录里的 ys-weixin-channel 后退出
#   --dry-run                   打印计划（源目录 / 目标 / 工具链检查结果）后退出
#   -h | --help                 打印本帮助
#
# 退出码：0 成功；1 参数 / 环境错误（缺工具链、缺 OpenSSL 头文件、构建失败）。
#
# # 设计约束
#
# - **不联网下载二进制**：只从当前 checkout 构建。升级 = `git pull` 后重跑，原地覆盖。
# - **不改 PATH、不写 shell 配置**：目标目录不在 PATH 时只打印一行提示，由用户决定。
# - **不自动装系统依赖**：缺什么就打印对应的 `apt-get` / `rustup` 命令后失败，不代跑 `sudo`。
# - **不代装 ys-coding-agent**：本通道要 spawn 它才能工作，装完只检查一次并提示，不代跑
#   那个安装脚本（两个组件的安装时机由用户决定）。
# - 可重复执行：构建走 cargo 增量，安装用 临时文件 + `mv` 原子替换。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="ys-weixin-channel"
AGENT_BIN="ys-coding-agent"
MIN_RUST="1.88"                 # 与 Cargo.toml 的 `rust-version` 一致
DEST="${YUSHAN_INSTALL_DIR:-$HOME/.local/bin}"
DRY_RUN=0
UNINSTALL=0

# 打印文件头的注释块（跳过 shebang，遇到第一行非注释即停）—— 不硬编码行号。
usage() {
    awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "${BASH_SOURCE[0]}"
}

die() { printf '错误: %s\n' "$1" >&2; exit 1; }
say() { printf '%s\n' "$1"; }
step() { printf '\n==> %s\n' "$1"; }

while [ $# -gt 0 ]; do
    case "$1" in
        --dest|--prefix)  [ $# -ge 2 ] || die "$1 需要一个目录参数"; DEST="$2"; shift 2 ;;
        --dest=*|--prefix=*) DEST="${1#*=}"; shift ;;
        --dry-run)        DRY_RUN=1; shift ;;
        --uninstall)      UNINSTALL=1; shift ;;
        -h|--help)        usage; exit 0 ;;
        *)                die "未知选项: $1（用 --help 看用法）" ;;
    esac
done

case "$DEST" in
    /*) ;;
    *)  DEST="$PWD/$DEST" ;;
esac

# ---- 卸载：只删二进制，不碰 ~/.ys-weixin-channel（状态与凭证属用户数据）----------
if [ "$UNINSTALL" -eq 1 ]; then
    if [ -f "$DEST/$BIN" ]; then
        if [ "$DRY_RUN" -eq 1 ]; then
            say "将删除：$DEST/$BIN"
        else
            rm -f "$DEST/$BIN"
            say "已删除：$DEST/$BIN"
        fi
    else
        say "$DEST/$BIN 不存在，无需卸载"
    fi
    say "（未改动 ~/.ys-weixin-channel：登录状态与白名单保留）"
    exit 0
fi

# ---- 1. 确认是在本仓库里跑 ------------------------------------------------
[ -f "$ROOT/Cargo.toml" ] || die "找不到 $ROOT/Cargo.toml —— 请在仓库的 checkout 里运行（git clone 后执行 ./scripts/install-weixin.sh）"
grep -q 'apps/ys-weixin-channel' "$ROOT/Cargo.toml" \
    || die "$ROOT 不是 YuShan 仓库（workspace 成员表里没有 apps/ys-weixin-channel）"

[ -z "${SUDO_USER:-}" ] \
    || say "警告：正以 sudo 运行。rustup 工具链与 cargo 缓存都在 $SUDO_USER 的家目录，建议去掉 sudo 重跑。"

# ---- 2. 工具链检查 --------------------------------------------------------
ver_ge() { [ "$(printf '%s\n%s\n' "$2" "$1" | sort -V | head -1)" = "$2" ]; }

check_toolchain() {
    command -v cargo >/dev/null 2>&1 || die "找不到 cargo。先装 Rust 工具链：
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  source \"\$HOME/.cargo/env\""
    command -v rustc >/dev/null 2>&1 || die "找不到 rustc（cargo 存在但 rustc 缺失，检查 PATH）"

    local rv
    rv="$(rustc -vV 2>/dev/null | sed -n 's/^release: //p')"
    [ -n "$rv" ] \
        || die "rustc 起不来（cargo 在 PATH 里但 rustc 无法运行）。常见原因：HOME 被改写（sudo / env -i），rustup 找不到已装工具链 —— 用普通用户、正常的 \$HOME 重跑，或 rustup default stable"
    ver_ge "$rv" "$MIN_RUST" \
        || die "rustc $rv 过旧，需 >= ${MIN_RUST}（edition 2024）。升级：rustup update stable"

    command -v cc >/dev/null 2>&1 || die "找不到 C 链接器 cc。Ubuntu：sudo apt-get install -y build-essential；macOS：xcode-select --install"

    if [ "$(uname -s)" = "Linux" ]; then
        command -v pkg-config >/dev/null 2>&1 || die "找不到 pkg-config。Ubuntu：sudo apt-get install -y pkg-config"
        pkg-config --exists openssl 2>/dev/null || die "缺少 OpenSSL 开发文件（openssl 依赖编译不过）。Ubuntu：sudo apt-get install -y libssl-dev"
    fi
    printf '    rustc %s / cargo %s\n' "$rv" "$(cargo --version | awk '{print $2}')"
}

# ---- 3. 报告 + 预演 -------------------------------------------------------
step "安装 $BIN"
printf '    源目录 : %s\n' "$ROOT"
printf '    安装到 : %s\n' "$DEST"
printf '    版本   : %s\n' "$(sed -n 's/^version *= *"\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"

if [ "$DRY_RUN" -eq 1 ]; then
    step "工具链检查"
    check_toolchain
    say ""
    say "dry-run：未构建、未写入任何文件。"
    exit 0
fi

step "检查工具链"
check_toolchain

# ---- 4. 构建 --------------------------------------------------------------
step "构建 release（首次全量编译约 2~5 分钟）"
if [ -x "$ROOT/scripts/cargo-build.sh" ]; then
    ( cd "$ROOT" && ./scripts/cargo-build.sh build --release --locked -p "$BIN" )
else
    ( cd "$ROOT" && cargo build --release --locked -p "$BIN" )
fi

BUILT="$ROOT/target/release/$BIN"
[ -x "$BUILT" ] || die "构建结束但找不到 $BUILT"

# ---- 5. 安装（临时文件 + mv，正在运行的旧二进制也能被替换）----------------
step "安装到 $DEST"
mkdir -p "$DEST"
tmp="$DEST/.$BIN.tmp.$$"
trap 'rm -f "$tmp"' EXIT
cp "$BUILT" "$tmp"
chmod 755 "$tmp"
mv -f "$tmp" "$DEST/$BIN"
trap - EXIT

# 自检：`--help` 不联网、不读状态文件，适合做冒烟测试。
"$DEST/$BIN" --help >/dev/null || die "$DEST/$BIN 自检失败（--help 未正常退出）"
printf '    已安装：%s\n' "$DEST/$BIN"

# ---- 6. 运行期依赖检查：本通道要 spawn ys-coding-agent ---------------------
step "检查运行期依赖 $AGENT_BIN"
if command -v "$AGENT_BIN" >/dev/null 2>&1; then
    printf '    已找到：%s\n' "$(command -v "$AGENT_BIN")"
else
    say "    警告：PATH 里找不到 $AGENT_BIN。"
    say "    本通道靠 spawn 它来跑回合，缺了它 \`$BIN run\` 会直接报错退出。"
    say "    装它：./scripts/install.sh"
fi

# ---- 7. 收尾提示 ----------------------------------------------------------
case ":$PATH:" in
    *":$DEST:"*) ;;
    *)
        say ""
        say "提示：$DEST 不在 PATH 里。加一行到 ~/.zshrc 或 ~/.bashrc："
        say "  export PATH=\"$DEST:\$PATH\""
        ;;
esac

say ""
say "下一步："
say "  1) $BIN login                 # 终端里出现二维码，手机微信扫它"
say "  2) $BIN allow <你的 wxid>     # 白名单默认全拒，加自己"
say "  3) $BIN run                   # 前台长轮询，手机给这个 ClawBot 发消息即可"
say ""
say "升级：git pull && ./scripts/install-weixin.sh"
say "卸载：./scripts/install-weixin.sh --uninstall"
