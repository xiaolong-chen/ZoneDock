//! 左右双向停靠栈：纯声明式最终态布局（[`DockState::reconcile`]），不再使用 AppBar /
//! `SHAppBarMessage`，因此不会触发 `SPI_SETWORKAREA` 系统广播与推挤回弹。
//!
//! 所有状态变更只修改 `left_entries` / `right_entries` / `left_managed`，随后统一调用
//! [`DockState::reconcile`]：它实时读取显示器工作区，左栈从左向右、右栈从右向左贴边摆放，
//! 并把两栈之外的最大化窗口适配到中间剩余区。

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, IsWindow, IsWindowVisible, IsZoomed, ShowWindow, SW_MAXIMIZE,
};

use crate::config::Config;
use crate::layout::Rect;
use crate::win32::{
    get_normal_visible_rect, get_visible_rect, is_manageable_window, place_docked_window_visible,
    place_window_visible, shrink_window_to_min_width, snapshot_adaptive_windows_on_monitor,
    MonitorInfo,
};

/// 停靠栈所在屏幕边缘。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockSide {
    Left,
    Right,
}

/// 停靠栈存在期间检测到某停靠窗相对自身预期槽位偏移/变宽超过该容差，即视为用户主动移出停靠。
const DOCK_DISTURB_TOLERANCE_PX: i32 = 30;
/// 中间区窗口（原最大化窗口）被用户手动拖离/分屏超过该容差即放手，绝不抢回。
const LEFT_RELEASE_TOLERANCE_PX: i32 = 40;
/// 中间区窗口与目标 `left_rect` 的任一边偏差超过该值才重新摆放。
const LEFT_ALIGN_TOLERANCE_PX: i32 = 2;
/// 停靠栈清空时，非最大化来源的中间区窗口仍需贴近 `last_rect`（各边 <= 24px）才恢复为工作区矩形。
const LEFT_RESTORE_TOLERANCE_PX: i32 = 24;
/// 新接管窗口在跨进程 `SW_RESTORE` 后允许的 settle 重试次数：应用异步落位期间不因
/// 暂时偏离 `last_rect` 而被误判为用户拖离。
const INITIAL_SETTLE_ATTEMPTS: u8 = 3;

/// 取消停靠时的窗口尺寸恢复策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndockRestore {
    /// 不调整窗口位置/尺寸（用于关闭、最小化、拖入自由公式网格等）。
    None,
    /// 完整恢复到停靠前的原始矩形（位置与宽高，用于 `Ctrl+Alt+←/→` 快捷键）。
    FullOriginalRect,
    /// 保留用户刚松手的位置，仅恢复停靠前的原始宽高并钳制在工作区内（用于拖出停靠）。
    OriginalSizeAt(Rect),
}

/// 纯几何：拖出停靠时，以松手位置 `drop_rect` 的左上角为起点恢复 `original_rect` 的宽高，
/// 并确保结果完全落在 `work` 内（原始宽高超出工作区时压缩到工作区尺寸）。
/// 若 `original_rect` 宽高非正，则原样返回 `drop_rect`。
pub fn compute_drag_undock_restore_rect(drop_rect: Rect, original_rect: Rect, work: Rect) -> Rect {
    let orig_w = original_rect.width();
    let orig_h = original_rect.height();
    if orig_w <= 0 || orig_h <= 0 {
        return drop_rect;
    }
    let max_w = work.width().max(1);
    let max_h = work.height().max(1);
    let width = orig_w.min(max_w);
    let height = orig_h.min(max_h);
    let max_left = work.right.saturating_sub(width).max(work.left);
    let max_top = work.bottom.saturating_sub(height).max(work.top);
    let left = drop_rect.left.clamp(work.left, max_left);
    let top = drop_rect.top.clamp(work.top, max_top);
    Rect::new(left, top, left.saturating_add(width), top.saturating_add(height))
}

/// 纯几何：判断停靠窗口是否被“平移拖出”（相对预期槽位左/上偏移超过 `tolerance`），
/// 且宽度未发生明显改动（与预期宽度偏差 `<= tolerance`），以区分平移拖出与拖边框改宽。
pub fn is_moved_without_resize(
    current: Rect,
    expected_left: i32,
    expected_top: i32,
    expected_width: i32,
    tolerance: i32,
) -> bool {
    let tol = i64::from(tolerance.max(0));
    let moved = (i64::from(current.left) - i64::from(expected_left)).abs() > tol
        || (i64::from(current.top) - i64::from(expected_top)).abs() > tol;
    let width_unchanged = (i64::from(current.width()) - i64::from(expected_width)).abs() <= tol;
    moved && width_unchanged
}

#[derive(Debug, Clone, Copy)]
pub struct DockedWindow {
    pub hwnd: HWND,
    /// 停靠前可见矩形；取消停靠/退出时按需还原。
    pub original_rect: Rect,
    /// 当前实际可见宽度（从窗口读回，可能被应用最小宽度限制放大）。
    pub width_px: i32,
    pub top_px: i32,
    pub height_px: i32,
}

/// 停靠栈存在期间被接管的中间窗口（通常是原最大化窗口）。
#[derive(Debug, Clone, Copy)]
pub struct LeftManagedWindow {
    pub hwnd: HWND,
    /// 接管时是否为最大化窗口；停靠栈清空时据此重新最大化。
    pub was_maximized: bool,
    /// 最近一次由我们摆放（或接管时观测）的可见矩形，用于识别用户手动拖走/分屏。
    pub last_rect: Rect,
    /// 剩余 settle 重试次数；> 0 时无条件保留，0 表示已稳定或已耗尽，改按 `last_rect` 判断拖离。
    pub settle_retries_left: u8,
}

#[derive(Debug, Default)]
pub struct DockState {
    pub monitor_handle: Option<HMONITOR>,
    pub left_entries: Vec<DockedWindow>,
    pub right_entries: Vec<DockedWindow>,
    pub left_managed: Vec<LeftManagedWindow>,
}

/// 纯几何：左右停靠栈分别占用后剩余的中间工作区
/// `[work.left + left_reserved .. work.right - right_reserved]`。
/// 无停靠时等于完整 `work`；预留宽度为负按 0；过度预留时右边界钳制到左边界（零宽）。
pub fn compute_effective_work_area(work: Rect, left_reserved: i32, right_reserved: i32) -> Rect {
    let left = work.left.saturating_add(left_reserved.max(0));
    let right = work.right.saturating_sub(right_reserved.max(0)).max(left);
    Rect::new(left, work.top, right, work.bottom)
}

/// 纯几何：两个可见矩形四条边（left/top/right/bottom）的偏差是否都在 `tolerance` 内。
pub fn rect_edges_within(a: Rect, b: Rect, tolerance: i32) -> bool {
    let tolerance = i64::from(tolerance.max(0));
    let within = |x: i32, y: i32| (i64::from(x) - i64::from(y)).abs() <= tolerance;
    within(a.left, b.left)
        && within(a.top, b.top)
        && within(a.right, b.right)
        && within(a.bottom, b.bottom)
}

/// 纯状态机：根据一次摆放后读回的实际可见矩形更新接管窗口的 settle 状态。
///
/// - `Some(act)` 且四边与 `target` 偏差都在 `tolerance` 内：已对齐，记录 `act` 并清零重试；
/// - `Some(act)` 但仍未对齐：重试次数减一；仅在耗尽（归零）时记录 `act`，让后续拖离判定
///   以应用最终稳定下来的真实矩形为基准；
/// - `None`（读回失败）：仅安全递减重试次数，不改写 `last_rect`，0 时保持 0 不下溢。
pub fn update_managed_settle_state(
    last_rect: &mut Rect,
    settle_retries_left: &mut u8,
    target: Rect,
    actual: Option<Rect>,
    tolerance: i32,
) {
    match actual {
        Some(act) if rect_edges_within(act, target, tolerance) => {
            *last_rect = act;
            *settle_retries_left = 0;
        }
        Some(act) => {
            *settle_retries_left = (*settle_retries_left).saturating_sub(1);
            if *settle_retries_left == 0 {
                *last_rect = act;
            }
        }
        None => {
            *settle_retries_left = (*settle_retries_left).saturating_sub(1);
        }
    }
}

