#!/usr/bin/env bash
#
# 从本仓库源码构建并安装二进制（macOS / Ubuntu）。
#
# # 用法
#
#   ./scripts/install.sh                  # 默认装 ys-coding-agent
#   ./scripts/install.sh weixin-channel   # 装 ys-weixin-channel
#   ./scripts/install.sh hooks            # 装 git 钩子（改 core.hooksPath，不构建二进制）
#   ./scripts/install.sh --dest DIR       # 换安装目录（等价 --prefix DIR）
#   ./scripts/install.sh --with-skills    # 顺带把仓库 skill 铺到 ~/.yushan/skills
#   ./scripts/install.sh --dry-run        # 只报告将做什么，不构建、不落盘
#   ./scripts/install.sh --uninstall      # 删除已安装的二进制
#
# 目标名可写在任意位置；默认 `coding-agent`（历史行为，等价 `./scripts/install.sh`）。
#
# # 设计取舍
#
# - **不联网下载二进制**：只从当前 checkout 构建（ADR-0015 的自我定位）。升级 = `git pull`
#   后重跑本脚本，它会原地覆盖安装。
# - **不代装别的目标**：`weixin-channel` 要 spawn `ys-coding-agent` 才能工作，装完只检查
#   一次并提示，不代跑那个安装 —— 两个组件的安装时机由用户决定。
# - 可重复执行：构建走 cargo 增量（第二次起只重链），安装用 临时文件 + `mv` 原子替换。
# - 二进制名 = crate 名，都带 `ys-` 前缀；目录名不带，故 NAME（目录）与 BIN（产物）分开。
# - `hooks` 是个特殊目标：它写的是 git 配置而非拷贝文件，故走单独分支、不参与构建。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MIN_RUST="1.88"                 # 与 Cargo.toml 的 `rust-version` 一致
DEST="${YUSHAN_INSTALL_DIR:-$HOME/.local/bin}"
DO_SKILLS=0
DRY_RUN=0
UNINSTALL=0
TARGET="coding-agent"

# 打印文件头的注释块（跳过 shebang，遇到第一行非注释即停）—— 不硬编码行号，
# 免得注释改了而 help 悄悄截断。
usage() {
    awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "${BASH_SOURCE[0]}"
}

die() { printf '错误: %s\n' "$1" >&2; exit 1; }
say() { printf '%s\n' "$1"; }
step() { printf '\n==> %s\n' "$1"; }

# 目标表：目录名 → 二进制名 / 运行期依赖 / 状态目录 / 下一步文案。
# 目录名与 crate 名不一致（`apps/weixin-channel` vs `ys-weixin-channel`），故两者分开。
set_target() {
    case "$1" in
        coding-agent|coding)
            NAME="coding-agent"; BIN="ys-coding-agent"; AGENT_BIN=""
            STATE_DIR=".yushan"
            NEXT_CODING=1
            ;;
        weixin-channel|weixin)
            NAME="weixin-channel"; BIN="ys-weixin-channel"; AGENT_BIN="ys-coding-agent"
            STATE_DIR=".ys-weixin-channel"
            NEXT_CODING=0
            ;;
        hooks)
            NAME="hooks"; BIN=""; AGENT_BIN=""
            STATE_DIR=""
            NEXT_CODING=0
            ;;
        *)  die "未知目标: $1（可选 coding-agent / weixin-channel / hooks）" ;;
    esac
}

HK=""
while [ $# -gt 0 ]; do
    case "$1" in
        --dest|--prefix)  [ $# -ge 2 ] || die "$1 需要一个目录参数"; DEST="$2"; shift 2 ;;
        --dest=*|--prefix=*) DEST="${1#*=}"; shift ;;
        --with-skills)    DO_SKILLS=1; shift ;;
        --dry-run)        DRY_RUN=1; shift ;;
        --uninstall)      UNINSTALL=1; HK="--uninstall"; shift ;;
        --status)         HK="--status"; shift ;;
        --install)        HK="--install"; shift ;;
        -h|--help)        usage; exit 0 ;;
        -*)               die "未知选项: $1（用 --help 看用法）" ;;
        *)                TARGET="$1"; shift ;;
    esac
done

set_target "$TARGET"

