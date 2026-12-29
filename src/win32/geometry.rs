//! 显示器、可见边框、窗口放置与 DPI 感知几何。

use std::mem::size_of;
use std::ptr::null_mut;

use windows::core::BOOL;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcessToken,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetCursorPos, GetWindowLongPtrW, GetWindowPlacement,
    GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed,
    SendMessageTimeoutW, SetWindowPos, ShowWindow, SystemParametersInfoW, GWL_EXSTYLE,
    WINDOWPLACEMENT, SMTO_ABORTIFHUNG,
    SPI_GETWINARRANGING, SPI_SETWINARRANGING, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    SW_RESTORE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_NCHITTEST, WS_EX_TOOLWINDOW,
};

use crate::layout::Rect;

/// 可选的原生贴靠抑制器：仅临时修改当前会话的系统内存状态，绝不写注册表。
pub struct SnapSuppressor {
    original_enabled: Option<bool>,
    active: bool,
}

impl SnapSuppressor {
    pub fn new() -> Self {
        Self {
            original_enabled: None,
            active: false,
        }
    }

    pub fn sync(&mut self, suppress: bool) {
        if suppress && !self.active {
            let mut cur: i32 = 0;
            let ok = unsafe {
                SystemParametersInfoW(
                    SPI_GETWINARRANGING,
                    0,
                    Some(&mut cur as *mut i32 as *mut core::ffi::c_void),
                    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                )
            }
            .is_ok();
            let original = ok && cur != 0;
            self.original_enabled = Some(original);
            if original {
                let _ = unsafe {
                    SystemParametersInfoW(
                        SPI_SETWINARRANGING,
                        0,
                        Some(null_mut()),
                        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                    )
                };
            }
            self.active = true;
        } else if !suppress && self.active {
            self.restore();
        }
    }

    pub fn restore(&mut self) {
        if self.active {
            if self.original_enabled == Some(true) {
                let _ = unsafe {
                    SystemParametersInfoW(
                        SPI_SETWINARRANGING,
                        0,
                        Some(1usize as *mut core::ffi::c_void),
                        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                    )
                };
            }
            self.active = false;
            self.original_enabled = None;
        }
    }
}

impl Default for SnapSuppressor {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SnapSuppressor {
    fn drop(&mut self) {
        self.restore();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MonitorInfo {
    pub hmonitor: HMONITOR,
    pub rc_monitor: Rect,
    pub rc_work: Rect,
    pub dpi: i32,
}

impl MonitorInfo {
    pub fn from_window(hwnd: HWND) -> Option<Self> {
        if hwnd.0.is_null() {
            return None;
        }
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        Self::from_handle(monitor)
    }

    pub fn from_point(point: POINT) -> Option<Self> {
        let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
        Self::from_handle(monitor)
    }

    pub fn from_handle(monitor: HMONITOR) -> Option<Self> {
        if monitor.0.is_null() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT::default(),
            rcWork: RECT::default(),
            dwFlags: 0,
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return None;
        }
        let mut dpi_x = 96_u32;
        let mut dpi_y = 96_u32;
        let dpi = if unsafe {
            GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
        }
        .is_ok()
            && dpi_x > 0
        {
            dpi_x as i32
        } else {
            96
        };
        Some(Self {
            hmonitor: monitor,
            rc_monitor: rect_from_win(info.rcMonitor),
            rc_work: rect_from_win(info.rcWork),
            dpi,
        })
    }
}

pub fn cursor_position() -> Option<POINT> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.ok()?;
    Some(point)
}

/// 查询当前进程是否以管理员权限（Elevated Token）运行。
pub fn is_process_elevated() -> bool {
    unsafe {
        let mut token = windows::Win32::Foundation::HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0_u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut core::ffi::c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

pub fn rect_from_win(rect: RECT) -> Rect {
    Rect::new(rect.left, rect.top, rect.right, rect.bottom)
}

/// 优先 DWM 扩展边框（不含不可见投影/缩放边），失败时退回 `GetWindowRect`。
pub fn get_visible_rect(hwnd: HWND) -> Option<Rect> {
    if hwnd.0.is_null() {
        return None;
    }
    let mut rect = RECT::default();
    let result = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut core::ffi::c_void,
            size_of::<RECT>() as u32,
        )
    };
    if result.is_ok() {
        return Some(rect_from_win(rect));
    }
    let mut fallback = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut fallback) }.ok()?;
    Some(rect_from_win(fallback))
}