fn is_docked_window_alive(hwnd: HWND) -> bool {
    unsafe {
        IsWindow(Some(hwnd)).as_bool()
            && IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
            && !IsZoomed(hwnd).as_bool()
    }
}

/// 中间区被接管窗口的存活判定：存活、可见、未最小化（允许当前处于最大化）。
fn is_trackable_window(hwnd: HWND) -> bool {
    unsafe {
        IsWindow(Some(hwnd)).as_bool()
            && IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
    }
}

/// 从左往右紧贴排布：第一扇窗口贴 `left`，后续窗口依次向右，不含间隙。
/// 返回每扇窗口的 `(left, right)`。
pub fn compute_left_stack_slots(left: i32, widths: &[i32]) -> Vec<(i32, i32)> {
    let mut left = i64::from(left);
    let mut slots = Vec::with_capacity(widths.len());
    for &width in widths {
        let width = i64::from(width.max(0));
        let right = left.saturating_add(width);
        slots.push((left as i32, right as i32));
        left = right;
    }
    slots
}

/// 从右往左紧贴排布：第一扇窗口贴 `right`，后续窗口依次向左，不含间隙。
/// 返回每扇窗口的 `(left, right)`。
pub fn compute_right_stack_slots(right: i32, widths: &[i32]) -> Vec<(i32, i32)> {
    let mut right = i64::from(right);
    let mut slots = Vec::with_capacity(widths.len());
    for &width in widths {
        let width = i64::from(width.max(0));
        let left = right.saturating_sub(width);
        slots.push((left as i32, right as i32));
        right = left;
    }
    slots
}

/// 是否还能加入新宽度而不越过 `max_ratio` 上限。
/// 留一像素余量不是这里的目标：恰好等于上限（向下取整）是允许的。
pub fn can_add_width(
    current_total: i32,
    new_width: i32,
    monitor_width: i32,
    max_ratio: f64,
) -> bool {
    if monitor_width <= 0 || new_width <= 0 || !max_ratio.is_finite() || max_ratio <= 0.0 {
        return false;
    }
    let max_total = (f64::from(monitor_width) * max_ratio).floor();
    if !max_total.is_finite() || max_total <= 0.0 {
        return false;
    }
    let total = i64::from(current_total.max(0)) + i64::from(new_width);
    (total as f64) <= max_total
}

/// 纯几何：在 `max_ratio` 上限下，左右停靠栈合计还剩余多少可用宽度（像素）。
pub fn remaining_dock_width_budget(
    current_total: i32,
    monitor_width: i32,
    max_ratio: f64,
) -> i32 {
    if monitor_width <= 0 || !max_ratio.is_finite() || max_ratio <= 0.0 {
        return 0;
    }
    let max_total = (f64::from(monitor_width) * max_ratio).floor();
    if !max_total.is_finite() || max_total <= 0.0 {
        return 0;
    }
    let remaining = (max_total as i64).saturating_sub(i64::from(current_total.max(0)));
    remaining.clamp(0, i64::from(i32::MAX)) as i32
}

/// 纯几何：判断某停靠窗口是否已被用户手动拖离或调整宽度（超过 `tolerance`）。
/// Route A 没有 AppBar，不会有系统替我们挪动停靠窗，因此偏移超过容差即视为移出停靠栈。
pub fn is_slot_disturbed(
    current: Rect,
    expected_left: i32,
    expected_top: i32,
    expected_width: i32,
    tolerance: i32,
) -> bool {
    let tol = i64::from(tolerance.max(0));
    (i64::from(current.left) - i64::from(expected_left)).abs() > tol
        || (i64::from(current.top) - i64::from(expected_top)).abs() > tol
        || (i64::from(current.width()) - i64::from(expected_width)).abs() > tol
}

/// 拖出取消停靠判定（纯几何，方便单测）：
/// 相对于该窗口自身预期槽位的位移超过 `threshold`（左右或上下拖出）即取消停靠，
/// 避免多窗堆叠时拖出最外侧窗口被错误吸回。
pub fn should_undock_after_drag(
    drop_visible: Rect,
    expected_slot_left: i32,
    expected_slot_top: i32,
    threshold: i32,
) -> bool {
    let limit = i64::from(threshold.max(0));
    let dx = (i64::from(drop_visible.left) - i64::from(expected_slot_left)).abs();
    let dy = (i64::from(drop_visible.top) - i64::from(expected_slot_top)).abs();
    dx > limit || dy > limit
}

fn effective_undock_threshold(config: &Config) -> i32 {
    config.undock_drag_threshold_px.max(0)
}

fn sum_widths(entries: &[DockedWindow]) -> i32 {
    let total: i64 = entries
        .iter()
        .map(|entry| i64::from(entry.width_px.max(0)))
        .sum();
    total.clamp(0, i64::from(i32::MAX)) as i32
}

