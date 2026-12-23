#!/usr/bin/env bash
# 功能验证：用 xdotool 发真实按键（XTEST 键盘路径已验证可用），触发 gterm 的快捷键与弹窗。
# 用法：./ui-test-key.sh "ctrl+shift+p" out/ui-settings.png
set -u
cd "$(dirname "$0")" || exit 1
unset WAYLAND_DISPLAY
export DISPLAY=:0
export XDG_CONFIG_HOME="$PWD/.devconfig"

KEYS=${1:-"ctrl+shift+p"}
OUT=${2:-out/ui-key.png}
mkdir -p out; rm -f "$OUT"

if [ ! -x ./target/debug/gterm ]; then cargo build || exit 1; fi
GTERM_PROBE=1 GTERM_TABS=1 ./target/debug/gterm >/tmp/gterm-key.log 2>&1 &
APP_PID=$!
sleep 9

WID=$(xdotool search --all --name "^gterm" 2>/dev/null | head -1)
if [ -z "$WID" ]; then echo "没找到窗口"; kill "$APP_PID" 2>/dev/null; exit 1; fi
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
    echo "窗口没有焦点，跳过（避免把按键打到别的窗口）"; kill "$APP_PID" 2>/dev/null; exit 1
fi

echo "发送按键: $KEYS"
xdotool key --clearmodifiers "$KEYS"
sleep 2
import -window "$WID" "$OUT" 2>/dev/null || magick import -window "$WID" "$OUT"
kill "$APP_PID" 2>/dev/null
wait "$APP_PID" 2>/dev/null
ls -la "$OUT" 2>/dev/null || echo "截图失败"