/// 纯几何：把 `GetWindowPlacement` 的工作区相对坐标换算回屏幕可见矩形。
pub fn normal_rect_from_placement(
    rc_normal: Rect,
    work: Rect,
    apply_work_offset: bool,
) -> Option<Rect> {
    let (dx, dy) = if apply_work_offset {
        (work.left, work.top)
    } else {
        (0, 0)
    };
    let rect = Rect::new(
        rc_normal.left.saturating_add(dx),
        rc_normal.top.saturating_add(dy),
        rc_normal.right.saturating_add(dx),
        rc_normal.bottom.saturating_add(dy),
    );
    (rect.width() > 0 && rect.height() > 0).then_some(rect)
}

/// 最大化窗口返回其还原后的可见矩形，其余窗口返回当前可见矩形。
pub fn get_normal_visible_rect(hwnd: HWND) -> Option<Rect> {
    if hwnd.0.is_null() {
        return None;
    }
    unsafe {
        if !IsZoomed(hwnd).as_bool() {
            return get_visible_rect(hwnd);
        }
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut placement).is_ok() {
            if let Some(monitor) = MonitorInfo::from_window(hwnd) {
                let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as usize as u32;
                if let Some(rect) = normal_rect_from_placement(
                    rect_from_win(placement.rcNormalPosition),
                    monitor.rc_work,
                    (ex_style & WS_EX_TOOLWINDOW.0) == 0,
                ) {
                    return Some(rect);
                }
            }
        }
        get_visible_rect(hwnd)
    }
}

/// 返回 `(left, right, top, bottom)`：外层 Win32 矩形相对可见边框向四侧多出的像素。
/// 可直接用于把可见目标矩形换算成 `SetWindowPos` 外框。
pub fn get_shadow_padding(hwnd: HWND) -> (i32, i32, i32, i32) {
    let mut outer = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut outer) }.is_err() {
        return (0, 0, 0, 0);
    }
    let outer = rect_from_win(outer);
    let Some(visible) = get_visible_rect(hwnd) else {
        return (0, 0, 0, 0);
    };
    (
        visible.left - outer.left,
        outer.right - visible.right,
        visible.top - outer.top,
        outer.bottom - visible.bottom,
    )
}

fn outer_bounds_for_visible(target: Rect, padding: (i32, i32, i32, i32)) -> Option<(i32, i32, i32, i32)> {
    let (left_pad, right_pad, top_pad, bottom_pad) = padding;
    let x = target.left.checked_sub(left_pad)?;
    let y = target.top.checked_sub(top_pad)?;
    let width = target
        .width()
        .checked_add(left_pad)?
        .checked_add(right_pad)?;
    let height = target
        .height()
        .checked_add(top_pad)?
        .checked_add(bottom_pad)?;
    Some((x, y, width.max(0), height.max(0)))
}

/// 纯几何：把窗口外框（`GetWindowRect`，含 DWM 阴影 padding）的垂直范围封顶到工作区。
/// 返回 `(outer_y, outer_h)`，保证 `outer_y >= work.top`、`outer_y + outer_h <= work.bottom`
/// 且 `outer_h >= 0`。高度超过工作区时压到工作区高度；否则只在越界时上下平移，不改变高度。
pub fn clamp_outer_rect_to_work_vertical(outer_y: i32, outer_h: i32, work: Rect) -> (i32, i32) {
    let work_top = i64::from(work.top);
    let work_bottom = i64::from(work.bottom.max(work.top));
    let work_height = (work_bottom - work_top).max(0);
    let height = i64::from(outer_h.max(0)).min(work_height);
    let max_y = work_bottom - height;
    let y = i64::from(outer_y).clamp(work_top, max_y);
    (y as i32, height as i32)
}

/// 纯几何：判断是否必须回退到“把外框垂直封顶到工作区”的旧策略。
///
/// 仅当 [`clamp_outer_rect_to_work_vertical`] 确实会改变外框时才可能需要回退；此时只有
/// 实际可见矩形相对目标**严重截短**（矮超过 24px，例如微信小程序拒收 1537 外框后卡在 800）
/// 或可见矩形**溢出工作区**（上下越过 2px 容差）才回退。
/// 正常贴底 1528、应用自钳到 1519（9px 底部间隙）都不算异常，保持精确外框即可。
pub fn needs_clamped_vertical_fallback(
    target_visible: Rect,
    actual_visible: Rect,
    outer_y: i32,
    outer_h: i32,
    work: Rect,
) -> bool {
    let (clamped_y, clamped_h) = clamp_outer_rect_to_work_vertical(outer_y, outer_h, work);
    if clamped_y == outer_y && clamped_h == outer_h {
        return false;
    }
    let severely_short = actual_visible.height() < target_visible.height().saturating_sub(24);
    let visible_overflows_work = actual_visible.top < work.top.saturating_sub(2)
        || actual_visible.bottom > work.bottom.saturating_add(2);
    severely_short || visible_overflows_work
}

