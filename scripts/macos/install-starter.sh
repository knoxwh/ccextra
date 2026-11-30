#!/bin/bash
set -euo pipefail

# 安装/加载 starter 中转 LaunchAgent（~/Library/LaunchAgents/<label>.plist）。
# starter 只做一件事：经仓库内 scripts/macos/ccextra-starter 执行 launchctl bootstrap gui/<UID> <目标 plist>
# （单独脚本使登录项列表显示 ccextra-starter 而非 launchctl；仓库移动后需重跑 start.sh 重装）；RunAtLoad=false、无 KeepAlive，
# 登录时只加载不运行，因此不会开机自启。start.sh / service.sh 不再在终端里直接 bootstrap 目标服务，
# 而是 kickstart starter：在 GUI App（Ghostty、Terminal 等）进程里执行的 bootstrap 会被 launchd 记为
# 该 App 的归属服务，App 退出时 loginwindow 强退会连同目标服务一起移除（KeepAlive 不会拉回）；
# 由 starter（launchd 自身拉起的 job）执行 bootstrap 则不归属任何 App。
# 用法: install-starter.sh <starter-label> <目标 plist 绝对路径> <starter 日志文件>
#   不 kickstart；label 被禁用（如在登录项里关掉）时报错并提示 launchctl enable，不自动 enable。
# 幂等：每次调用先把 starter 日志按日滚动，再仅在渲染结果变化时 reload starter（未加载则 bootstrap）。

if [ "$#" -ne 3 ]; then
    echo "用法: $0 <starter-label> <target-plist> <log-file>" >&2
    exit 1
fi

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
LABEL="$1"
TARGET="$2"
LOG_FILE="$3"
UID_NUM="$(id -u)"
DOMAIN="gui/${UID_NUM}"
SERVICE="${DOMAIN}/${LABEL}"
SRC="${REPO}/scripts/macos/${LABEL}.plist"
DST="${HOME}/Library/LaunchAgents/${LABEL}.plist"

if [ ! -f "$SRC" ]; then
    echo "错误: 找不到 starter plist 模板 $SRC" >&2
    exit 1
fi
if [ ! -x "${REPO}/scripts/macos/ccextra-starter" ]; then
    echo "错误: 缺少可执行的 ${REPO}/scripts/macos/ccextra-starter" >&2
    exit 1
fi
if [ ! -f "$TARGET" ]; then
    echo "错误: 目标 plist 不存在 $TARGET" >&2
    exit 1
fi

if launchctl print-disabled "$DOMAIN" 2>/dev/null \
    | grep -qF -e "\"${LABEL}\" => disabled" -e "\"${LABEL}\" => true"; then
    echo "错误: ${LABEL} 已被禁用，无法启动；请先执行: launchctl enable ${SERVICE}" >&2
    exit 1
fi

mkdir -p "$(dirname "$DST")" "$(dirname "$LOG_FILE")"

# 按日滚动（对齐 ccextra.launchd 日志）：非空则并入 <name>.YYYY-MM-DD.log，旧日期由 start.sh /
# rotate_official_logs 清理。须在下方"已加载且未变化即退出"之前；starter 为一次性进程，
# 每次 kickstart 由 launchd 重新打开日志，此时未在运行，挪走文件不影响句柄
if [ -s "$LOG_FILE" ]; then
    cat "$LOG_FILE" >> "${LOG_FILE%.log}.$(date +%Y-%m-%d).log"
    rm -f "$LOG_FILE"
fi

# 占位符按字面替换（路径可含空格；不做 XML 转义，路径不应含 & <）。
# 临时文件不放 LaunchAgents（中断残留会被 launchd 当作 agent 加载）；退出时只删这一个确切路径
tmp="$(mktemp "${TMPDIR:-/tmp}/ccextra-starter.XXXXXX")"
trap 'rm -f "$tmp"' EXIT
if ! S_REPO="$REPO" S_TARGET="$TARGET" S_LOG="$LOG_FILE" awk '
    function rep(s, k, v,    out, i) {
        out = ""
        while ((i = index(s, k)) > 0) {
            out = out substr(s, 1, i - 1) v
            s = substr(s, i + length(k))
        }
        return out s
    }
    {
        $0 = rep($0, "@REPO@", ENVIRON["S_REPO"])
        $0 = rep($0, "@TARGET@", ENVIRON["S_TARGET"])
        $0 = rep($0, "@LOG@", ENVIRON["S_LOG"])
        print
    }' "$SRC" > "$tmp"; then
    exit 1
fi

changed=no
if ! cmp -s "$tmp" "$DST"; then
    chmod 644 "$tmp"
    mv -f "$tmp" "$DST"
    changed=yes
    echo "installed: $DST"
fi

if launchctl print "$SERVICE" >/dev/null 2>&1; then
    [ "$changed" = no ] && exit 0
    # 定义变化时 kickstart 不会重载，先 bootout 再 bootstrap（starter 平时不在运行）
    echo "starter plist changed, reloading $SERVICE"
    launchctl bootout "$SERVICE" 2>/dev/null || true
    # bootout 可能异步完成，立刻 bootstrap 偶发 5/37；最多等约 2 秒到查不到为止
    for _ in $(seq 1 20); do
        launchctl print "$SERVICE" >/dev/null 2>&1 || break
        sleep 0.1
    done
fi
echo "bootstrap $DOMAIN <- $DST"
launchctl bootstrap "$DOMAIN" "$DST"
