#!/usr/bin/env bash
# gterm — 安装到系统（用户级，无需 sudo）
# 1) 构建 gterm release 二进制
# 2) 生成 ~/.local/bin/gterm 启动器
# 3) 注册图标并写入 ~/.local/share/applications/gterm.desktop
set -euo pipefail

APP_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GTERM_DIR="$APP_DIR/gterm"
GTERM_BIN="$GTERM_DIR/target/release/gterm"
BIN_DIR="$HOME/.local/bin"
APP_ENTRIES_DIR="$HOME/.local/share/applications"
ICON_BASE="$HOME/.local/share/icons/hicolor"

echo "==> 构建 gterm (release)"
if command -v cargo >/dev/null 2>&1; then
  # 默认工具链可能低于 rio-vt 的 MSRV 1.96.1；rustup 可用时优先 stable
  if cargo +stable --version >/dev/null 2>&1; then
    (cd "$GTERM_DIR" && cargo +stable build --release)
  else
    (cd "$GTERM_DIR" && cargo build --release)
  fi
elif [ -x "$GTERM_BIN" ]; then
  echo "==> 未找到 cargo，使用已有二进制: $GTERM_BIN"
else
  echo "错误：未找到 cargo，且 $GTERM_BIN 不存在" >&2
  exit 1
fi

# 1) 启动器
mkdir -p "$BIN_DIR"
LAUNCHER="$BIN_DIR/gterm"
# 写临时文件再 mv，避免覆盖正在运行的旧二进制时报 Text file busy
cat > "$LAUNCHER.tmp" <<EOF
#!/usr/bin/env bash
exec "$GTERM_BIN" "\$@"
EOF
chmod +x "$LAUNCHER.tmp"
mv -f "$LAUNCHER.tmp" "$LAUNCHER"
echo "==> 启动器: $LAUNCHER"

# 2) 图标
mkdir -p "$ICON_BASE/48x48/apps" "$ICON_BASE/128x128/apps" "$ICON_BASE/256x256/apps" "$ICON_BASE/512x512/apps" "$ICON_BASE/scalable/apps"
for size in 48 128 256 512; do
  cp -f "$APP_DIR/assets/icon.png" "$ICON_BASE/${size}x${size}/apps/gterm.png"
done
cp -f "$APP_DIR/assets/icon.svg" "$ICON_BASE/scalable/apps/gterm.svg"

# 3) 桌面入口
mkdir -p "$APP_ENTRIES_DIR"
DESKTOP="$APP_ENTRIES_DIR/gterm.desktop"
cat > "$DESKTOP" <<EOF
[Desktop Entry]
Name=gterm
Comment=gterm terminal manager (local shell / SSH)
Exec=$LAUNCHER
Icon=$APP_DIR/assets/icon.png
Terminal=false
Type=Application
Categories=System;TerminalEmulator;
Keywords=ssh;terminal;manager;
StartupWMClass=gterm
EOF
cp -f "$DESKTOP" "$APP_DIR/gterm.desktop"
echo "==> 桌面入口: $DESKTOP"

# 4) 刷新缓存
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$APP_ENTRIES_DIR" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$ICON_BASE" >/dev/null 2>&1 || true
fi
if command -v kbuildsycoca6 >/dev/null 2>&1; then
  kbuildsycoca6 >/dev/null 2>&1 || true
fi

echo "==> 安装完成。可通过应用菜单或运行 'gterm' 启动（确保 ~/.local/bin 在 PATH 中）。"