fn correct_zoomed_restore(
    hwnd: HWND,
    target_visible: Rect,
    was_zoomed: bool,
    keep_current_size: bool,
    outer: (i32, i32, i32, i32),
    actual: Rect,
) -> Option<((i32, i32, i32, i32), Rect)> {
    let mut bounds = outer;
    let mut actual = actual;
    if !keep_current_size
        && was_zoomed
        && ((actual.top - target_visible.top).abs() > 2
            || (actual.bottom - target_visible.bottom).abs() > 2)
    {
        let padding2 = get_shadow_padding(hwnd);
        let next = outer_bounds_for_visible(target_visible, padding2)?;
        if next != bounds {
            unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    next.0,
                    next.1,
                    next.2,
                    next.3,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            }
            .ok()?;
            bounds = next;
            actual = get_visible_rect(hwnd)?;
        }
    }
    Some((bounds, actual))
}

/// 让窗口的 **可见** 矩形对齐目标；若最大化则先还原，并补偿 DWM 阴影。
/// 返回放置后重新读取的真实可见矩形（可能被目标程序的最小尺寸约束改变）。
pub fn place_window_visible(hwnd: HWND, target_visible: Rect) -> Option<Rect> {
    if hwnd.0.is_null() {
        return None;
    }
    let was_zoomed = unsafe { IsZoomed(hwnd).as_bool() };
    if was_zoomed {
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
    }
    let padding = get_shadow_padding(hwnd);
    let (x, y, width, height) = outer_bounds_for_visible(target_visible, padding)?;
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    }
    .ok()?;
    let actual = get_visible_rect(hwnd)?;
    let (_, actual) = correct_zoomed_restore(
        hwnd,
        target_visible,
        was_zoomed,
        false,
        (x, y, width, height),
        actual,
    )?;
    Some(actual)
}

/// 停靠窗口专用定位：先按 DWM 阴影补偿得到精确外框并直接下发（不再预先封顶，
/// 否则 150% 缩放下标准窗口可见底边会停在 1519，比工作区底部 1528 高出 9px 形成间隙）。
///
/// 三步策略：
/// 1. 用精确阴影补偿后的 `(x, y, width, height)` 调用 `SetWindowPos`；
/// 2. 仅当窗口原先最大化且本次不是保尺寸移动、实际可见矩形上下边偏离目标超过 2px 时，
///    重新读取阴影 padding 并做一次纠正性摆放（跨进程 `SW_RESTORE` 可能异步改变外框）；
/// 3. 仅当外框需要垂直封顶且应用出现严重截短（可见高度比目标矮超过 24px）或可见矩形
///    溢出工作区时，才回退到 [`clamp_outer_rect_to_work_vertical`] 封顶后的外框
///    （例如微信小程序拒收超高外框而卡在 800px）。
///
/// 只使用标准 `SWP_NOZORDER | SWP_NOACTIVATE`（保尺寸移动时另加 `SWP_NOSIZE`），
/// 绝不使用 `SWP_NOSENDCHANGING`，确保 Chromium/微信正常收到
/// `WM_WINDOWPOSCHANGING` / `WM_SIZE` 并刷新合成画面。
/// `keep_size=true` 且当前可见矩形完全落在工作区垂直范围内、宽高与目标一致时才附加
/// `SWP_NOSIZE` 只改位置。
/// 返回放置后重新读取的真实可见矩形（可能被目标程序的最小尺寸约束改变）。
pub fn place_docked_window_visible(
    hwnd: HWND,
    target_visible: Rect,
    work: Rect,
    keep_size: bool,
) -> Option<Rect> {
    if hwnd.0.is_null() {
        return None;
    }
    let was_zoomed = unsafe { IsZoomed(hwnd).as_bool() };
    if was_zoomed {
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
    }
    let current_visible = get_visible_rect(hwnd);
    let padding = get_shadow_padding(hwnd);
    let (x, y, width, height) = outer_bounds_for_visible(target_visible, padding)?;
    let keep_current_size = keep_size
        && current_visible.is_some_and(|current| {
            current.top >= work.top
                && current.bottom <= work.bottom
                && current.width() == target_visible.width()
                && current.height() == target_visible.height()
        });

    let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
    if keep_current_size {
        flags |= SWP_NOSIZE;
    }
    // 第 1 步：精确阴影补偿后的外框，不做任何预先封顶。
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            width,
            height,
            flags,
        )
    }
    .ok()?;
    let actual = get_visible_rect(hwnd)?;

    // 第 2 步：原最大化窗口被 SW_RESTORE 后，跨进程恢复可能异步改写外框；只纠正一次。
    let ((x, y, width, height), mut actual) = correct_zoomed_restore(
        hwnd,
        target_visible,
        was_zoomed,
        keep_current_size,
        (x, y, width, height),
        actual,
    )?;

    // 第 3 步：仅严重截短或可见溢出时才回退到封顶外框，避免误伤“自钳到 1519”的正常窗口。
    if !keep_current_size
        && needs_clamped_vertical_fallback(target_visible, actual, y, height, work)
    {
        let (clamped_y, clamped_h) = clamp_outer_rect_to_work_vertical(y, height, work);
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                x,
                clamped_y,
                width,
                clamped_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        }
        .ok()?;
        actual = get_visible_rect(hwnd)?;
    }
    Some(actual)
}

