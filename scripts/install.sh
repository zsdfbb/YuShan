#!/usr/bin/env bash
#
# 从本仓库源码构建并安装二进制（macOS / Ubuntu）。
#
# # 用法
#
#   ./scripts/install.sh                  # 默认装 ys-coding-agent
#   ./scripts/install.sh weixin-channel   # 装 ys-weixin-channel
#   ./scripts/install.sh skills           # 铺仓库自带 skill（不构建）
#   ./scripts/install.sh hooks            # 装 git 钩子（改 core.hooksPath，不构建）
#   ./scripts/install.sh all              # 两个二进制（skill / 钩子各有单独目标）
#   ./scripts/install.sh --dest DIR       # 换安装目录（等价 --prefix DIR）
#   ./scripts/install.sh --with-skills    # 顺带把仓库 skill 铺到 ~/.yushan/skills
#   ./scripts/install.sh --dry-run        # 只报告将做什么，不构建、不落盘
#   ./scripts/install.sh --uninstall      # 删除已安装的二进制
#
# 目标名可写在任意位置，也可给多个（如 `coding-agent weixin-channel`）；默认 `coding-agent`
# （历史行为，等价 `./scripts/install.sh`）。`all` 单独使用，不与其它目标并写。
#
# # 设计取舍
#
# - **不联网下载二进制**：只从当前 checkout 构建（ADR-0015 的自我定位）。升级 = `git pull`
#   后重跑本脚本，它会原地覆盖安装。
# - **默认只装一个目标**：`weixin-channel` 要 spawn `ys-coding-agent` 才能工作，两个组件的
#   安装时机由用户决定；要两个都装就显式写 `all`。skill 与 git 钩子不在 `all` 里 ——
#   它们改的是用户级目录与仓库 git 配置，与装二进制无关，各自单独跑。
# - 可重复执行：构建走 cargo 增量（第二次起只重链），安装用 临时文件 + `mv` 原子替换。
# - 二进制名 = crate 名，都带 `ys-` 前缀；目录名不带，故 NAME（目录）与 BIN（产物）分开。
# - `hooks` / `skills` 不参与构建：前者写 git 配置而非拷文件，后者委托 `install-skills.sh`。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MIN_RUST="1.88"                 # 与 Cargo.toml 的 `rust-version` 一致
DEST="${YUSHAN_INSTALL_DIR:-$HOME/.local/bin}"
DO_SKILLS=0
DRY_RUN=0
UNINSTALL=0
POSITIONAL=()
TMPFILE=""

trap 'rm -f "$TMPFILE"' EXIT

# 打印文件头的注释块（跳过 shebang，遇到第一行非注释即停）—— 不硬编码行号，
# 免得注释改了而 help 悄悄截断。
usage() {
    awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "${BASH_SOURCE[0]}"
}

die() { printf '错误: %s\n' "$1" >&2; exit 1; }
say() { printf '%s\n' "$1"; }
step() { printf '\n==> %s\n' "$1"; }

# 目标名归一化：短名 → 规范名；`all` 展开成两个二进制目标（顺序即执行顺序）。
expand_target() {
    case "$1" in
        coding-agent|coding)   printf 'coding-agent\n' ;;
        weixin-channel|weixin) printf 'weixin-channel\n' ;;
        skills)                printf 'skills\n' ;;
        hooks)                 printf 'hooks\n' ;;
        all)                   printf 'coding-agent\nweixin-channel\n' ;;
        *)  return 1 ;;
    esac
}

# 目标表：目录名 → 二进制名 / 运行期依赖 / 状态目录 / 下一步文案。
# 目录名与 crate 名不一致（`apps/weixin-channel` vs `ys-weixin-channel`），故两者分开。
set_target() {
    case "$1" in
        coding-agent)
            NAME="coding-agent"; BIN="ys-coding-agent"; AGENT_BIN=""
            STATE_DIR=".yushan"
            NEXT_CODING=1
            ;;
        weixin-channel)
            NAME="weixin-channel"; BIN="ys-weixin-channel"; AGENT_BIN="ys-coding-agent"
            STATE_DIR=".ys-weixin-channel"
            NEXT_CODING=0
            ;;
        *)  die "内部错误：$1 不是二进制目标" ;;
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
        *)                POSITIONAL+=("$1"); shift ;;
    esac
done

