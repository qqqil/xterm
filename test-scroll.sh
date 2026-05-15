#!/bin/bash

echo "=== 测试滚动问题 ==="
echo ""

echo "1. 生成大量输出（1000行）..."
for i in $(seq 1 1000); do
  echo "行 $i: 测试数据 - 这是一些长文本内容用于测试滚动行为 $(date +%H%M%S)"
done

echo ""
echo "2. 输出完成，现在请："
echo "   - 向上滚动查看历史"
echo "   - 再向下滑动尝试回到底部"
echo "   - 观察是否能滑到底部"
echo ""

echo "3. 继续输出更多内容..."
for i in $(seq 1001 2000); do
  echo "行 $i: 更多测试数据 - 用于验证滚动范围 $(date +%H%M%S)"
  sleep 0.01
done

echo ""
echo "=== 测试完成 ==="
echo "如果无法滑到底部，说明存在滚动范围计算问题"