/// 尝试把窗口压到 1px 可见宽度，让应用自己按最小宽度回弹；调用方读回实际宽度。
pub fn shrink_window_to_min_width(
    hwnd: HWND,
    work_top: i32,
    work_height: i32,
) -> Option<Rect> {
    let current = get_visible_rect(hwnd)?;
    let target = Rect::new(
        current.left,
        work_top,
        current.left.saturating_add(1),
        work_top.saturating_add(work_height.max(0)),
    );
    place_window_visible(hwnd, target)
}

/// 纯几何：判断可见矩形是否“准全屏”（贴满整个工作区）。
/// 宽高都至少达到工作区的 95%，且四条边与工作区对应边偏差都不超过 16px。
/// 工作区或可见矩形任一边非正时直接返回 `false`。
pub fn is_quasi_fullscreen(visible: Rect, work: Rect) -> bool {
    if work.width() <= 0 || work.height() <= 0 || visible.width() <= 0 || visible.height() <= 0 {
        return false;
    }
    let wide_enough = i64::from(visible.width()) * 100 >= i64::from(work.width()) * 95;
    let tall_enough = i64::from(visible.height()) * 100 >= i64::from(work.height()) * 95;
    let near = |a: i32, b: i32| (i64::from(a) - i64::from(b)).abs() <= 16;
    wide_enough
        && tall_enough
        && near(visible.left, work.left)
        && near(visible.right, work.right)
        && near(visible.top, work.top)
        && near(visible.bottom, work.bottom)
}

/// 枚举目标显示器上所有可见、非最小化、可管理、不在 `exclude_hwnds` 中的“自适应”窗口：
/// 当前已最大化的记为 `(hwnd, true)`；未最大化但可见矩形满足 [`is_quasi_fullscreen`]
/// （贴满整个工作区、或因 DWM 自钳而底部略差几像素）的记为 `(hwnd, false)`。
/// `reconcile` / `sync_left_maximized` 用它接管新出现的最大化或准全屏窗口，
/// 使其适配左右停靠栈之后剩余的中间工作区。
pub fn snapshot_adaptive_windows_on_monitor(
    target_monitor: HMONITOR,
    target_work: Rect,
    exclude_hwnds: &[HWND],
) -> Vec<(HWND, bool)> {
    struct Ctx<'a> {
        target_monitor: HMONITOR,
        target_work: Rect,
        exclude: &'a [HWND],
        out: Vec<(HWND, bool)>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx<'_>);
        if ctx.exclude.iter().any(|&excluded| excluded == hwnd) {
            return BOOL(1);
        }
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
        if !is_manageable_window(hwnd) {
            return BOOL(1);
        }
        let Some(monitor) = MonitorInfo::from_window(hwnd) else {
            return BOOL(1);
        };
        if monitor.hmonitor != ctx.target_monitor {
            return BOOL(1);
        }
        if IsZoomed(hwnd).as_bool() {
            ctx.out.push((hwnd, true));
            return BOOL(1);
        }
        if let Some(visible) = get_visible_rect(hwnd) {
            if is_quasi_fullscreen(visible, ctx.target_work) {
                ctx.out.push((hwnd, false));
            }
        }
        BOOL(1)
    }

    let mut ctx = Ctx {
        target_monitor,
        target_work,
        exclude: exclude_hwnds,
        out: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut Ctx<'_> as isize));
    }
    ctx.out
}