# `all` 已是两个二进制的全集，再并写别的目标只说明调用方有误解 —— 直接报错而不是悄悄去重。
if [ ${#POSITIONAL[@]} -gt 0 ]; then
    for t in "${POSITIONAL[@]}"; do
        [ "$t" = "all" ] && [ ${#POSITIONAL[@]} -gt 1 ] \
            && die "all 不能与其它目标同时给（它已包含 coding-agent / weixin-channel）"
    done
fi

TARGETS=()
add_target() {
    local t
    for t in "${TARGETS[@]:-}"; do [ "$t" = "$1" ] && return 0; done
    TARGETS+=("$1")
}

if [ ${#POSITIONAL[@]} -eq 0 ]; then
    POSITIONAL=(coding-agent)
fi
for t in "${POSITIONAL[@]}"; do
    names="$(expand_target "$t")" \
        || die "未知目标: $t（可选 coding-agent / weixin-channel / skills / hooks / all）"
    while IFS= read -r n; do add_target "$n"; done <<< "$names"
done
# --with-skills 等价于「再多一个 skills 目标」，放在最前保证与显式写 `skills` 的去重结果一致。
if [ "$DO_SKILLS" -eq 1 ]; then
    case " ${TARGETS[*]} " in
        *" skills "*) ;;
        *) TARGETS=(skills "${TARGETS[@]}") ;;
    esac
fi

# 目标目录统一成绝对路径，避免在子 shell 里 `cd` 后变成相对路径。
case "$DEST" in
    /*) ;;
    *)  DEST="$PWD/$DEST" ;;
esac

VERSION="$(sed -n 's/^version *= *"\(.*\)"/\1/p' "$ROOT/Cargo.toml" 2>/dev/null | head -1)"

has_binary_target() {
    case " ${TARGETS[*]} " in
        *" coding-agent "*|*" weixin-channel "*) return 0 ;;
        *) return 1 ;;
    esac
}

# ---- 卸载：只删二进制，不碰状态目录（会话 / 凭证 / skill 属用户数据）------------
uninstall_binary() {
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
}

# ---- 1. 确认是在本仓库里跑 ------------------------------------------------
[ -f "$ROOT/Cargo.toml" ] || die "找不到 $ROOT/Cargo.toml —— 请在仓库的 checkout 里运行（git clone 后执行 ./scripts/install.sh）"
for t in "${TARGETS[@]}"; do
    case "$t" in
        skills) [ -d "$ROOT/skills" ] || die "找不到 $ROOT/skills" ;;
        hooks)  [ -d "$ROOT/scripts/git-hooks" ] || die "找不到 $ROOT/scripts/git-hooks" ;;
        *)      grep -q "apps/$t" "$ROOT/Cargo.toml" \
                    || die "$ROOT 不是 YuShan 仓库（workspace 成员表里没有 apps/$t）" ;;
    esac
done

if [ "$UNINSTALL" -eq 1 ]; then
    for t in "${TARGETS[@]}"; do
        case "$t" in
            skills)
                say "（未卸载 skill：~/.yushan/skills 属用户数据，删掉软链即可）"
                ;;
            hooks)
                if [ "$DRY_RUN" -eq 1 ]; then
                    say "将清除 git 配置 core.hooksPath"
                else
                    git config --unset core.hooksPath 2>/dev/null || true
                    say "已卸载 git 钩子（core.hooksPath 已清除）"
                fi
                ;;
            *)
                set_target "$t"
                uninstall_binary
                ;;
        esac
    done
    exit 0
fi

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
# `hooks --status` 只是查询，别用安装计划淹没它。
if ! { [ "$HK" = "--status" ] && [ "${TARGETS[*]}" = "hooks" ]; }; then
    step "安装计划"
    printf '    目标   : %s\n' "${TARGETS[*]}"
    printf '    源目录 : %s\n' "$ROOT"
    has_binary_target && printf '    安装到 : %s\n' "$DEST"
    printf '    版本   : %s\n' "${VERSION:-未知}"
fi

if [ "$DRY_RUN" -eq 1 ]; then
    if has_binary_target; then
        step "工具链检查"
        check_toolchain
    fi
    say ""
    for t in "${TARGETS[@]}"; do
        case "$t" in
            skills) say "将运行 ./scripts/install-skills.sh 装 skill 到 ~/.yushan/skills" ;;
            hooks)  say "将设置 git 配置 core.hooksPath = scripts/git-hooks" ;;
            *)      set_target "$t"; say "将构建并安装 $DEST/$BIN" ;;
        esac
    done
    say ""
    say "dry-run：未构建、未写入任何文件。"
    exit 0
fi

if has_binary_target; then
    step "检查工具链"
    check_toolchain
fi

# ---- 4. 逐目标执行 --------------------------------------------------------
install_binary() {
    set_target "$1"
    step "安装 $BIN"
    printf '    源目录 : %s\n' "$ROOT"
    printf '    安装到 : %s\n' "$DEST"
    printf '    版本   : %s\n' "${VERSION:-未知}"

    # 走仓库的统一入口（AGENTS.md：不要裸 cargo build）：它按需清理 debug 增量垃圾。
    step "构建 release（首次全量编译约 2~5 分钟）"
    if [ -x "$ROOT/scripts/cargo-build.sh" ]; then
        ( cd "$ROOT" && ./scripts/cargo-build.sh build --release --locked -p "$BIN" )
    else
        ( cd "$ROOT" && cargo build --release --locked -p "$BIN" )
    fi

    local built="$ROOT/target/release/$BIN"
    [ -x "$built" ] || die "构建结束但找不到 $built"

    # 临时文件 + mv：正在运行的旧二进制也能被替换。
    step "安装到 $DEST"
    mkdir -p "$DEST"
    TMPFILE="$DEST/.$BIN.tmp.$$"
    cp "$built" "$TMPFILE"
    chmod 755 "$TMPFILE"
    mv -f "$TMPFILE" "$DEST/$BIN"
    TMPFILE=""

    # 自检：`--help` 不联网、不读状态文件，适合做冒烟测试。
    "$DEST/$BIN" --help >/dev/null || die "$DEST/$BIN 自检失败（--help 未正常退出）"
    printf '    已安装：%s\n' "$DEST/$BIN"
}

install_skills() {
    step "安装仓库自带 skill 到 ~/.yushan/skills"
    [ -x "$ROOT/scripts/install-skills.sh" ] \
        || die "找不到 $ROOT/scripts/install-skills.sh —— 无法装 skill"
    # 已装好的让别人顶过的同名 skill 会被那个脚本「跳过并提示」（它不覆盖非本仓库条目），
    # 故这里把非零退出码当作提示而非失败。
    ( cd "$ROOT" && ./scripts/install-skills.sh ) \
        || say "注意：skills 未全部安装（见上方提示；常见原因是 ~/.yushan/skills 里已有同名条目）。"
}

# git 钩子不走二进制安装那条路：装的是 `core.hooksPath`，不构建也不拷文件。
# git **不会**自动加载仓库里的钩子（`.git/hooks/` 不受版本控制），故 clone 后必须跑一次。
# 与 ADR-0014 / ADR-0021 无关 —— 那两条说的是**运行时**不建 hook 系统，这里是 git 钩子。
install_hooks() {
    local target=scripts/git-hooks
    case "${HK:---install}" in
        --status)
            local current
            current=$(git config --get core.hooksPath || true)
            if [ "$current" = "$target" ]; then
                printf '已安装：core.hooksPath = %s\n' "$target"
            else
                printf '未安装：core.hooksPath = %s\n' "${current:-（未设置）}"
            fi
            ;;
        --install)
            step "安装 git 钩子（core.hooksPath）"
            # 钩子必须可执行，否则 git 静默跳过 —— 这是最容易踩的坑。
            local f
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
}

for t in "${TARGETS[@]}"; do
    case "$t" in
        skills) install_skills ;;
        hooks)  install_hooks ;;
        *)      install_binary "$t" ;;
    esac
done

# ---- 5. 收尾提示 ----------------------------------------------------------
if has_binary_target; then
    case ":$PATH:" in
        *":$DEST:"*) ;;
        *)
            say ""
            say "提示：$DEST 不在 PATH 里。加一行到 ~/.zshrc 或 ~/.bashrc："
            say "  export PATH=\"$DEST:\$PATH\""
            ;;
    esac
fi

say ""
say "下一步："
if has_binary_target; then
    for t in "${TARGETS[@]}"; do
        case "$t" in
            coding-agent)
                say "  [coding-agent]"
                say "    1) 启动后输入 /login 选 provider 并填 API key（凭证存在 ~/.yushan）"
                say "    2) ys-coding-agent -p \"这个项目是做什么的\"    # 一次性输出"
                ;;
            weixin-channel)
                set_target "$t"
                say "  [weixin-channel]"
                say "    1) $BIN login                 # 终端里出现二维码，手机微信扫它"
                say "    2) $BIN allow <你的 wxid>     # 白名单默认全拒，加自己"
                say "    3) $BIN run                   # 前台长轮询，手机给这个 ClawBot 发消息即可"
                # 只有需要 spawn 别的二进制的目标才有这一步。
                step "检查运行期依赖 $AGENT_BIN"
                if command -v "$AGENT_BIN" >/dev/null 2>&1; then
                    printf '    已找到：%s\n' "$(command -v "$AGENT_BIN")"
                else
                    say "    警告：PATH 里找不到 $AGENT_BIN。"
                    say "    本通道靠 spawn 它来跑回合，缺了它 \`$BIN run\` 会直接报错退出。"
                    say "    装它：./scripts/install.sh coding-agent"
                fi
                ;;
        esac
    done
fi

if [ ${#TARGETS[@]} -gt 1 ]; then
    say ""
    say "已完成：${TARGETS[*]}"
fi

say ""
say "升级：git pull && ./scripts/install.sh ${TARGETS[*]}"
say "卸载：./scripts/install.sh ${TARGETS[*]} --uninstall"
