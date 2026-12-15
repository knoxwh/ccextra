#!/usr/bin/env bash
# zsh/sh 直接执行时转投 bash
if [ -z "${BASH_VERSION:-}" ]; then
    exec bash "$0" "$@"
fi
set -uo pipefail

# 本机回环检查出站 TLS 指纹有没有漂移（不联网）：
#   Bun 档位：claude_fp_loopback 测试（wreq/BoringSSL），对比 TARGET_JA4 / TARGET_JA3_HASH
#   默认档位：default_fp_loopback 测试（reqwest/rustls），对比基线 JA4 / 排序 JA3
# 用法：scripts/check_fingerprints.sh
# 升级 wreq/btls/reqwest/rustls（cargo update）后必跑；失败时看输出里的 ja4_r / ja3 原串。

BASE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

case "${1:-}" in
    "") ;;
    -h|--help) sed -n "8,12p" "$0"; exit 0 ;;
    *) echo "未知参数: $1" >&2; exit 2 ;;
esac

declare -a RESULTS=()
FAILED=0

echo "==> Bun 档位（ccextra $(git -C "$BASE_DIR" rev-parse --short HEAD 2>/dev/null || echo ?)）"
if (cd "$BASE_DIR" && cargo test -q -p ccextra-server --test claude_fp_loopback); then
    RESULTS+=("Bun 档位    OK")
else
    RESULTS+=("Bun 档位    FAIL"); FAILED=1
fi

echo "==> 默认档位"
if (cd "$BASE_DIR" && cargo test -q -p ccextra-server --test default_fp_loopback); then
    RESULTS+=("默认档位    OK")
else
    RESULTS+=("默认档位    FAIL"); FAILED=1
fi

echo
echo "==> 汇总"
printf "  %s\n" "${RESULTS[@]}"
exit $FAILED