/// 可被 ZoneDock 处理的普通顶层窗口：可见、非最小化、非工具窗、非桌面/任务栏、非自身进程。
pub fn is_manageable_window(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as usize as u32;
        if ex_style & WS_EX_TOOLWINDOW.0 != 0 {
            return false;
        }
        let mut pid = 0_u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == GetCurrentProcessId() {
            return false;
        }
        let mut buffer = [0_u16; 256];
        let len = GetClassNameW(hwnd, &mut buffer);
        if len > 0 {
            let class = String::from_utf16_lossy(&buffer[..len as usize]);
            if matches!(
                class.as_str(),
                "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Progman" | "WorkerW"
            ) {
                return false;
            }
        }
    }
    true
}

/// 判断当前移动/缩放循环是否由窗口移动触发：仅排除缩放边框命中，其余（包括 Chromium/Electron
/// 自绘标题栏返回的 `HTCLIENT`）都视为拖动；拖动边框缩放时为假，避免右键被误吞。
/// 主线程调用；`SendMessageTimeoutW` 50ms 避免被挂起窗口卡死。
pub fn is_caption_drag(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let Some(cursor) = cursor_position() else {
        return false;
    };
    let mut hit = 0_usize;
    let lparam = (((cursor.x as i64) & 0xffff) | (((cursor.y as i64) & 0xffff) << 16)) as isize;
    let result = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NCHITTEST,
            WPARAM(0),
            LPARAM(lparam),
            SMTO_ABORTIFHUNG,
            50,
            Some(&mut hit),
        )
    };
    if result.0 != 0 {
        let hit_code = hit as u32;
        // HTLEFT(10)..=HTBOTTOMRIGHT(17) 与 HTGROWBOX(4) 都是缩放边框；HTCLIENT(1) 等则是拖动。
        let resize_hit = (10..=17).contains(&hit_code) || hit_code == 4;
        return !resize_hit;
    }
    // 超时备用：排除可见边框四周 8px 的缩放带；边框带以内（含自绘标题栏/客户区）均视为拖动。
    if let Some(rect) = get_visible_rect(hwnd) {
        let scaling_band = 8_i32;
        return cursor.x >= rect.left.saturating_add(scaling_band)
            && cursor.x < rect.right.saturating_sub(scaling_band)
            && cursor.y >= rect.top.saturating_add(scaling_band)
            && cursor.y < rect.bottom.saturating_sub(scaling_band);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{
        clamp_outer_rect_to_work_vertical, is_quasi_fullscreen, needs_clamped_vertical_fallback,
        normal_rect_from_placement,
    };
    use crate::layout::Rect;

    /// 断言核心不变量：`outer_y >= work.top`、`outer_y + outer_h <= work.bottom`、`outer_h >= 0`。
    fn assert_contract(outer_y: i32, outer_h: i32, work: Rect) -> (i32, i32) {
        let (y, h) = clamp_outer_rect_to_work_vertical(outer_y, outer_h, work);
        assert!(h >= 0, "height must be non-negative: {h}");
        assert!(y >= work.top, "y={y} above work.top={}", work.top);
        assert!(
            i64::from(y) + i64::from(h) <= i64::from(work.bottom),
            "y={y} + h={h} exceeds work.bottom={}",
            work.bottom
        );
        (y, h)
    }

    #[test]
    fn clamp_outer_rect_caps_oversized_shadow_padded_outer_height() {
        // 100% 缩放：1920x1080，底部任务栏 40px。
        let work_100 = Rect::new(0, 0, 1920, 1040);
        assert_eq!(assert_contract(-8, 1048, work_100), (0, 1040));
        assert_eq!(assert_contract(0, 1048, work_100), (0, 1040));
        // 150% 缩放：工作区高 1528；DWM 阴影补偿后外框 1537 > 1528，必须压到 1528。
        let work_150 = Rect::new(0, 0, 2560, 1528);
        assert_eq!(assert_contract(-9, 1537, work_150), (0, 1528));
        assert_eq!(assert_contract(12, 1537, work_150), (0, 1528));
        assert_eq!(assert_contract(0, 1528, work_150), (0, 1528));
        // 200% 缩放：工作区高 2080；外框可能高达 2080 + 24px 阴影。
        let work_200 = Rect::new(0, 0, 3840, 2080);
        assert_eq!(assert_contract(-12, 2104, work_200), (0, 2080));
        assert_eq!(assert_contract(30, 2104, work_200), (0, 2080));
        // 多显示器负坐标 + 非零 work.top：不变量仍成立。
        let secondary = Rect::new(-2560, 48, 0, 1576);
        assert_eq!(assert_contract(-20, 1540, secondary), (48, 1528));
    }

    #[test]
    fn clamp_outer_rect_only_shifts_when_height_already_fits() {
        let work = Rect::new(0, 0, 1920, 1040);
        assert_eq!(assert_contract(100, 800, work), (100, 800));
        assert_eq!(assert_contract(240, 800, work), (240, 800));
        // 顶部越界：下移到 work.top，高度不变。
        assert_eq!(assert_contract(-20, 800, work), (0, 800));
        // 底部越界：上移到恰好贴齐 work.bottom，高度不变。
        assert_eq!(assert_contract(300, 800, work), (240, 800));
        // 非零 work.top（顶部任务栏）：上下边界都以工作区为准。
        let top_taskbar = Rect::new(0, 48, 1920, 1080);
        assert_eq!(assert_contract(-10, 500, top_taskbar), (48, 500));
        assert_eq!(assert_contract(700, 500, top_taskbar), (580, 500));
        // 零高度 / 负高度输入被归一化为 0 且仍在工作区内。
        assert_eq!(assert_contract(500, 0, work), (500, 0));
        assert_eq!(assert_contract(5000, -30, work), (1040, 0));
        // 工作区极小（高度 0）：高度压到 0，位置贴 work.top。
        let empty = Rect::new(0, 10, 100, 10);
        assert_eq!(clamp_outer_rect_to_work_vertical(40, 30, empty), (10, 0));
    }

    #[test]
    fn quasi_fullscreen_matches_full_work_and_rejects_floating_or_shifted() {
        let work = Rect::new(0, 0, 2560, 1528);

        // 100% 铺满工作区：接管。
        assert!(is_quasi_fullscreen(work, work));
        // 100% 缩放 1920x1040 的完整工作区同样接管。
        let work_100 = Rect::new(0, 0, 1920, 1040);
        assert!(is_quasi_fullscreen(work_100, work_100));
        // 9px 底部间隙（DWM 自钳后的微信类窗口）：尺寸 >= 95% 且四边都在 16px 内，接管。
        assert!(is_quasi_fullscreen(Rect::new(0, 0, 2560, 1519), work));
        // 恰好 16px 的边缘偏差仍接管；17px 则放手。
        assert!(is_quasi_fullscreen(Rect::new(16, 0, 2576, 1528), work));
        assert!(!is_quasi_fullscreen(Rect::new(17, 0, 2577, 1528), work));
        // 50% 浮动窗口：拒绝。
        assert!(!is_quasi_fullscreen(Rect::new(0, 0, 1280, 764), work));
        // 61.8% 黄金比例居中窗口（1582x978）：拒绝。
        assert!(!is_quasi_fullscreen(Rect::new(489, 275, 2071, 1253), work));
        // 尺寸够大但整体偏移 40px：拒绝。
        assert!(!is_quasi_fullscreen(Rect::new(40, 0, 2600, 1528), work));
        assert!(!is_quasi_fullscreen(Rect::new(0, 40, 2560, 1568), work));
        // 工作区宽或高为 0：直接拒绝，即使可见矩形同样为零。
        let empty = Rect::new(0, 0, 0, 0);
        assert!(!is_quasi_fullscreen(work, empty));
        assert!(!is_quasi_fullscreen(empty, work));
        assert!(!is_quasi_fullscreen(empty, empty));
        assert!(!is_quasi_fullscreen(
            Rect::new(0, 0, 2560, 0),
            Rect::new(0, 0, 2560, 0)
        ));
        // 可见矩形宽或高非正：拒绝。
        assert!(!is_quasi_fullscreen(Rect::new(0, 0, 0, 1528), work));
        assert!(!is_quasi_fullscreen(Rect::new(0, 0, 2560, 0), work));
    }

    #[test]
    fn clamped_vertical_fallback_only_triggers_on_severe_truncation_or_visible_overflow() {
        // 150% DPI：work 高 1528；标准窗口 DWM 阴影 pad=(9,9,0,9)。
        let work = Rect::new(0, 0, 2560, 1528);
        let target = Rect::new(0, 0, 469, 1528);
        // 精确补偿后的外框：y=0，h=1537（超出工作区 9px）。
        let (outer_y, outer_h) = (0, 1537);
        assert_eq!(
            clamp_outer_rect_to_work_vertical(outer_y, outer_h, work),
            (0, 1528)
        );

        // 正常贴底：可见矩形恰好 1528 -> 不触发回退。
        assert!(!needs_clamped_vertical_fallback(
            target,
            Rect::new(0, 0, 469, 1528),
            outer_y,
            outer_h,
            work
        ));
        // 应用自钳到 1519（底部 9px 间隙）：未达到“严重截短”阈值（1528-24=1504），也不越界 -> 不回退。
        assert!(!needs_clamped_vertical_fallback(
            target,
            Rect::new(0, 0, 469, 1519),
            outer_y,
            outer_h,
            work
        ));
        // 微信小程序类窗口卡在 800 高：严重截短 -> 回退到封顶外框。
        assert!(needs_clamped_vertical_fallback(
            target,
            Rect::new(0, 0, 469, 800),
            outer_y,
            outer_h,
            work
        ));
        // 可见矩形直接溢出工作区底部（1537）：即使高度不短也必须回退。
        assert!(needs_clamped_vertical_fallback(
            target,
            Rect::new(0, 0, 469, 1537),
            outer_y,
            outer_h,
            work
        ));
        // 溢出顶部（越过 2px 容差）同样回退。
        assert!(needs_clamped_vertical_fallback(
            target,
            Rect::new(0, -3, 469, 1525),
            outer_y,
            outer_h,
            work
        ));
        // 外框本身已完全落在工作区内（clamp 不改变 y/h）：无论实际多矮都不回退。
        assert!(!needs_clamped_vertical_fallback(
            target,
            Rect::new(0, 0, 469, 800),
            0,
            1528,
            work
        ));
        assert!(!needs_clamped_vertical_fallback(
            target,
            Rect::new(0, 0, 469, 1528),
            100,
            800,
            work
        ));
        // 仅顶部偏移导致 clamp 平移：正常可见矩形仍不回退。
        assert!(!needs_clamped_vertical_fallback(
            target,
            Rect::new(0, 0, 469, 1528),
            -9,
            1537,
            work
        ));
        // 阈值边界：1504 恰好不算严重截短，1503 才算。
        assert!(!needs_clamped_vertical_fallback(
            target,
            Rect::new(0, 0, 469, 1504),
            outer_y,
            outer_h,
            work
        ));
        assert!(needs_clamped_vertical_fallback(
            target,
            Rect::new(0, 0, 469, 1503),
            outer_y,
            outer_h,
            work
        ));
    }

    #[test]
    fn snap_suppressor_starts_inactive_and_restore_is_idempotent() {
        let mut suppressor = super::SnapSuppressor::new();
        assert!(!suppressor.active);
        assert_eq!(suppressor.original_enabled, None);
        suppressor.restore();
        assert!(!suppressor.active);
        assert_eq!(suppressor.original_enabled, None);
        assert!(!super::SnapSuppressor::default().active);
    }

    #[test]
    fn normal_rect_from_placement_offsets_and_rejects_empty() {
        let work = Rect::new(0, 0, 1920, 1040);
        let rc = Rect::new(10, 20, 510, 620);
        assert_eq!(normal_rect_from_placement(rc, work, true), Some(rc));
        let top_left_taskbar = Rect::new(60, 48, 1920, 1080);
        assert_eq!(
            normal_rect_from_placement(Rect::new(0, 0, 500, 600), top_left_taskbar, true),
            Some(Rect::new(60, 48, 560, 648))
        );
        assert_eq!(
            normal_rect_from_placement(rc, top_left_taskbar, false),
            Some(rc)
        );
        assert_eq!(
            normal_rect_from_placement(Rect::new(10, 10, 10, 500), work, true),
            None
        );
        assert_eq!(
            normal_rect_from_placement(Rect::new(10, 10, 100, 10), work, true),
            None
        );
    }
}