# git 钩子不走二进制安装那条路：装的是 `core.hooksPath`，不构建也不拷文件。
# git **不会**自动加载仓库里的钩子（`.git/hooks/` 不受版本控制），故 clone 后必须跑一次。
# 与 ADR-0014 / ADR-0021 无关 —— 那两条说的是**运行时**不建 hook 系统，这里是 git 钩子。
if [ "$NAME" = "hooks" ]; then
    target=scripts/git-hooks
    [ -d "$target" ] || die "找不到 $target"
    case "${HK:---install}" in
        --status)
            current=$(git config --get core.hooksPath || true)
            if [ "$current" = "$target" ]; then
                printf '已安装：core.hooksPath = %s\n' "$target"
            else
                printf '未安装：core.hooksPath = %s\n' "${current:-（未设置）}"
            fi
            ;;
        --uninstall)
            git config --unset core.hooksPath 2>/dev/null || true
            printf '已卸载（core.hooksPath 已清除）\n'
            ;;
        --install)
            # 钩子必须可执行，否则 git 静默跳过 —— 这是最容易踩的坑。
            for f in "$target"/*; do
                [ -f "$f" ] || continue
                chmod +x "$f" || exit 1
            done
            git config core.hooksPath "$target" || exit 1
            printf '已安装：core.hooksPath = %s\n' "$target"
            printf '  生效的钩子：'
            ls "$target" | tr '\n' ' '
            printf '\n  跳过用 git push --no-verify\n'
            ;;
        *)  die "钩子用法：install.sh hooks [--status|--install|--uninstall]" ;;
    esac
    exit 0
fi

# 目标目录统一成绝对路径，避免在子 shell 里 `cd` 后变成相对路径。
case "$DEST" in
    /*) ;;
    *)  DEST="$PWD/$DEST" ;;
esac

# ---- 卸载：只删二进制，不碰状态目录（会话 / 凭证 / skill 属用户数据）------------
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
    say "（未改动 ~/${STATE_DIR}：用户数据保留）"
    exit 0
fi

# ---- 1. 确认是在本仓库里跑 ------------------------------------------------
[ -f "$ROOT/Cargo.toml" ] || die "找不到 $ROOT/Cargo.toml —— 请在仓库的 checkout 里运行（git clone 后执行 ./scripts/install.sh）"
grep -q "apps/$NAME" "$ROOT/Cargo.toml" \
    || die "$ROOT 不是 YuShan 仓库（workspace 成员表里没有 apps/$NAME）"

[ -z "${SUDO_USER:-}" ] \
    || say "警告：正以 sudo 运行。rustup 工具链与 cargo 缓存都在 $SUDO_USER 的家目录，建议去掉 sudo 重跑。"

# ---- 2. 工具链检查 --------------------------------------------------------
# 版本比较用 sort -V，避免依赖 GNU coreutils 以外的工具（macOS 自带 sort 支持 -V）。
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

    # reqwest 用默认的 native-tls（openssl），Linux 上需要 pkg-config + openssl 头文件。
    # macOS 用 Security.framework，不需要额外包。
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
    [ "$DO_SKILLS" -eq 1 ] && say "（也会运行 ./scripts/install-skills.sh 装 skill）"
    exit 0
fi

step "检查工具链"
check_toolchain

# ---- 4. 构建 --------------------------------------------------------------
# 走仓库的统一入口（AGENTS.md：不要裸 cargo build）：它按需清理 debug 增量垃圾。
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

# ---- 6. 可选：装 skill ----------------------------------------------------
if [ "$DO_SKILLS" -eq 1 ]; then
    step "安装仓库自带 skill 到 ~/.yushan/skills"
    [ -x "$ROOT/scripts/install-skills.sh" ] \
        || die "找不到 $ROOT/scripts/install-skills.sh —— 无法装 skill（二进制已安装完成）"
    # 已装好的让别人顶过的同名 skill 会被那个脚本「跳过并提示」（它不覆盖非本仓库条目），
    # 故这里把非零退出码当作提示而非失败：二进制本身已装好。
    ( cd "$ROOT" && ./scripts/install-skills.sh ) \
        || say "注意：skills 未全部安装（见上方提示；常见原因是 ~/.yushan/skills 里已有同名条目）。二进制不受影响。"
fi

# ---- 7. 运行期依赖检查（只有需要 spawn 别的二进制的目标才有）----------------
if [ -n "$AGENT_BIN" ]; then
    step "检查运行期依赖 $AGENT_BIN"
    if command -v "$AGENT_BIN" >/dev/null 2>&1; then
        printf '    已找到：%s\n' "$(command -v "$AGENT_BIN")"
    else
        say "    警告：PATH 里找不到 $AGENT_BIN。"
        say "    本通道靠 spawn 它来跑回合，缺了它 \`$BIN run\` 会直接报错退出。"
        say "    装它：./scripts/install.sh coding-agent"
    fi
fi

# ---- 8. 收尾提示 ----------------------------------------------------------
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
if [ "$NEXT_CODING" -eq 1 ]; then
    say "  1) 启动后输入 /login 选 provider 并填 API key（凭证存在 ~/.yushan）"
    say "  2) $BIN -p \"这个项目是做什么的\"    # 一次性输出"
else
    say "  1) $BIN login                 # 终端里出现二维码，手机微信扫它"
    say "  2) $BIN allow <你的 wxid>     # 白名单默认全拒，加自己"
    say "  3) $BIN run                   # 前台长轮询，手机给这个 ClawBot 发消息即可"
fi
say ""
say "升级：git pull && ./scripts/install.sh $NAME"
say "卸载：./scripts/install.sh $NAME --uninstall"
