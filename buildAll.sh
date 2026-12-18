#!/usr/bin/env sh
# buildAll.ps1 的 POSIX sh 包装，兼容 macOS(zsh/bash) 与 Ubuntu(bash/dash)。
set -eu

usage() {
    cat <<'EOF'
用法: ./buildAll.sh [选项]

选项:
  --target <目标>      只构建指定目标；可重复，也可用逗号分隔
  --output <目录>      全新的输出目录，不覆盖已有目录
  --toolchain <工具链> 普通目标使用的 Rust 工具链，MIPS 始终使用 Nightly
  --native             使用 cargo build 而非 cargo zigbuild
  --list-targets       列出可用目标
  -h, --help           显示本帮助
EOF
}

die() {
    printf 'buildAll.sh: %s\n' "$*" >&2
    exit 2
}

targets=""
output=""
toolchain=""
native=0
list_targets=0

while [ $# -gt 0 ]; do
    case "$1" in
        --target)
            [ $# -ge 2 ] || die "--target 需要一个参数"
            [ -n "$2" ] || die "--target 不能为空"
            targets="$targets
$2"
            shift 2
            ;;
        --target=*)
            value=${1#--target=}
            [ -n "$value" ] || die "--target 不能为空"
            targets="$targets
$value"
            shift
            ;;
        --output)
            [ $# -ge 2 ] || die "--output 需要一个参数"
            [ -n "$2" ] || die "--output 不能为空"
            output=$2
            shift 2
            ;;
        --output=*)
            output=${1#--output=}
            [ -n "$output" ] || die "--output 不能为空"
            shift
            ;;
        --toolchain)
            [ $# -ge 2 ] || die "--toolchain 需要一个参数"
            [ -n "$2" ] || die "--toolchain 不能为空"
            toolchain=$2
            shift 2
            ;;
        --toolchain=*)
            toolchain=${1#--toolchain=}
            [ -n "$toolchain" ] || die "--toolchain 不能为空"
            shift
            ;;
        --native)
            native=1
            shift
            ;;
        --list-targets)
            list_targets=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --)
            shift
            [ $# -eq 0 ] || die "不接受位置参数: $1"
            break
            ;;
        *)
            die "未知参数: $1（使用 --help 查看用法）"
            ;;
    esac
done

set --
if [ -n "$targets" ]; then
    while IFS= read -r target; do
        [ -n "$target" ] || continue
        case "$target" in
            *[!A-Za-z0-9._-]*) die "非法目标名: $target" ;;
        esac
        set -- "$@" --target "$target"
    done <<EOF
$(printf '%s\n' "$targets" | tr ',' '\n')
EOF
fi
[ -z "$output" ] || set -- "$@" --output "$output"
[ -z "$toolchain" ] || set -- "$@" --toolchain "$toolchain"
[ "$native" -eq 0 ] || set -- "$@" --native
[ "$list_targets" -eq 0 ] || set -- "$@" --list-targets

if command -v python3 >/dev/null 2>&1; then
    python_cmd=python3
elif command -v python >/dev/null 2>&1 &&
     python -c 'import sys; raise SystemExit(0 if sys.version_info >= (3, 9) else 1)' >/dev/null 2>&1; then
    python_cmd=python
else
    die "未找到 Python 3.9+（请安装 python3）"
fi

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
set +e
"$python_cmd" "$script_dir/tools/build_release.py" "$@"
exit_code=$?
set -e
if [ "$exit_code" -ne 0 ]; then
    printf 'Release build failed (exit %d)\n' "$exit_code" >&2
    exit "$exit_code"
fi
