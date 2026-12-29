#!/usr/bin/env bash
#
# 从本仓库源码构建并安装二进制（macOS / Ubuntu）。
#
# # 用法
#
#   ./scripts/install.sh                  # 默认装 ys-agent
#   ./scripts/install.sh weixin-channel   # 装 ys-weixin-channel
#   ./scripts/install.sh hooks            # 装 git 钩子（改 core.hooksPath，不构建）
#   ./scripts/install.sh all              # 两个二进制（钩子有单独目标）
#   ./scripts/install.sh --dest DIR       # 换安装目录（等价 --prefix DIR）
#   ./scripts/install.sh --dry-run        # 只报告将做什么，不构建、不落盘
#   ./scripts/install.sh --uninstall      # 删除已安装的二进制
#   ./scripts/install.sh --no-deps        # 构建依赖只检查、不自动装
#   ./scripts/install.sh --optional-deps  # 顺带装可选运行期依赖（rg/fd/tesseract）
#
# 目标名可写在任意位置，也可给多个（如 `ys-agent weixin-channel`）；默认 `ys-agent`
# （历史行为，等价 `./scripts/install.sh`）。`all` 单独使用，不与其它目标并写。
#
# # 设计取舍
#
# - **不联网下载二进制**：只从当前 checkout 构建（ADR-0015 的自我定位）。升级 = `git pull`
#   后重跑本脚本，它会原地覆盖安装。
# - **默认只装一个目标**：`weixin-channel` 要 spawn `ys-agent` 才能工作，两个组件的
#   安装时机由用户决定；要两个都装就显式写 `all`。git 钩子不在 `all` 里 ——
#   它改的是仓库 git 配置，与装二进制无关，各自单独跑。
# - 可重复执行：构建走 cargo 增量（第二次起只重链），安装用 临时文件 + `mv` 原子替换。
# - 二进制名 = crate 名，都带 `ys-` 前缀；目录名不带，故 NAME（目录）与 BIN（产物）分开。
# - `ys-agent` 目标顺带构建安装 `ys-seabox`（独立 CLI crate，给其他服务用；
#   `ys-agent` 自己走库，不 fork 它）—— `EXTRA_BINS` 字段。
# - `hooks` 不参与构建：写 git 配置而非拷文件。
# - **构建依赖缺了就装，可选依赖默认只报告**：Debian/Ubuntu 上缺
#   `build-essential` / `pkg-config` / `libssl-dev` 时自动 `apt-get install`
#   （`--no-deps` 关掉，别的发行版不猜包管理器、只给命令）；`rg` / `fd` /
#   `tesseract` 缺了只是能力降级（ADR-0015 明确不下载），默认列出缺口与命令，
#   要本脚本装就加 `--optional-deps`。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MIN_RUST="1.88"                 # 与 Cargo.toml 的 `rust-version` 一致
DEST="${YUSHAN_INSTALL_DIR:-$HOME/.local/bin}"
DRY_RUN=0
UNINSTALL=0
NO_DEPS=0
OPTIONAL_DEPS=0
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
        ys-agent|coding-agent|coding)   printf 'ys-agent\n' ;;
        weixin-channel|weixin) printf 'weixin-channel\n' ;;
        hooks)                 printf 'hooks\n' ;;
        all)                   printf 'ys-agent\nweixin-channel\n' ;;
        *)  return 1 ;;
    esac
}

# 目标表：目录名 → 二进制名 / 运行期依赖 / 状态目录 / 下一步文案。
# 目录名与 crate 名不一致（`apps/weixin-channel` vs `ys-weixin-channel`），故两者分开。
set_target() {
    case "$1" in
        ys-agent)
            NAME="ys-agent"; BIN="ys-agent"; AGENT_BIN=""
            # `ys-seabox` 是独立 CLI crate（给其他服务用），随 ys-agent 一起装（设计 D12）。
            EXTRA_BINS="ys-seabox"
            STATE_DIR=".yushan"
            NEXT_CODING=1
            ;;
        weixin-channel)
            NAME="weixin-channel"; BIN="ys-weixin-channel"; AGENT_BIN="ys-agent"
            EXTRA_BINS=""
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
        --dry-run)        DRY_RUN=1; shift ;;
        --no-deps)        NO_DEPS=1; shift ;;
        --optional-deps)  OPTIONAL_DEPS=1; shift ;;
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
            && die "all 不能与其它目标同时给（它已包含 ys-agent / weixin-channel）"
    done
fi