impl DockState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.left_entries.is_empty() && self.right_entries.is_empty()
    }

    pub fn side_of(&self, hwnd: HWND) -> Option<DockSide> {
        if self.left_entries.iter().any(|entry| entry.hwnd == hwnd) {
            Some(DockSide::Left)
        } else if self.right_entries.iter().any(|entry| entry.hwnd == hwnd) {
            Some(DockSide::Right)
        } else {
            None
        }
    }

    pub fn is_docked(&self, hwnd: HWND) -> bool {
        self.side_of(hwnd).is_some()
    }

    pub fn left_total_width(&self) -> i32 {
        sum_widths(&self.left_entries)
    }

    pub fn right_total_width(&self) -> i32 {
        sum_widths(&self.right_entries)
    }

    pub fn total_width(&self) -> i32 {
        self.left_total_width()
            .saturating_add(self.right_total_width())
    }

    /// 当前监视器上左栈的最右边界（左缘吸附触发带用）；无左栈时就是屏幕物理左边缘。
    pub fn left_stack_right_edge(&self, monitor: &MonitorInfo) -> i32 {
        if self.monitor_handle == Some(monitor.hmonitor) && !self.left_entries.is_empty() {
            monitor.rc_work.left.saturating_add(self.left_total_width())
        } else {
            monitor.rc_monitor.left
        }
    }

    /// 当前监视器上右栈的最左边界（右缘吸附触发带用）；无右栈时就是屏幕物理右边缘。
    pub fn right_stack_left_edge(&self, monitor: &MonitorInfo) -> i32 {
        if self.monitor_handle == Some(monitor.hmonitor) && !self.right_entries.is_empty() {
            monitor.rc_work.right.saturating_sub(self.right_total_width())
        } else {
            monitor.rc_monitor.right
        }
    }

    /// 查询任一停靠栈窗口记录的停靠前原始矩形（用于从停靠栈直接拖入自由公式网格时保留真实尺寸）。
    pub fn original_rect_of(&self, hwnd: HWND) -> Option<Rect> {
        self.left_entries
            .iter()
            .chain(self.right_entries.iter())
            .find(|entry| entry.hwnd == hwnd)
            .map(|entry| entry.original_rect)
    }

    /// 该显示器当前真正可用的中间区域：工作区减去左栈与右栈真实总宽。
    /// 自由公式网格用它切分，因此 `100/2 | 50/3 | ...` 自动只作用于中间剩余空间。
    pub fn effective_work_area(&self, monitor: &MonitorInfo) -> Rect {
        let (left_reserved, right_reserved) = if self.monitor_handle == Some(monitor.hmonitor) {
            (self.left_total_width(), self.right_total_width())
        } else {
            (0, 0)
        };
        compute_effective_work_area(monitor.rc_work, left_reserved, right_reserved)
    }

    /// 窗口被拖进中间自由公式网格时调用：先从 `left_managed` 摘除，避免下次 reconcile 把它抢回。
    pub fn detach_left_managed(&mut self, hwnd: HWND) {
        self.left_managed.retain(|managed| managed.hwnd != hwnd);
    }

    fn push_entry(&mut self, side: DockSide, entry: DockedWindow) {
        match side {
            DockSide::Left => self.left_entries.push(entry),
            DockSide::Right => self.right_entries.push(entry),
        }
    }

    fn insert_entry(&mut self, side: DockSide, index: usize, entry: DockedWindow) {
        let entries = match side {
            DockSide::Left => &mut self.left_entries,
            DockSide::Right => &mut self.right_entries,
        };
        entries.insert(index.min(entries.len()), entry);
    }

    fn take_entry(&mut self, hwnd: HWND) -> Option<(DockSide, usize, DockedWindow)> {
        if let Some(index) = self.left_entries.iter().position(|entry| entry.hwnd == hwnd) {
            return Some((DockSide::Left, index, self.left_entries.remove(index)));
        }
        if let Some(index) = self.right_entries.iter().position(|entry| entry.hwnd == hwnd) {
            return Some((DockSide::Right, index, self.right_entries.remove(index)));
        }
        None
    }

    fn rollback_dock_attempt(
        &mut self,
        hwnd: HWND,
        previous: Option<(DockSide, usize, DockedWindow)>,
        was_maximized: bool,
        original_rect: Rect,
        config: &Config,
    ) {
        if let Some((old_side, old_index, old_entry)) = previous {
            self.insert_entry(old_side, old_index, old_entry);
            let _ = self.reconcile(config);
        } else if was_maximized {
            unsafe {
                let _ = ShowWindow(hwnd, SW_MAXIMIZE);
            }
        } else {
            let _ = place_window_visible(hwnd, original_rect);
        }
    }

    /// 将窗口停靠到指定一侧。`shrink_to_min=false` 时保留当前可见宽度；若超过左右合计上限剩余宽度，
    /// 则自动压到上限剩余宽度贴边，避免闪一下后被拒绝。已在另一侧时先摘除旧条目、保留原始矩形，
    /// 失败则原样放回旧侧。只负责探测真实宽度并入列，最终位置与封顶高度由 [`Self::reconcile`] 统一落位。
    pub fn dock_window(
        &mut self,
        hwnd: HWND,
        side: DockSide,
        shrink_to_min: bool,
        config: &Config,
    ) -> Result<(), String> {
        if !is_manageable_window(hwnd) {
            return Err("目标不是可停靠的普通可见窗口".to_string());
        }
        let previous = match self.side_of(hwnd) {
            Some(current_side) if current_side == side => {
                // 已在目标侧：不重复记录原始矩形，按当前实际宽度重新贴边。
                return self.reconcile(config);
            }
            Some(_) => self.take_entry(hwnd),
            None => None,
        };

        let original_rect = match previous {
            Some((_, _, entry)) => entry.original_rect,
            None => match get_normal_visible_rect(hwnd) {
                Some(rect) => rect,
                None => return Err("无法读取窗口的可见矩形".to_string()),
            },
        };
        let was_maximized = previous.is_none() && unsafe { IsZoomed(hwnd).as_bool() };
        let Some(mut monitor) = MonitorInfo::from_window(hwnd) else {
            self.rollback_dock_attempt(hwnd, previous, was_maximized, original_rect, config);
            return Err("无法确定窗口所在显示器".to_string());
        };

        // 仅维护一个活动停靠区；跨显示器停靠新窗口时先释放旧栈并恢复旧窗工作区。
        if previous.is_none() && !self.is_empty() && self.monitor_handle != Some(monitor.hmonitor) {
            self.clear_all(true, config);
            monitor = MonitorInfo::from_window(hwnd).unwrap_or(monitor);
        }

        let ratio = config.effective_dock_ratio();
        let budget = remaining_dock_width_budget(
            self.total_width(),
            monitor.rc_monitor.width(),
            ratio,
        );
        if budget <= 0 {
            self.rollback_dock_attempt(hwnd, previous, was_maximized, original_rect, config);
            return Err(format!(
                "左右停靠总宽已达屏宽上限 {:.0}%，无法继续停靠",
                ratio * 100.0
            ));
        }

        let fill_height = config.dock_fill_height;
        let target_top = if fill_height {
            monitor.rc_work.top
        } else {
            original_rect.top
        };
        let target_height = if fill_height {
            monitor.rc_work.height()
        } else {
            original_rect.height()
        };

        let placed = if shrink_to_min {
            // 先用原高度探测窗口真实最小宽度；完整工作区高度随后由 reconcile 封顶应用。
            shrink_window_to_min_width(hwnd, original_rect.top, original_rect.height())
        } else {
            // 当前宽超过剩余合计上限时直接钳制到上限剩余宽度，不再闪一下被拒。
            let width = original_rect.width().min(budget);
            let target = Rect::new(
                original_rect.left,
                target_top,
                original_rect.left.saturating_add(width),
                target_top.saturating_add(target_height),
            );
            place_docked_window_visible(hwnd, target, monitor.rc_work, false)
        };
        let Some(placed) = placed else {
            self.rollback_dock_attempt(hwnd, previous, was_maximized, original_rect, config);
            return Err("无法调整窗口尺寸以停靠".to_string());
        };
        let new_width = placed.width();
        if new_width <= 0 {
            self.rollback_dock_attempt(hwnd, previous, was_maximized, original_rect, config);
            return Err("窗口的可见宽度为 0，无法停靠".to_string());
        }

        if !can_add_width(
            self.total_width(),
            new_width,
            monitor.rc_monitor.width(),
            ratio,
        ) {
            self.rollback_dock_attempt(hwnd, previous, was_maximized, original_rect, config);
            return Err(format!(
                "停靠后将超过左右合计屏宽上限 {:.0}%，已恢复窗口",
                ratio * 100.0
            ));
        }

        self.monitor_handle = Some(monitor.hmonitor);
        self.push_entry(
            side,
            DockedWindow {
                hwnd,
                original_rect,
                width_px: new_width,
                top_px: if fill_height {
                    monitor.rc_work.top
                } else {
                    placed.top
                },
                height_px: if fill_height {
                    monitor.rc_work.height()
                } else {
                    placed.height()
                },
            },
        );
        self.reconcile(config)
    }

    /// 取消停靠，按 `restore` 策略决定是否恢复窗口位置/尺寸，然后统一重排。
    pub fn undock_window(&mut self, hwnd: HWND, restore: UndockRestore, config: &Config) {
        let Some((_, _, entry)) = self.take_entry(hwnd) else {
            return;
        };
        match restore {
            UndockRestore::None => {}
            UndockRestore::FullOriginalRect => {
                let _ = place_window_visible(entry.hwnd, entry.original_rect);
            }
            UndockRestore::OriginalSizeAt(drop_rect) => {
                self.restore_original_size_at(entry, drop_rect);
            }
        }
        let _ = self.reconcile(config);
    }

    fn restore_original_size_at(&self, entry: DockedWindow, drop_rect: Rect) {
        let target = if let Some(monitor) = MonitorInfo::from_window(entry.hwnd)
            .or_else(|| self.monitor_handle.and_then(MonitorInfo::from_handle))
        {
            compute_drag_undock_restore_rect(drop_rect, entry.original_rect, monitor.rc_work)
        } else if entry.original_rect.width() > 0 && entry.original_rect.height() > 0 {
            Rect::new(
                drop_rect.left,
                drop_rect.top,
                drop_rect.left.saturating_add(entry.original_rect.width()),
                drop_rect.top.saturating_add(entry.original_rect.height()),
            )
        } else {
            drop_rect
        };
        let _ = place_window_visible(entry.hwnd, target);
    }

    pub fn on_window_closed_or_minimized(&mut self, hwnd: HWND, config: &Config) {
        if self.is_docked(hwnd) {
            self.undock_window(hwnd, UndockRestore::None, config);
            return;
        }
        let before = self.left_managed.len();
        self.left_managed.retain(|managed| managed.hwnd != hwnd);
        if self.left_managed.len() != before {
            let _ = self.reconcile(config);
        }
    }

    /// 兜底清理已销毁、隐藏（如微信小程序点 ◎ 关闭）、最小化或最大化的停靠窗口，
    /// 以及被用户手动拖走/改宽（超过 30px）的停靠窗口和失效的中间区接管窗口。
    /// 平移拖出（宽度未变）的窗口会在松手位置恢复停靠前宽高；拖边框改宽的窗口保留新尺寸。
    /// 只有确实移除了条目才调用 `reconcile`，健康稳态零写入。
    pub fn prune_disturbed_or_dead(&mut self, config: &Config) -> bool {
        let before_entries = self.left_entries.len() + self.right_entries.len();
        let monitor = self.monitor_handle.and_then(MonitorInfo::from_handle).or_else(|| {
            self.left_entries
                .first()
                .or_else(|| self.right_entries.first())
                .and_then(|entry| MonitorInfo::from_window(entry.hwnd))
        });

        let (left_slots, right_slots) = match monitor {
            Some(mon) => {
                let left_widths: Vec<i32> =
                    self.left_entries.iter().map(|entry| entry.width_px).collect();
                let right_widths: Vec<i32> =
                    self.right_entries.iter().map(|entry| entry.width_px).collect();
                (
                    compute_left_stack_slots(mon.rc_work.left, &left_widths),
                    compute_right_stack_slots(mon.rc_work.right, &right_widths),
                )
            }
            None => (Vec::new(), Vec::new()),
        };

        let mut moved_out: Vec<(DockedWindow, Rect)> = Vec::new();
        let prune_side = |entries: &[DockedWindow],
                          slots: &[(i32, i32)],
                          moved_out: &mut Vec<(DockedWindow, Rect)>| {
            let mut keep = Vec::with_capacity(entries.len());
            for (idx, entry) in entries.iter().copied().enumerate() {
                if !is_docked_window_alive(entry.hwnd) {
                    continue;
                }
                if let Some(&(expected_left, _)) = slots.get(idx) {
                    match get_visible_rect(entry.hwnd) {
                        Some(visible) => {
                            if is_slot_disturbed(
                                visible,
                                expected_left,
                                entry.top_px,
                                entry.width_px,
                                DOCK_DISTURB_TOLERANCE_PX,
                            ) {
                                if is_moved_without_resize(
                                    visible,
                                    expected_left,
                                    entry.top_px,
                                    entry.width_px,
                                    DOCK_DISTURB_TOLERANCE_PX,
                                ) {
                                    moved_out.push((entry, visible));
                                }
                                continue;
                            }
                        }
                        None => continue,
                    }
                }
                keep.push(entry);
            }
            keep
        };

        self.left_entries = prune_side(&self.left_entries, &left_slots, &mut moved_out);
        self.right_entries = prune_side(&self.right_entries, &right_slots, &mut moved_out);

        for (entry, drop_rect) in moved_out {
            self.restore_original_size_at(entry, drop_rect);
        }

        let docked: Vec<HWND> = self
            .left_entries
            .iter()
            .chain(self.right_entries.iter())
            .map(|entry| entry.hwnd)
            .collect();
        let before_left = self.left_managed.len();
        self.left_managed
            .retain(|managed| !docked.contains(&managed.hwnd) && is_trackable_window(managed.hwnd));
        let entries_removed = self.left_entries.len() + self.right_entries.len() != before_entries;
        if entries_removed || self.left_managed.len() != before_left {
            let _ = self.reconcile(config);
        }
        entries_removed
    }

    /// 供 `EVENT_SYSTEM_FOREGROUND` 与 400ms active-only watchdog 调用：任一停靠栈非空时，
    /// 若出现新的最大化/准全屏窗口（含被接管的中间区窗口再次最大化）、仍有未 settle 的
    /// 接管窗口或停靠栈有死/隐窗口，立即 reconcile。
    /// 返回是否触发了 reconcile。
    pub fn sync_left_maximized(&mut self, config: &Config) -> bool {
        if self.is_empty() {
            return false;
        }
        let entries_unhealthy = self
            .left_entries
            .iter()
            .chain(self.right_entries.iter())
            .any(|entry| !is_docked_window_alive(entry.hwnd));
        let has_unsettled = self
            .left_managed
            .iter()
            .any(|m| m.settle_retries_left > 0 && is_trackable_window(m.hwnd));
        let has_adaptive = self
            .monitor_handle
            .and_then(MonitorInfo::from_handle)
            .or_else(|| {
                self.left_entries
                    .first()
                    .or_else(|| self.right_entries.first())
                    .and_then(|entry| MonitorInfo::from_window(entry.hwnd))
            })
            .is_some_and(|monitor| {
                let mut exclude: Vec<HWND> = self
                    .left_entries
                    .iter()
                    .chain(self.right_entries.iter())
                    .map(|entry| entry.hwnd)
                    .collect();
                exclude.extend(self.left_managed.iter().map(|managed| managed.hwnd));
                !snapshot_adaptive_windows_on_monitor(
                    monitor.hmonitor,
                    monitor.rc_work,
                    &exclude,
                )
                .is_empty()
            });
        if entries_unhealthy || has_unsettled || has_adaptive {
            let _ = self.reconcile(config);
            true
        } else {
            false
        }
    }

    /// 拖放结束后：拖过阈值且已离开自身槽位则取消停靠并在松手处恢复停靠前宽高，否则吸回槽位。
    pub fn check_drag_undock(
        &mut self,
        hwnd: HWND,
        drop_visible_rect: Rect,
        config: &Config,
    ) {
        let Some(side) = self.side_of(hwnd) else {
            return;
        };
        let Some(monitor) = self
            .monitor_handle
            .and_then(MonitorInfo::from_handle)
            .or_else(|| MonitorInfo::from_window(hwnd))
        else {
            self.undock_window(hwnd, UndockRestore::OriginalSizeAt(drop_visible_rect), config);
            return;
        };
        let (expected_left, expected_top) = match side {
            DockSide::Left => {
                let widths: Vec<i32> = self
                    .left_entries
                    .iter()
                    .map(|entry| entry.width_px)
                    .collect();
                let slots = compute_left_stack_slots(monitor.rc_work.left, &widths);
                let Some(index) = self
                    .left_entries
                    .iter()
                    .position(|entry| entry.hwnd == hwnd)
                else {
                    self.undock_window(
                        hwnd,
                        UndockRestore::OriginalSizeAt(drop_visible_rect),
                        config,
                    );
                    return;
                };
                let Some(&(expected_left, _)) = slots.get(index) else {
                    self.undock_window(
                        hwnd,
                        UndockRestore::OriginalSizeAt(drop_visible_rect),
                        config,
                    );
                    return;
                };
                let entry = self.left_entries[index];
                (expected_left, entry.top_px)
            }
            DockSide::Right => {
                let widths: Vec<i32> = self
                    .right_entries
                    .iter()
                    .map(|entry| entry.width_px)
                    .collect();
                let slots = compute_right_stack_slots(monitor.rc_work.right, &widths);
                let Some(index) = self
                    .right_entries
                    .iter()
                    .position(|entry| entry.hwnd == hwnd)
                else {
                    self.undock_window(
                        hwnd,
                        UndockRestore::OriginalSizeAt(drop_visible_rect),
                        config,
                    );
                    return;
                };
                let Some(&(expected_left, _)) = slots.get(index) else {
                    self.undock_window(
                        hwnd,
                        UndockRestore::OriginalSizeAt(drop_visible_rect),
                        config,
                    );
                    return;
                };
                let entry = self.right_entries[index];
                (expected_left, entry.top_px)
            }
        };
        let threshold = effective_undock_threshold(config);
        if should_undock_after_drag(drop_visible_rect, expected_left, expected_top, threshold) {
            self.undock_window(hwnd, UndockRestore::OriginalSizeAt(drop_visible_rect), config);
        } else {
            let _ = self.reconcile(config);
        }
    }

    /// 立即清空所有条目并恢复中间区接管窗口。退出用 `restore_rects=false` 可避免拖慢关闭。
    pub fn clear_all(&mut self, restore_rects: bool, config: &Config) {
        let left_entries = std::mem::take(&mut self.left_entries);
        let right_entries = std::mem::take(&mut self.right_entries);
        if restore_rects {
            for entry in left_entries.into_iter().chain(right_entries) {
                let _ = place_window_visible(entry.hwnd, entry.original_rect);
            }
        } else {
            self.left_managed.clear();
        }
        let _ = self.reconcile(config);
    }

    /// 单一真理源：把当前状态声明式地渲染成最终布局。
    ///
    /// 1. 清理两栈中已销毁/隐藏/最小化/最大化的窗口；
    /// 2. 两栈为空：收尾 `left_managed`（原最大化窗口重新最大化；其余若仍在原位则恢复为工作区矩形），
    ///    清空 `monitor_handle` 并返回；
    /// 3. 两栈非空：实时读取显示器最新工作区，左栈从 `work.left` 从左向右、右栈从 `work.right`
    ///    从右向左紧贴摆放，再计算中间剩余区并适配 `left_managed`。其余浮动窗口 100% 不碰。
    pub fn reconcile(&mut self, config: &Config) -> Result<(), String> {
        // 1. 停靠栈只保留仍存活、可见、未最小化、未最大化的窗口。
        self.left_entries.retain(|entry| is_docked_window_alive(entry.hwnd));
        self.right_entries.retain(|entry| is_docked_window_alive(entry.hwnd));

        // 2. 两栈为空：恢复中间区接管窗口，并释放显示器句柄。
        if self.is_empty() {
            let managed_windows = std::mem::take(&mut self.left_managed);
            for managed in managed_windows {
                if !is_trackable_window(managed.hwnd) {
                    continue;
                }
                if managed.was_maximized {
                    unsafe {
                        let _ = ShowWindow(managed.hwnd, SW_MAXIMIZE);
                    }
                    continue;
                }
                let Some(visible) = get_visible_rect(managed.hwnd) else {
                    continue;
                };
                if !rect_edges_within(visible, managed.last_rect, LEFT_RESTORE_TOLERANCE_PX) {
                    continue;
                }
                let Some(monitor) = self
                    .monitor_handle
                    .and_then(MonitorInfo::from_handle)
                    .or_else(|| MonitorInfo::from_window(managed.hwnd))
                else {
                    continue;
                };
                let _ = place_window_visible(managed.hwnd, monitor.rc_work);
            }
            self.monitor_handle = None;
            return Ok(());
        }

        // 3. 实时获取最新工作区：外接显示器 / 分辨率 / DPI / 任务栏变化都在此动态适配。
        let monitor = self
            .monitor_handle
            .and_then(MonitorInfo::from_handle)
            .or_else(|| {
                self.left_entries
                    .first()
                    .or_else(|| self.right_entries.first())
                    .and_then(|entry| MonitorInfo::from_window(entry.hwnd))
            })
            .ok_or_else(|| "无法读取停靠显示器的信息".to_string())?;
        self.monitor_handle = Some(monitor.hmonitor);
        let work = monitor.rc_work;
        let fill_height = config.dock_fill_height;

        // 左栈从 work.left 起从左向右严格贴边：每扇窗只按自己读回的真实宽度推进游标。
        let mut cursor_left = i64::from(work.left);
        let mut index = 0_usize;
        while index < self.left_entries.len() {
            let entry = self.left_entries[index];
            if !is_docked_window_alive(entry.hwnd) {
                self.left_entries.remove(index);
                continue;
            }
            let stored_width = entry.width_px.max(0);
            let target_top = if fill_height { work.top } else { entry.top_px };
            let target_height = if fill_height {
                work.height().max(0)
            } else {
                entry.height_px.max(0)
            };
            let target_left = cursor_left.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            let target = Rect::new(
                target_left,
                target_top,
                target_left.saturating_add(stored_width),
                target_top.saturating_add(target_height),
            );
            let current = get_visible_rect(entry.hwnd);
            let keep_size = current
                .is_some_and(|rect| rect.width() == stored_width && rect.height() == target_height);
            match place_docked_window_visible(entry.hwnd, target, work, keep_size) {
                Some(actual) => {
                    let actual_width = actual.width().max(0);
                    self.left_entries[index].width_px = actual_width;
                    self.left_entries[index].top_px = actual.top;
                    self.left_entries[index].height_px = actual.height();
                    cursor_left = cursor_left.saturating_add(i64::from(actual_width));
                    index += 1;
                }
                None => {
                    self.left_entries.remove(index);
                }
            }
        }

        // 右栈从 work.right 起从右向左严格贴边：每扇窗只按自己读回的真实宽度扣减游标。
        let mut cursor_right = i64::from(work.right);
        let mut index = 0_usize;
        while index < self.right_entries.len() {
            let entry = self.right_entries[index];
            if !is_docked_window_alive(entry.hwnd) {
                self.right_entries.remove(index);
                continue;
            }
            let stored_width = entry.width_px.max(0);
            let target_top = if fill_height { work.top } else { entry.top_px };
            let target_height = if fill_height {
                work.height().max(0)
            } else {
                entry.height_px.max(0)
            };
            let target_left = (cursor_right - i64::from(stored_width))
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            let target = Rect::new(
                target_left,
                target_top,
                target_left.saturating_add(stored_width),
                target_top.saturating_add(target_height),
            );
            let current = get_visible_rect(entry.hwnd);
            let keep_size = current
                .is_some_and(|rect| rect.width() == stored_width && rect.height() == target_height);
            match place_docked_window_visible(entry.hwnd, target, work, keep_size) {
                Some(actual) => {
                    let actual_width = actual.width().max(0);
                    self.right_entries[index].width_px = actual_width;
                    self.right_entries[index].top_px = actual.top;
                    self.right_entries[index].height_px = actual.height();
                    cursor_right = cursor_right.saturating_sub(i64::from(actual_width));
                    index += 1;
                }
                None => {
                    self.right_entries.remove(index);
                }
            }
        }

        if self.is_empty() {
            // 全部摆放失败：走空栈收尾路径，恢复/释放 left_managed。
            return self.reconcile(config);
        }

        // 4. 中间剩余区 = 工作区 - 左栈真实总宽 - 右栈真实总宽；适配被接管的原最大化窗口。
        let middle_rect = compute_effective_work_area(
            work,
            self.left_total_width(),
            self.right_total_width(),
        );
        self.adapt_left_windows(&monitor, middle_rect);
        Ok(())
    }

    /// 仅适配 `left_managed` 中的窗口；其余未停靠、未最大化的浮动窗口一律不碰。
    fn adapt_left_windows(&mut self, monitor: &MonitorInfo, left_rect: Rect) {
        let docked: Vec<HWND> = self
            .left_entries
            .iter()
            .chain(self.right_entries.iter())
            .map(|entry| entry.hwnd)
            .collect();

        // 清理已销毁/隐藏/最小化/已入停靠栈的窗口；仍在 settle 期的窗口无条件保留，
        // 其余用户手动拖走或分屏（任意一边 > 40px）则放手。
        self.left_managed.retain(|managed| {
            if docked.contains(&managed.hwnd) || !is_trackable_window(managed.hwnd) {
                return false;
            }
            if managed.settle_retries_left > 0 {
                return true;
            }
            if unsafe { IsZoomed(managed.hwnd).as_bool() } {
                return true;
            }
            match get_visible_rect(managed.hwnd) {
                Some(visible) => {
                    rect_edges_within(visible, managed.last_rect, LEFT_RELEASE_TOLERANCE_PX)
                }
                None => false,
            }
        });

        // 把新出现的最大化/准全屏窗口加入 left_managed（已停靠或已接管的不重复加入）。
        let mut exclude = docked;
        exclude.extend(self.left_managed.iter().map(|managed| managed.hwnd));
        for (hwnd, was_maximized) in
            snapshot_adaptive_windows_on_monitor(monitor.hmonitor, monitor.rc_work, &exclude)
        {
            let last_rect = get_visible_rect(hwnd).unwrap_or(left_rect);
            self.left_managed.push(LeftManagedWindow {
                hwnd,
                was_maximized,
                last_rect,
                settle_retries_left: INITIAL_SETTLE_ATTEMPTS,
            });
        }

        // 声明式最终态：仍最大化（先还原）或与 middle_rect 任一边偏差 > 2px 的，统一摆到
        // middle_rect，并用读回的实际矩形推进 settle 状态机；已对齐的立即清零重试。
        for managed in &mut self.left_managed {
            let zoomed = unsafe { IsZoomed(managed.hwnd).as_bool() };
            let Some(current) = get_visible_rect(managed.hwnd) else {
                continue;
            };
            if zoomed || !rect_edges_within(current, left_rect, LEFT_ALIGN_TOLERANCE_PX) {
                let actual = place_window_visible(managed.hwnd, left_rect);
                update_managed_settle_state(
                    &mut managed.last_rect,
                    &mut managed.settle_retries_left,
                    left_rect,
                    actual,
                    LEFT_ALIGN_TOLERANCE_PX,
                );
            } else {
                managed.last_rect = current;
                managed.settle_retries_left = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        can_add_width, compute_effective_work_area, compute_left_stack_slots,
        compute_right_stack_slots, rect_edges_within, should_undock_after_drag, DockSide, DockState,
        DockedWindow, update_managed_settle_state,
    };
    use crate::layout::Rect;
    use crate::win32::MonitorInfo;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::HMONITOR;

    fn test_hwnd(addr: usize) -> HWND {
        HWND(addr as *mut core::ffi::c_void)
    }

    fn docked(hwnd: HWND, width_px: i32) -> DockedWindow {
        DockedWindow {
            hwnd,
            original_rect: Rect::default(),
            width_px,
            top_px: 0,
            height_px: 1040,
        }
    }

    #[test]
    fn left_stack_slots_are_flush_and_left_to_right() {
        assert_eq!(
            compute_left_stack_slots(0, &[200, 300, 450]),
            vec![(0, 200), (200, 500), (500, 950)]
        );
        assert_eq!(compute_left_stack_slots(1000, &[]), Vec::<(i32, i32)>::new());
        assert_eq!(compute_left_stack_slots(-100, &[10]), vec![(-100, -90)]);
        assert_eq!(compute_left_stack_slots(100, &[0, 100]), vec![(100, 100), (100, 200)]);
    }

    #[test]
    fn right_stack_slots_are_flush_and_right_to_left() {
        assert_eq!(
            compute_right_stack_slots(1920, &[200, 300, 450]),
            vec![(1720, 1920), (1420, 1720), (970, 1420)]
        );
        assert_eq!(compute_right_stack_slots(1000, &[]), Vec::<(i32, i32)>::new());
        assert_eq!(compute_right_stack_slots(-100, &[10]), vec![(-110, -100)]);
        assert_eq!(compute_right_stack_slots(100, &[0, 100]), vec![(100, 100), (0, 100)]);
    }

    #[test]
    fn left_and_right_stack_slots_are_mirror_images() {
        let left_edge = 0;
        let right_edge = 1920;
        let widths = [200, 300, 450];
        let left = compute_left_stack_slots(left_edge, &widths);
        let right = compute_right_stack_slots(right_edge, &widths);
        assert_eq!(left.len(), right.len());
        for (left_slot, right_slot) in left.iter().zip(right.iter()) {
            // 以屏幕中线镜像：左槽 [l, r] 对应右槽 [W-r, W-l]。
            assert_eq!(right_slot.0, right_edge - left_slot.1);
            assert_eq!(right_slot.1, right_edge - left_slot.0);
        }
        // 副屏负坐标同样保持镜像与无缝贴合。
        let left_neg = compute_left_stack_slots(-1920, &widths);
        let right_neg = compute_right_stack_slots(0, &widths);
        let mirror = -1920 + 0;
        for (left_slot, right_slot) in left_neg.iter().zip(right_neg.iter()) {
            assert_eq!(right_slot.0, mirror - left_slot.1);
            assert_eq!(right_slot.1, mirror - left_slot.0);
        }
    }

    #[test]
    fn cap_helper_accepts_exact_limit_and_rejects_overshoot() {
        assert!(can_add_width(0, 700, 1000, 0.70));
        assert!(can_add_width(600, 100, 1000, 0.70));
        assert!(!can_add_width(601, 100, 1000, 0.70));
        assert!(can_add_width(450, 50, 1000, 0.50));
        assert!(!can_add_width(451, 50, 1000, 0.50));
        assert!(!can_add_width(0, 0, 1000, 0.70));
        assert!(!can_add_width(0, -10, 1000, 0.70));
        assert!(!can_add_width(0, 100, 0, 0.70));
        assert!(!can_add_width(0, 100, 1000, f64::NAN));
        assert!(!can_add_width(0, 100, 1000, -0.1));
    }

    #[test]
    fn combined_cap_budget_counts_left_and_right_entries_together() {
        let mut dock = DockState::new();
        dock.left_entries.push(docked(test_hwnd(1), 300));
        dock.right_entries.push(docked(test_hwnd(2), 200));
        assert_eq!(dock.left_total_width(), 300);
        assert_eq!(dock.right_total_width(), 200);
        assert_eq!(dock.total_width(), 500);

        // 1000px 屏宽 @ 70% => 合计上限 700px，已占 500px，仅剩 200px。
        let budget = super::remaining_dock_width_budget(dock.total_width(), 1000, 0.70);
        assert_eq!(budget, 200);
        assert!(can_add_width(dock.total_width(), 200, 1000, 0.70));
        assert!(!can_add_width(dock.total_width(), 201, 1000, 0.70));
        // 右侧再加 200px 后达到上限，两侧合计恰好 700px。
        dock.right_entries.push(docked(test_hwnd(3), 200));
        assert_eq!(dock.total_width(), 700);
        assert_eq!(super::remaining_dock_width_budget(dock.total_width(), 1000, 0.70), 0);
        // 左侧继续加入时同样受合计上限约束。
        assert!(!can_add_width(dock.total_width(), 1, 1000, 0.70));
    }

    #[test]
    fn total_width_saturates_and_ignores_negative_widths() {
        let mut dock = DockState::new();
        dock.left_entries.push(docked(test_hwnd(1), i32::MAX));
        dock.right_entries.push(docked(test_hwnd(2), i32::MAX));
        assert_eq!(dock.left_total_width(), i32::MAX);
        assert_eq!(dock.right_total_width(), i32::MAX);
        assert_eq!(dock.total_width(), i32::MAX);
        assert_eq!(
            super::remaining_dock_width_budget(dock.total_width(), 1000, 0.70),
            0
        );

        let mut negative = DockState::new();
        negative.left_entries.push(docked(test_hwnd(3), -50));
        negative.right_entries.push(docked(test_hwnd(4), 120));
        assert_eq!(negative.left_total_width(), 0);
        assert_eq!(negative.total_width(), 120);
    }

    #[test]
    fn side_of_and_original_rect_search_both_stacks() {
        let mut dock = DockState::new();
        let left = test_hwnd(1);
        let right = test_hwnd(2);
        let floating = test_hwnd(3);
        let left_rect = Rect::new(10, 20, 310, 800);
        dock.left_entries.push(DockedWindow {
            hwnd: left,
            original_rect: left_rect,
            width_px: 300,
            top_px: 0,
            height_px: 1040,
        });
        dock.right_entries.push(docked(right, 200));

        assert!(!dock.is_empty());
        assert_eq!(dock.side_of(left), Some(DockSide::Left));
        assert_eq!(dock.side_of(right), Some(DockSide::Right));
        assert_eq!(dock.side_of(floating), None);
        assert!(dock.is_docked(left));
        assert!(dock.is_docked(right));
        assert!(!dock.is_docked(floating));
        assert_eq!(dock.original_rect_of(left), Some(left_rect));
        assert_eq!(dock.original_rect_of(right), Some(Rect::default()));
        assert_eq!(dock.original_rect_of(floating), None);
    }

    #[test]
    fn drag_undock_respects_left_stack_slot_distance() {
        // 左栈 [0..200], [200..500], [500..950]：第三扇窗的预期槽位从 500 起。
        let slots = compute_left_stack_slots(0, &[200, 300, 450]);
        let expected_left = slots[2].0;
        let drop = |left: i32, top: i32| Rect::new(left, top, left + 450, top + 1040);
        assert_eq!(expected_left, 500);
        // 轻微误碰（<= 80px）吸附回原槽位。
        assert!(!should_undock_after_drag(drop(580, 0), expected_left, 0, 80));
        assert!(!should_undock_after_drag(drop(500, 80), expected_left, 0, 80));
        // 向右或上下拖出超过 80px 必须立刻出列。
        assert!(should_undock_after_drag(drop(581, 0), expected_left, 0, 80));
        assert!(should_undock_after_drag(drop(900, 0), expected_left, 0, 80));
        assert!(should_undock_after_drag(drop(500, 81), expected_left, 0, 80));
        // 第一扇窗的预期槽位是 work.left（0），拖到右侧同样出列。
        let first_expected = slots[0].0;
        assert_eq!(first_expected, 0);
        assert!(should_undock_after_drag(drop(200, 0), first_expected, 0, 80));

        let default_cfg = crate::config::Config::default();
        let threshold = super::effective_undock_threshold(&default_cfg);
        assert_eq!(threshold, 80);
        assert!(!should_undock_after_drag(
            drop(expected_left + 40, 0),
            expected_left,
            0,
            threshold
        ));
        assert!(should_undock_after_drag(
            drop(expected_left + 81, 0),
            expected_left,
            0,
            threshold
        ));
    }

    #[test]
    fn remaining_dock_budget_clamps_wide_windows_to_cap() {
        // 空栈：2560 @ 70% => 上限 1792；宽窗钳制到 1792，窄窗保持原宽。
        let empty = super::remaining_dock_width_budget(0, 2560, 0.70);
        assert_eq!(empty, 1792);
        assert_eq!(2560_i32.min(empty), 1792);
        assert_eq!(800_i32.min(empty), 800);

        // 已有 469px 停靠窗：剩余可用宽度 1323px，两者之和恰好等于 1792px。
        let partial = super::remaining_dock_width_budget(469, 2560, 0.70);
        assert_eq!(partial, 1323);
        assert_eq!(1600_i32.min(partial), 1323);
        assert!(can_add_width(469, 1323, 2560, 0.70));

        // 已满或超限：剩余宽度为 0，直接拒绝不再触发窗口闪烁。
        assert_eq!(super::remaining_dock_width_budget(1792, 2560, 0.70), 0);
        assert_eq!(super::remaining_dock_width_budget(2000, 2560, 0.70), 0);

        // 非法参数：返回 0。
        assert_eq!(super::remaining_dock_width_budget(0, 0, 0.70), 0);
        assert_eq!(super::remaining_dock_width_budget(0, 2560, f64::NAN), 0);
        assert_eq!(super::remaining_dock_width_budget(0, 2560, -0.2), 0);
    }

    #[test]
    fn new_state_is_empty_and_release_is_idempotent() {
        let mut dock = DockState::new();
        assert!(dock.is_empty());
        assert!(dock.left_entries.is_empty());
        assert!(dock.right_entries.is_empty());
        assert!(dock.left_managed.is_empty());
        assert_eq!(dock.total_width(), 0);
        assert_eq!(dock.side_of(test_hwnd(1)), None);
        let config = crate::config::Config::default();
        dock.clear_all(false, &config);
        dock.clear_all(true, &config);
        assert!(dock.is_empty());
        assert!(dock.left_entries.is_empty());
        assert!(dock.right_entries.is_empty());
        assert!(dock.left_managed.is_empty());
        assert!(dock.monitor_handle.is_none());
        assert!(dock.reconcile(&config).is_ok());
        dock.detach_left_managed(HWND(std::ptr::null_mut()));
        assert!(dock.left_managed.is_empty());
    }

    #[test]
    fn effective_work_area_equals_full_work_without_dock() {
        let work = Rect::new(0, 0, 1920, 1040);
        assert_eq!(compute_effective_work_area(work, 0, 0), work);
        // 负预留按 0 处理；多显示器负坐标 / 顶部任务栏的完整 work 原样返回。
        assert_eq!(compute_effective_work_area(work, -500, -500), work);
        let secondary = Rect::new(-2560, 48, 0, 2128);
        assert_eq!(compute_effective_work_area(secondary, 0, 0), secondary);
    }

    #[test]
    fn effective_work_area_subtracts_dual_dock_widths_and_clamps_to_zero() {
        let work = Rect::new(0, 0, 1920, 1040);
        // 仅右侧停靠：只收缩右边界，top/bottom/left 不变。
        assert_eq!(compute_effective_work_area(work, 0, 320), Rect::new(0, 0, 1600, 1040));
        assert_eq!(compute_effective_work_area(work, 0, 600), Rect::new(0, 0, 1320, 1040));
        // 仅左侧停靠：只收缩左边界。
        assert_eq!(compute_effective_work_area(work, 320, 0), Rect::new(320, 0, 1920, 1040));
        // 左右同时停靠：中间剩余区从左侧预留之后到右侧预留之前。
        assert_eq!(compute_effective_work_area(work, 320, 400), Rect::new(320, 0, 1520, 1040));
        // 恰好扣完 / 异常超大：宽度 clamped 到 0，绝不出现负宽或右边界越过左边界。
        assert_eq!(compute_effective_work_area(work, 0, 1920), Rect::new(0, 0, 0, 1040));
        assert_eq!(compute_effective_work_area(work, 0, 5000), Rect::new(0, 0, 0, 1040));
        assert_eq!(compute_effective_work_area(work, 0, i32::MAX), Rect::new(0, 0, 0, 1040));
        assert_eq!(compute_effective_work_area(work, 1000, 1000), Rect::new(1000, 0, 1000, 1040));
        assert_eq!(compute_effective_work_area(work, 1500, 1000), Rect::new(1500, 0, 1500, 1040));
        // 150% 的 2560x1528 工作区：左 300 + 右 469，中间余 1791。
        let work_150 = Rect::new(0, 0, 2560, 1528);
        assert_eq!(
            compute_effective_work_area(work_150, 300, 469),
            Rect::new(300, 0, 2091, 1528)
        );
        // 副屏负坐标：左右边界分别内移。
        let secondary = Rect::new(-2560, 48, 0, 2128);
        assert_eq!(
            compute_effective_work_area(secondary, 300, 400),
            Rect::new(-2260, 48, -400, 2128)
        );
    }

    #[test]
    fn effective_work_area_and_stack_edges_reserve_matching_monitor_widths() {
        let hmonitor = HMONITOR(std::ptr::null_mut());
        let monitor = MonitorInfo {
            hmonitor,
            rc_monitor: Rect::new(0, 0, 1920, 1080),
            rc_work: Rect::new(0, 0, 1920, 1040),
            dpi: 96,
        };
        let mut dock = DockState::new();
        assert_eq!(dock.effective_work_area(&monitor), monitor.rc_work);
        assert_eq!(dock.left_stack_right_edge(&monitor), monitor.rc_monitor.left);
        assert_eq!(dock.right_stack_left_edge(&monitor), monitor.rc_monitor.right);
        dock.monitor_handle = Some(hmonitor);
        dock.left_entries.push(docked(test_hwnd(1), 320));
        dock.right_entries.push(docked(test_hwnd(2), 200));
        assert_eq!(dock.effective_work_area(&monitor), Rect::new(320, 0, 1720, 1040));
        assert_eq!(dock.left_stack_right_edge(&monitor), 320);
        assert_eq!(dock.right_stack_left_edge(&monitor), 1720);
        // 停靠栈在别的显示器上：当前显示器不扣减任何宽度。
        let other = MonitorInfo {
            hmonitor: HMONITOR(1 as *mut core::ffi::c_void),
            ..monitor
        };
        assert_eq!(dock.effective_work_area(&other), other.rc_work);
        assert_eq!(dock.left_stack_right_edge(&other), other.rc_monitor.left);
        assert_eq!(dock.right_stack_left_edge(&other), other.rc_monitor.right);
    }

    #[test]
    fn left_managed_window_is_released_only_after_moving_beyond_tolerance() {
        let placed = Rect::new(0, 0, 1520, 1040);
        // 各边在 40px 内：仍归 left_managed 管理。
        assert!(rect_edges_within(Rect::new(40, 0, 1560, 1040), placed, 40));
        assert!(rect_edges_within(Rect::new(0, 40, 1520, 1080), placed, 40));
        assert!(rect_edges_within(Rect::new(-40, -40, 1480, 1000), placed, 40));
        // 任意一边超过 40px：放手，绝不抢回。
        assert!(!rect_edges_within(Rect::new(41, 0, 1561, 1040), placed, 40));
        assert!(!rect_edges_within(Rect::new(0, -41, 1520, 999), placed, 40));
        assert!(!rect_edges_within(Rect::new(-1200, 0, 320, 1040), placed, 40));
        // 对齐判定：与 left_rect 任一边偏差 > 2px 才重新摆放。
        assert!(rect_edges_within(Rect::new(1, -2, 1521, 1039), placed, 2));
        assert!(!rect_edges_within(Rect::new(3, 0, 1523, 1040), placed, 2));
        assert!(!rect_edges_within(Rect::new(0, 0, 1520, 1037), placed, 2));
        // 停靠栈清空时的恢复容差是 24px。
        assert!(rect_edges_within(Rect::new(24, 24, 1544, 1064), placed, 24));
        assert!(!rect_edges_within(Rect::new(25, 0, 1545, 1040), placed, 24));
    }

    #[test]
    fn slot_disturbance_detects_drag_and_resize_immediately() {
        // 正常稳态或 1-2px DPI 取整误差不算扰动。
        assert!(!super::is_slot_disturbed(Rect::new(1622, 0, 2091, 1528), 1622, 0, 469, 30));
        assert!(!super::is_slot_disturbed(Rect::new(1624, 1, 2092, 1528), 1622, 0, 469, 30));
        // 中间小程序被拖开 > 30px 或被手动拉宽 > 30px 立即判为移出右栈。
        assert!(super::is_slot_disturbed(Rect::new(1500, 120, 1969, 1528), 1622, 0, 469, 30));
        assert!(super::is_slot_disturbed(Rect::new(1622, 45, 2091, 1573), 1622, 0, 469, 30));
        assert!(super::is_slot_disturbed(Rect::new(1622, 0, 2140, 1528), 1622, 0, 469, 30));
        // 左栈第二扇窗预期从 200 开始：向右拖开或拉宽同样判为扰动。
        assert!(!super::is_slot_disturbed(Rect::new(200, 0, 500, 1040), 200, 0, 300, 30));
        assert!(super::is_slot_disturbed(Rect::new(240, 0, 540, 1040), 200, 0, 300, 30));
        assert!(super::is_slot_disturbed(Rect::new(200, 0, 540, 1040), 200, 0, 300, 30));
    }

    #[test]
    fn drag_undock_restore_rect_keeps_drop_origin_and_clamps_to_work() {
        let work = Rect::new(0, 0, 2560, 1528);
        let orig = Rect::new(100, 80, 900, 1080); // 800x1000
        // 普通落点：保留松手左上角，恢复停靠前宽高。
        let drop = Rect::new(600, 200, 1069, 1728);
        assert_eq!(
            super::compute_drag_undock_restore_rect(drop, orig, work),
            Rect::new(600, 200, 1400, 1200)
        );
        // 靠右下越界：宽高不变，左上角向内钳制贴边。
        let near_edge = Rect::new(2100, 900, 2569, 2428);
        assert_eq!(
            super::compute_drag_undock_restore_rect(near_edge, orig, work),
            Rect::new(1760, 528, 2560, 1528)
        );
        // 原始尺寸大于当前工作区：压缩到工作区大小并贴 work 左上。
        let huge = Rect::new(0, 0, 3000, 2000);
        assert_eq!(
            super::compute_drag_undock_restore_rect(Rect::new(300, 100, 769, 1628), huge, work),
            Rect::new(0, 0, 2560, 1528)
        );
        // 副屏负坐标：正常钳制。
        let secondary = Rect::new(-1920, 40, 0, 1080);
        assert_eq!(
            super::compute_drag_undock_restore_rect(Rect::new(-1500, 10, -1031, 1050), orig, secondary),
            Rect::new(-1500, 40, -700, 1040)
        );
        // 原始矩形宽高非正：回退到落点矩形。
        assert_eq!(
            super::compute_drag_undock_restore_rect(drop, Rect::new(0, 0, 0, 100), work),
            drop
        );
    }

    #[test]
    fn moved_without_resize_distinguishes_drag_from_edge_resize() {
        // 仅平移拖出：宽度不变 => true（恢复停靠前宽高）。
        assert!(super::is_moved_without_resize(Rect::new(1200, 120, 1669, 1648), 1622, 0, 469, 30));
        assert!(super::is_moved_without_resize(Rect::new(1622, 45, 2091, 1573), 1622, 0, 469, 30));
        // 仅拖边框改宽：位置没动且宽度变化超过容差 => false（保留新宽度）。
        assert!(!super::is_moved_without_resize(Rect::new(1622, 0, 2140, 1528), 1622, 0, 469, 30));
        // 拖左边框拉宽：left 与 width 同时变化超过容差 => false（保留用户拉出的尺寸）。
        assert!(!super::is_moved_without_resize(Rect::new(1500, 0, 2091, 1528), 1622, 0, 469, 30));
        // 未超出容差的稳态：false。
        assert!(!super::is_moved_without_resize(Rect::new(1624, 2, 2093, 1530), 1622, 0, 469, 30));
    }

    #[test]
    fn managed_settle_state_clears_on_align_and_exhausts_retries_on_mismatch() {
        let target = Rect::new(300, 0, 2091, 1528);
        let tolerance = super::LEFT_ALIGN_TOLERANCE_PX;
        let initial = Rect::new(0, 0, 1791, 1528);

        // 1. 立即对齐（四边偏差都在 2px 容差内）：记录实际矩形并清零重试计数。
        let mut last = initial;
        let mut retries = super::INITIAL_SETTLE_ATTEMPTS;
        assert_eq!(retries, 3);
        let aligned = Rect::new(301, -1, 2090, 1527);
        update_managed_settle_state(&mut last, &mut retries, target, Some(aligned), tolerance);
        assert_eq!(retries, 0);
        assert_eq!(last, aligned);

        // 2. 连续不匹配：3 -> 2 -> 1 -> 0；前两次保留旧 last_rect，耗尽时记录最后一次实际矩形。
        let mut last = initial;
        let mut retries = super::INITIAL_SETTLE_ATTEMPTS;
        let stuck = Rect::new(300, 0, 2091, 800);
        let slightly_off = Rect::new(300, 0, 2091, 1500);
        update_managed_settle_state(&mut last, &mut retries, target, Some(stuck), tolerance);
        assert_eq!(retries, 2);
        assert_eq!(last, initial);
        update_managed_settle_state(
            &mut last,
            &mut retries,
            target,
            Some(slightly_off),
            tolerance,
        );
        assert_eq!(retries, 1);
        assert_eq!(last, initial);
        update_managed_settle_state(&mut last, &mut retries, target, Some(stuck), tolerance);
        assert_eq!(retries, 0);
        assert_eq!(last, stuck);

        // 3. None（读回失败）安全递减且不下溢；耗尽后保持 0，last_rect 不被改写。
        let untouched = Rect::new(10, 20, 800, 600);
        let mut last = untouched;
        let mut retries = 2_u8;
        update_managed_settle_state(&mut last, &mut retries, target, None, tolerance);
        assert_eq!(retries, 1);
        assert_eq!(last, untouched);
        update_managed_settle_state(&mut last, &mut retries, target, None, tolerance);
        assert_eq!(retries, 0);
        assert_eq!(last, untouched);
        update_managed_settle_state(&mut last, &mut retries, target, None, tolerance);
        assert_eq!(retries, 0);
        assert_eq!(last, untouched);
    }
}
