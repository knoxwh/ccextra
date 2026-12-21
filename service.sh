#!/bin/bash
set -euo pipefail

# 统一入口: ./service.sh start|stop|restart|status
# 管理 8222 主实例(复用 start.sh / stop.sh,LaunchAgent io.github.knoxwh.ccextra)

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
UID_NUM="$(id -u)"
DOMAIN="gui/${UID_NUM}"
MAIN_SERVICE="${DOMAIN}/io.github.knoxwh.ccextra"

status_line() {
    local name="$1" service="$2" port="$3" loaded=no health=down pid
    launchctl print "$service" >/dev/null 2>&1 && loaded=yes
    curl -sf "http://127.0.0.1:${port}/health" >/dev/null 2>&1 && health=ok
    pid=$(lsof -ti ":${port}" -sTCP:LISTEN 2>/dev/null | head -1 || true)
    echo "$name: port=$port launchd_loaded=$loaded health=$health pid=${pid:--}"
}

case "${1:-}" in
    start)
        "$SCRIPT_DIR/start.sh"
        ;;
    stop)
        "$SCRIPT_DIR/stop.sh"
        ;;
    restart)
        "$SCRIPT_DIR/stop.sh"
        "$SCRIPT_DIR/start.sh"
        ;;
    status)
        status_line main "$MAIN_SERVICE" 8222
        ;;
    *)
        echo "用法: $0 start|stop|restart|status" >&2
        exit 1
        ;;
esac