TARGETS=()
add_target() {
    local t
    for t in "${TARGETS[@]:-}"; do [ "$t" = "$1" ] && return 0; done
    TARGETS+=("$1")
}

if [ ${#POSITIONAL[@]} -eq 0 ]; then
    POSITIONAL=(ys-agent)
fi
for t in "${POSITIONAL[@]}"; do
    names="$(expand_target "$t")" \
        || die "未知目标: $t（可选 ys-agent / weixin-channel / hooks / all）"
    while IFS= read -r n; do add_target "$n"; done <<< "$names"
done

# 目标目录统一成绝对路径，避免在子 shell 里 `cd` 后变成相对路径。
case "$DEST" in
    /*) ;;
    *)  DEST="$PWD/$DEST" ;;
esac

VERSION="$(sed -n 's/^version *= *"\(.*\)"/\1/p' "$ROOT/Cargo.toml" 2>/dev/null | head -1)"

has_binary_target() {
    case " ${TARGETS[*]} " in
        *" ys-agent "*|*" weixin-channel "*) return 0 ;;
        *) return 1 ;;
    esac
}

# ---- 卸载：只删二进制，不碰状态目录（会话 / 凭证 / skill 属用户数据）------------
uninstall_binary() {
    local b
    for b in "$BIN" $EXTRA_BINS; do
        if [ -f "$DEST/$b" ]; then
            if [ "$DRY_RUN" -eq 1 ]; then
                say "将删除：$DEST/$b"
            else
                rm -f "$DEST/$b"
                say "已删除：$DEST/$b"
            fi
        else
            say "$DEST/$b 不存在，无需卸载"
        fi
    done
    say "（未改动 ~/${STATE_DIR}：用户数据保留）"
}

# ---- 1. 确认是在本仓库里跑 ------------------------------------------------
[ -f "$ROOT/Cargo.toml" ] || die "找不到 $ROOT/Cargo.toml —— 请在仓库的 checkout 里运行（git clone 后执行 ./scripts/install.sh）"
for t in "${TARGETS[@]}"; do
    case "$t" in
        hooks)  [ -d "$ROOT/scripts/git-hooks" ] || die "找不到 $ROOT/scripts/git-hooks" ;;
        *)      grep -q "apps/$t" "$ROOT/Cargo.toml" \
                    || die "$ROOT 不是 YuShan 仓库（workspace 成员表里没有 apps/$t）" ;;
    esac
done

if [ "$UNINSTALL" -eq 1 ]; then
    for t in "${TARGETS[@]}"; do
        case "$t" in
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

# ---- 系统依赖：构建依赖缺了就装，运行期可选包只报告 ------------------------
# 判定条件与包名必须**分开写**：`libssl-dev` 缺不缺看的是 openssl 头文件
# （`pkg-config --exists openssl`），`command -v libssl-dev` 永远查不到。

# `/etc/os-release` 里的 ID 与 ID_LIKE（去引号、按词拆行）—— 决定能不能用 apt。
os_release_ids() {
    [ -r /etc/os-release ] || return 0
    sed -n 's/^\(ID\|ID_LIKE\)=//p' /etc/os-release | tr -d '"' | tr ' ' '\n'
}

# 为什么不用 `grep -q` 直接接管道：配合 `pipefail`，grep 早退会让上游吃 SIGPIPE，
# 整条管道就变成非零 —— 命中反而报「不是 Debian」。
is_debian_like() {
    local ids
    ids="$(os_release_ids)"
    printf '%s\n' "$ids" | grep -xE 'debian|ubuntu' >/dev/null
}

# 缺哪些构建包（每行一个 apt 包名；空 = 齐备）。
# 构建期的三条硬依赖正好对应 Cargo.lock 里的 `cc` / `openssl-sys` / `pkg-config`：
# 没有 build.rs、cmake、bindgen，不需要别的。macOS 的 cc 走 xcode-select，与此无关。
missing_build_pkgs() {
    [ "$(uname -s)" = "Linux" ] || return 0
    command -v cc >/dev/null 2>&1 || printf 'build-essential\n'
    command -v pkg-config >/dev/null 2>&1 || printf 'pkg-config\n'
    # reqwest 默认 native-tls ⇒ openssl-sys 要头文件；macOS 走 Security.framework 不要。
    # pkg-config 自己缺时也把 libssl-dev 算上（查不了就当缺，多装个开发包无害）。
    pkg-config --exists openssl >/dev/null 2>&1 || printf 'libssl-dev\n'
}

# 缺哪些运行期可选依赖：`展示名<TAB>apt 包名<TAB>brew 包名<TAB>后果` 每行一条。
# 缺了只降级（ADR-0015：不下载），所以这里只报缺口 + 各平台的装法。
missing_optional_rows() {
    command -v git >/dev/null 2>&1 \
        || printf 'git\tgit\tgit\t依赖 git 的功能不可用（git 钩子 / worktree / 提交相关）\n'
    command -v rg >/dev/null 2>&1 \
        || printf 'ripgrep\tripgrep\tripgrep\tgrep 降级为 POSIX grep（不读 .gitignore，大仓库慢）\n'
    if ! command -v fd >/dev/null 2>&1 && ! command -v fdfind >/dev/null 2>&1; then
        printf 'fd\tfd-find\tfd\tfind 降级为 POSIX find（不读 .gitignore）\n'
    fi
    command -v tesseract >/dev/null 2>&1 \
        || printf 'tesseract\ttesseract-ocr tesseract-ocr-chi-sim\ttesseract tesseract-lang\tocr 工具不可用（无 OCR 后端）\n'
}

# 装包命令的文本形态（给 dry-run 与提示用）：macOS 走 brew，Debian/Ubuntu 走 apt。
# 其它平台返回 1 —— 不猜包管理器（包名还各不相同）。
pkg_hint() {
    if [ "$(uname -s)" = "Darwin" ]; then
        printf 'brew install %s' "$2"
    elif is_debian_like; then
        printf 'sudo apt-get install -y %s' "$1"
    else
        return 1
    fi
}

# 用 apt 装包：登录态不是 root 就套 sudo（无 sudo 就报错，把命令给全）。
apt_install() {
    local pkgs="$1" sudo=""
    if [ "$(id -u)" -ne 0 ]; then
        command -v sudo >/dev/null 2>&1 \
            || die "装包需要 root 但找不到 sudo。请以 root 执行：apt-get install -y $pkgs"
        sudo="sudo"
    fi
    say "    $sudo apt-get update"
    # shellcheck disable=SC2086
    $sudo env DEBIAN_FRONTEND=noninteractive apt-get update -qq \
        || die "apt-get update 失败（看上面的 apt 输出：源或网络问题）"
    say "    $sudo apt-get install -y $pkgs"
    # shellcheck disable=SC2086
    $sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y $pkgs \
        || die "apt-get install $pkgs 失败（看上面的 apt 输出）"
    hash -r 2>/dev/null || true   # 新装的二进制要在本 shell 的 PATH 里可见
}

# 构建依赖：Linux 上缺了就 apt 装（`--no-deps` 关掉、dry-run 只报告）。
ensure_build_deps() {
    if [ "$(uname -s)" != "Linux" ]; then
        command -v cc >/dev/null 2>&1 || die "找不到 C 链接器 cc。macOS：xcode-select --install"
        return 0
    fi

    local missing pkgs
    missing="$(missing_build_pkgs)"
    if [ -z "$missing" ]; then
        say "    构建依赖齐备（cc / pkg-config / openssl 头文件）"
        return 0
    fi
    pkgs="$(printf '%s\n' "$missing" | tr '\n' ' ' | sed 's/ *$//')"

    # 只认 Debian/Ubuntu 的 apt；别的发行版不猜包管理器（包名还各不相同）。
    is_debian_like \
        || die "缺少构建依赖：$pkgs。本脚本只在 Debian/Ubuntu 上自动装包，别的发行版请自己装这集的 -dev / devel 包。"
    [ "$NO_DEPS" -eq 0 ] \
        || die "缺少构建依赖：$pkgs。--no-deps 下不自动装，请执行：sudo apt-get install -y $pkgs"
    if [ "$DRY_RUN" -eq 1 ]; then
        say "    缺少构建依赖：$pkgs"
        say "    dry-run 下不执行：sudo apt-get install -y $pkgs"
        return 0
    fi

    step "安装构建依赖（$pkgs）"
    apt_install "$pkgs"
    # 装完复查：apt 部分成功时，故障得现在报，不要拖到编译期成为怪错。
    missing="$(missing_build_pkgs)"
    [ -z "$missing" ] \
        || die "apt 跑完仍缺：$(printf '%s\n' "$missing" | tr '\n' ' ')。检查 apt 源 / 权限后重跑."
    say "    构建依赖已就位"
}

# 运行期可选依赖：默认只列出缺口与安装命令；`--optional-deps` 才让本脚本装（仅 apt）。
report_optional_deps() {
    local rows
    rows="$(missing_optional_rows)"
    [ -n "$rows" ] || return 0

    step "可选运行期依赖（缺了只降级，不影响安装）"
    printf '%s\n' "$rows" | while IFS="$(printf '\t')" read -r name _apt _brew effect; do
        printf '    缺 %-14s %s\n' "$name" "$effect"
    done

    local apts brews hint
    apts="$(printf '%s\n' "$rows" | cut -f2 | tr '\n' ' ' | sed 's/ *$//')"
    brews="$(printf '%s\n' "$rows" | cut -f3 | tr '\n' ' ' | sed 's/ *$//')"
    # 不认识的平台（非 macOS / 非 Debian 系 Linux）没有 hint，只列名字。
    hint="$(pkg_hint "$apts" "$brews" 2>/dev/null)" || hint=""

    if [ "$OPTIONAL_DEPS" -eq 1 ] && is_debian_like; then
        if [ "$DRY_RUN" -eq 1 ]; then
            say "    dry-run 下不执行：${hint:-apt-get install -y $apts}"
            return 0
        fi
        step "安装可选运行期依赖（$apts）"
        apt_install "$apts"
        return 0
    fi

    if [ -n "$hint" ]; then
        say "    装它们：$hint"
        # `[ ... ] && say ...` 会在条件为假时让函数返回非零（set -e 下直接退出）—— 写成 if。
        if [ "$OPTIONAL_DEPS" -eq 0 ]; then
            say "    或加 --optional-deps 让本脚本装（仅 Debian/Ubuntu）。"
        fi
    else
        say "    装它们：用你的包管理器装 $apts"
    fi
}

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

    ensure_build_deps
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
        report_optional_deps
    fi
    say ""
    for t in "${TARGETS[@]}"; do
        case "$t" in
            hooks)  say "将设置 git 配置 core.hooksPath = scripts/git-hooks" ;;
            *)      set_target "$t"
                    say "将构建并安装 $DEST/$BIN"; for x in $EXTRA_BINS; do say "将构建并安装 $DEST/$x"; done ;;
        esac
    done
    say ""
    say "dry-run：未构建、未写入任何文件。"
    exit 0
fi

if has_binary_target; then
    step "检查工具链"
    check_toolchain
    report_optional_deps
fi

# ---- 4. 逐目标执行 --------------------------------------------------------
install_binary() {
    set_target "$1"
    step "安装 $BIN"
    printf '    源目录 : %s\n' "$ROOT"
    printf '    安装到 : %s\n' "$DEST"
    printf '    版本   : %s\n' "${VERSION:-未知}"

    # 走仓库的统一入口（AGENTS.md：不要裸 cargo build）：它按需清理 debug 增量垃圾。
    local pkgs=(-p "$BIN")
    local x
    for x in $EXTRA_BINS; do pkgs+=(-p "$x"); done
    step "构建 release（首次全量编译约 2~5 分钟）"
    if [ -x "$ROOT/scripts/cargo-build.sh" ]; then
        ( cd "$ROOT" && ./scripts/cargo-build.sh build --release --locked "${pkgs[@]}" )
    else
        ( cd "$ROOT" && cargo build --release --locked "${pkgs[@]}" )
    fi

    local b
    for b in "$BIN" $EXTRA_BINS; do
        local built="$ROOT/target/release/$b"
        [ -x "$built" ] || die "构建结束但找不到 $built"

        # 临时文件 + mv：正在运行的旧二进制也能被替换。
        step "安装 $b 到 $DEST"
        mkdir -p "$DEST"
        TMPFILE="$DEST/.$b.tmp.$$"
        cp "$built" "$TMPFILE"
        chmod 755 "$TMPFILE"
        mv -f "$TMPFILE" "$DEST/$b"
        TMPFILE=""

        # 自检：`--help` 不联网、不读状态文件，适合做冒烟测试。
        "$DEST/$b" --help >/dev/null || die "$DEST/$b 自检失败（--help 未正常退出）"
        printf '    已安装：%s\n' "$DEST/$b"
    done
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
            ys-agent)
                say "  [ys-agent]"
                say "    1) 启动后输入 /login 选 provider 并填 API key（凭证存在 ~/.yushan）"
                say "    2) ys-agent -p \"这个项目是做什么的\"    # 一次性输出"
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
                    say "    装它：./scripts/install.sh ys-agent"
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
