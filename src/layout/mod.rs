//! 与 Win32 解耦的纯几何布局：矩形、尺寸表达式和递归分区树。

pub mod expr;
pub mod editor_ops;
pub mod tree;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    /// 可见宽度；空矩形或反向矩形返回 0。
    pub fn width(&self) -> i32 {
        self.right.saturating_sub(self.left).max(0)
    }

    /// 可见高度；空矩形或反向矩形返回 0。
    pub fn height(&self) -> i32 {
        self.bottom.saturating_sub(self.top).max(0)
    }

    /// 半开区间 `[left, right) × [top, bottom)`，便于最近邻像素命中测试。
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

pub const GOLDEN_RATIO: f64 = 1.618_033_988_75;

/// 以两步法生成严格 `1.618:1` 黄金矩形并在 `area` 内居中：
/// 1. 优先从宽度出发：`w = W * ratio`、`h = w / 1.618`，若 `h <= H`（装得下）直接使用；
/// 2. 若高度超过 `H`（如 21:9 带鱼屏配大档位），改从高度出发：`h = H * ratio`、`w = h * 1.618`
///    （若极端窄区导致 `w > W`，再按 `W` 等比收口防越界）。
pub fn compute_golden_center_rect(area: Rect, width_ratio: f64) -> Rect {
    let aw = area.width();
    let ah = area.height();
    if aw <= 0 || ah <= 0 {
        return area;
    }
    let ratio = if width_ratio.is_finite() {
        width_ratio.clamp(0.10, 0.95)
    } else {
        0.618
    };
    let max_w = f64::from(aw);
    let max_h = f64::from(ah);

    let w1 = max_w * ratio;
    let h1 = w1 / GOLDEN_RATIO;
    let (mut w, mut h) = if h1 <= max_h {
        (w1, h1)
    } else {
        let h2 = max_h * ratio;
        let w2 = h2 * GOLDEN_RATIO;
        (w2, h2)
    };
    if w > max_w {
        w = max_w;
        h = (w / GOLDEN_RATIO).min(max_h);
    }

    let wi = (w.round() as i32).clamp(1, aw);
    let hi = (h.round() as i32).clamp(1, ah);
    let left = area.left + (aw - wi) / 2;
    let top = area.top + (ah - hi) / 2;
    Rect::new(left, top, left.saturating_add(wi), top.saturating_add(hi))
}

#[cfg(test)]
mod tests {
    use super::{compute_golden_center_rect, Rect, GOLDEN_RATIO};

    #[test]
    fn rect_helpers_use_non_negative_half_open_geometry() {
        let r = Rect::new(10, 20, 110, 220);
        assert_eq!(r.width(), 100);
        assert_eq!(r.height(), 200);
        assert!(r.contains(10, 20));
        assert!(r.contains(109, 219));
        assert!(!r.contains(110, 219));
        assert!(!r.contains(109, 220));
        assert_eq!(Rect::new(10, 20, 5, 10).width(), 0);
        assert_eq!(Rect::new(10, 20, 5, 10).height(), 0);
    }

    #[test]
    fn golden_center_rect_preserves_ratio_and_clamps_ultrawide() {
        // 整屏 2560x1600（含任务栏）：0.618 与 0.70 均在第一步（宽优先）内直接装下。
        let screen = Rect::new(0, 0, 2560, 1600);
        assert_eq!(compute_golden_center_rect(screen, 0.618), Rect::new(489, 311, 2071, 1289));
        assert_eq!(compute_golden_center_rect(screen, 0.70), Rect::new(384, 246, 2176, 1354));

        // 21:9 带鱼屏 3440x1440 @ 0.70：第一步高 1488 > 1440，切到第二步从高取 70% = 1008，宽 = 1631。
        let ultrawide = Rect::new(0, 0, 3440, 1440);
        let uw70 = compute_golden_center_rect(ultrawide, 0.70);
        assert_eq!(uw70.height(), 1008);
        assert_eq!(uw70.width(), 1631);
        let ratio = f64::from(uw70.width()) / f64::from(uw70.height());
        assert!((ratio - GOLDEN_RATIO).abs() < 0.01, "ratio={ratio}");
        assert!(uw70.left >= ultrawide.left && uw70.right <= ultrawide.right);
        assert!(uw70.top >= ultrawide.top && uw70.bottom <= ultrawide.bottom);

        // 同一块 21:9 屏 @ 0.618：第一步 w=2126, h=1314 <= 1440，直接采用第一步。
        let uw618 = compute_golden_center_rect(ultrawide, 0.618);
        assert_eq!(uw618.width(), 2126);
        assert_eq!(uw618.height(), 1314);

        // 副屏负坐标与非零 top：结果严格落在副屏内且居中。
        let secondary = Rect::new(-2560, 48, 0, 1648);
        let sr = compute_golden_center_rect(secondary, 0.70);
        assert_eq!(sr, Rect::new(-2176, 294, -384, 1402));

        // 空矩形安全原样返回。
        let empty = Rect::new(10, 20, 10, 20);
        assert_eq!(compute_golden_center_rect(empty, 0.618), empty);
    }
}
