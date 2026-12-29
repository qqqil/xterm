//! 标签内的分页布局树（左右 / 上下嵌套切分）。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitDir {
    /// 左右分页：新分页在右侧
    LeftRight,
    /// 上下分页：新分页在下方
    TopBottom,
}

/// 分页布局：叶子保存会话 id，Split 保存首个分页的像素尺寸（与 cpui `resizable` 一致）。
#[derive(Debug, Clone, PartialEq)]
pub enum Layout {
    Leaf(u64),
    Split {
        dir: SplitDir,
        size: f32,
        first: Box<Layout>,
        second: Box<Layout>,
    },
}

impl Layout {
    pub fn leaf(id: u64) -> Self {
        Layout::Leaf(id)
    }

    pub fn contains(&self, id: u64) -> bool {
        match self {
            Layout::Leaf(leaf) => *leaf == id,
            Layout::Split { first, second, .. } => first.contains(id) || second.contains(id),
        }
    }

    pub fn first_leaf(&self) -> Option<u64> {
        match self {
            Layout::Leaf(id) => Some(*id),
            Layout::Split { first, .. } => first.first_leaf(),
        }
    }

    pub fn leaf_count(&self) -> usize {
        match self {
            Layout::Leaf(_) => 1,
            Layout::Split { first, second, .. } => first.leaf_count() + second.leaf_count(),
        }
    }

    pub fn leaves(&self, out: &mut Vec<u64>) {
        match self {
            Layout::Leaf(id) => out.push(*id),
            Layout::Split { first, second, .. } => {
                first.leaves(out);
                second.leaves(out);
            }
        }
    }

    /// 把 `target` 叶子替换为一次切分，新分页为 second。返回是否找到 `target`。
    pub fn split(&mut self, target: u64, new_id: u64, dir: SplitDir, size: f32) -> bool {
        match self {
            Layout::Leaf(id) if *id == target => {
                *self = Layout::Split {
                    dir,
                    size,
                    first: Box::new(Layout::Leaf(target)),
                    second: Box::new(Layout::Leaf(new_id)),
                };
                true
            }
            Layout::Leaf(_) => false,
            Layout::Split { first, second, .. } => {
                first.split(target, new_id, dir, size) || second.split(target, new_id, dir, size)
            }
        }
    }

    /// 终端区域尺寸变化后，按比例调整各切分的大小（窗口缩放、侧栏开关）。
    pub fn rescale(&mut self, fx: f32, fy: f32) {
        match self {
            Layout::Leaf(_) => {}
            Layout::Split {
                dir,
                size,
                first,
                second,
            } => {
                let factor = match dir {
                    SplitDir::LeftRight => fx,
                    SplitDir::TopBottom => fy,
                };
                if factor.is_finite() && factor > 0.0 {
                    *size *= factor;
                }
                first.rescale(fx, fy);
                second.rescale(fx, fy);
            }
        }
    }

    /// 移除指定分页；若一个切分只剩一侧，则塌缩成那一侧。返回 (新布局, 是否移除)。
    pub fn remove(self, target: u64) -> (Option<Layout>, bool) {
        match self {
            Layout::Leaf(id) if id == target => (None, true),
            Layout::Leaf(_) => (Some(self), false),
            Layout::Split {
                dir,
                size,
                first,
                second,
            } => {
                let (new_first, removed_first) = first.remove(target);
                if removed_first {
                    return match new_first {
                        Some(first) => (
                            Some(Layout::Split {
                                dir,
                                size,
                                first: Box::new(first),
                                second,
                            }),
                            true,
                        ),
                        None => (Some(*second), true),
                    };
                }
                let first = new_first.expect("未移除时原布局保持不变");
                let (new_second, removed_second) = second.remove(target);
                if removed_second {
                    return match new_second {
                        Some(second) => (
                            Some(Layout::Split {
                                dir,
                                size,
                                first: Box::new(first),
                                second: Box::new(second),
                            }),
                            true,
                        ),
                        None => (Some(first), true),
                    };
                }
                let second = new_second.expect("未移除时原布局保持不变");
                (
                    Some(Layout::Split {
                        dir,
                        size,
                        first: Box::new(first),
                        second: Box::new(second),
                    }),
                    false,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaves(layout: &Layout) -> Vec<u64> {
        let mut out = Vec::new();
        layout.leaves(&mut out);
        out
    }

    #[test]
    fn split_and_remove_nested() {
        let mut layout = Layout::leaf(1);
        assert!(layout.split(1, 2, SplitDir::LeftRight, 400.0));
        assert!(layout.split(2, 3, SplitDir::TopBottom, 200.0));
        assert_eq!(leaves(&layout), vec![1, 2, 3]);
        assert_eq!(layout.leaf_count(), 3);
        assert_eq!(layout.first_leaf(), Some(1));

        let (layout, removed) = layout.remove(3);
        assert!(removed);
        let layout = layout.unwrap();
        assert_eq!(leaves(&layout), vec![1, 2]);
        match &layout {
            Layout::Split { dir, .. } => assert_eq!(*dir, SplitDir::LeftRight),
            _ => panic!("应塌缩回左右切分"),
        }

        let (layout, removed) = layout.remove(1);
        assert!(removed);
        let layout = layout.unwrap();
        assert_eq!(leaves(&layout), vec![2]);
        assert_eq!(layout.leaf_count(), 1);

        let (layout, removed) = layout.remove(2);
        assert!(removed);
        assert!(layout.is_none());
    }

    #[test]
    fn rescale_keeps_proportions_after_a_window_resize() {
        let mut layout = Layout::leaf(1);
        assert!(layout.split(1, 2, SplitDir::LeftRight, 400.0));
        assert!(layout.split(2, 3, SplitDir::TopBottom, 200.0));
        layout.rescale(2.0, 0.5);
        match &layout {
            Layout::Split {
                dir: SplitDir::LeftRight,
                size,
                first,
                second,
            } => {
                assert_eq!(*size, 800.0);
                assert!(matches!(**first, Layout::Leaf(1)));
                match &**second {
                    Layout::Split {
                        dir: SplitDir::TopBottom,
                        size,
                        ..
                    } => assert_eq!(*size, 100.0),
                    _ => panic!("嵌套切分应保留"),
                }
            }
            _ => panic!("应保留左右切分"),
        }
    }

    #[test]
    fn rescale_ignores_invalid_factors() {
        let mut layout = Layout::leaf(1);
        assert!(layout.split(1, 2, SplitDir::LeftRight, 400.0));
        layout.rescale(f32::NAN, 0.0);
        match &layout {
            Layout::Split { size, .. } => assert_eq!(*size, 400.0),
            _ => panic!("应保留切分"),
        }
    }

    #[test]
    fn remove_missing_keeps_tree() {
        let mut layout = Layout::leaf(1);
        assert!(layout.split(1, 2, SplitDir::TopBottom, 120.0));
        let before = layout.clone();
        let (layout, removed) = layout.remove(99);
        assert!(!removed);
        assert_eq!(layout.unwrap(), before);
    }
}
