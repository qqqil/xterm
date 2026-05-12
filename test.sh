#!/bin/bash

echo "====================================="
echo "  SSH 终端管理器 - 功能测试"
echo "====================================="
echo ""

# 测试 1: 检查进程是否运行
echo "✓ 测试 1: 应用启动检查"
if ps aux | grep "electron39 \." | grep -v grep | grep -v "code.mjs" > /dev/null; then
    echo "  ✅ 应用已成功启动"
else
    echo "  ❌ 应用未启动"
fi
echo ""

# 测试 2: 检查配置文件
echo "✓ 测试 2: 配置文件检查"
CONFIG_PATH="$HOME/.config/terminal-manager/connections.json"
if [ -f "$CONFIG_PATH" ]; then
    echo "  ✅ 配置文件存在: $CONFIG_PATH"
    echo "  📄 内容: $(cat $CONFIG_PATH)"
else
    echo "  ℹ️  配置文件尚未创建（首次添加连接后生成）"
fi
echo ""

# 测试 3: 检查依赖
echo "✓ 测试 3: 依赖检查"
if [ -d "node_modules/node-pty" ]; then
    echo "  ✅ node-pty 已安装"
else
    echo "  ❌ node-pty 未安装"
fi

if command -v ssh &> /dev/null; then
    echo "  ✅ ssh 命令可用"
else
    echo "  ❌ ssh 命令不可用"
fi
echo ""

# 测试 4: 检查文件完整性
echo "✓ 测试 4: 项目文件检查"
FILES=("main.js" "preload.js" "index.html" "package.json")
for file in "${FILES[@]}"; do
    if [ -f "$file" ]; then
        echo "  ✅ $file 存在"
    else
        echo "  ❌ $file 缺失"
    fi
done
echo ""

# 测试 5: 检查桌面集成
echo "✓ 测试 5: 桌面菜单集成"
if [ -f "$HOME/.local/share/applications/terminal-manager.desktop" ]; then
    echo "  ✅ 应用已安装到系统菜单"
else
    echo "  ❌ 应用未安装到系统菜单"
fi
echo ""

# 测试 6: node-pty 模块
echo "✓ 测试 6: node-pty 模块测试"
node -e "const pty = require('node-pty'); console.log('  ✅ node-pty 加载成功:', typeof pty.spawn === 'function' ? 'spawn 函数可用' : 'spawn 函数不可用');" 2>/dev/null || echo "  ❌ node-pty 加载失败"
echo ""

echo "====================================="
echo "  手动测试项目（请在应用中验证）"
echo "====================================="
echo ""
echo "1. 本地终端测试："
echo "   - 点击「本地终端」按钮"
echo "   - 输入 'ls' 并按回车"
echo "   - 应该看到文件列表输出"
echo ""
echo "2. 连接管理测试："
echo "   - 点击 + 添加新连接"
echo "   - 填写名称、主机、用户名"
echo "   - 保存后应该出现在左侧列表"
echo ""
echo "3. 双击连接测试："
echo "   - 双击左侧连接项"
echo "   - 应该开始 SSH 连接"
echo ""
echo "4. 选中文本复制测试："
echo "   - 在终端中用鼠标选择文本"
echo "   - 松开鼠标后应该自动复制"
echo "   - 底部显示「已复制到剪贴板」提示"
echo ""
echo "5. 右键粘贴测试："
echo "   - 在终端区域右键点击"
echo "   - 选择「粘贴」菜单项"
echo "   - 剪贴板内容应该输入到终端"
echo ""
echo "====================================="
