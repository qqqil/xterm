#!/usr/bin/env bash
# 功能验证：X11(XWayland) 下用 xdotool 真实点击 gterm 窗口，然后触发截图。
# 用法：./ui-test.sh [窗口内相对X] [相对Y] [输出图]
#   默认点右下角「设置」按钮
set -u
cd "$(dirname "$0")" || exit 1
unset WAYLAND_DISPLAY
export DISPLAY=:0
export XDG_CONFIG_HOME="$PWD/.devconfig"

REL_X=${1:-}
REL_Y=${2:-}
OUT=${3:-out/ui-click.png}
mkdir -p out; rm -f "$OUT"

if [ ! -x ./target/debug/gterm ]; then cargo build || exit 1; fi
GTERM_PROBE=1 GTERM_TABS=1 ./target/debug/gterm >/tmp/gterm-ui.log 2>&1 &
APP_PID=$!
sleep 9

WID=$(xdotool search --all --name "^gterm" 2>/dev/null | head -1)
if [ -z "$WID" ]; then
    echo "没找到窗口"; kill "$APP_PID" 2>/dev/null; exit 1
fi
timeout 5 xdotool windowactivate "$WID" >/dev/null 2>&1 || true
sleep 1
ACTIVE=$(xdotool getactivewindow 2>/dev/null)
if [ "$WID" != "$ACTIVE" ]; then
    timeout 5 wmctrl -i -a "$(printf '0x%08x' "$WID")" >/dev/null 2>&1 || true
    sleep 1
    ACTIVE=$(xdotool getactivewindow 2>/dev/null)
fi
echo "window=$WID active=$ACTIVE"
if [ "$WID" != "$ACTIVE" ]; then
    echo "窗口没有焦点，跳过点击（避免点到别的窗口）"; kill "$APP_PID" 2>/dev/null; exit 1
fi

eval "$(xdotool getwindowgeometry --shell "$WID")"
REL_X=${REL_X:-$((WIDTH - 30))}
REL_Y=${REL_Y:-$((HEIGHT - 16))}
CLICK_X=$((X + REL_X))
CLICK_Y=$((Y + REL_Y))
echo "窗口 ${WIDTH}x${HEIGHT}+${X}+${Y} → 点击窗口内 ($REL_X,$REL_Y) = 屏幕 ($CLICK_X,$CLICK_Y)"
xdotool mousemove --sync "$CLICK_X" "$CLICK_Y"
sleep 1
# 按下/抬起分开送，避免两次事件落在同一帧
xdotool mousedown 1
sleep 0.35
xdotool mouseup 1
echo "click sent"
sleep 2
xdotool mousemove --sync "$((X + WIDTH / 2))" "$((Y + HEIGHT / 2))"
sleep 1

import -window "$WID" "$OUT" 2>/dev/null || magick import -window "$WID" "$OUT"
kill "$APP_PID" 2>/dev/null
wait "$APP_PID" 2>/dev/null
ls -la "$OUT" 2>/dev/null || echo "截图失败"
