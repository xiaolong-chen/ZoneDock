#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod config;
mod dock;
mod editor;
mod hooks;
mod layout;
mod overlay;
mod tray;
mod win32;

use std::cell::RefCell;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HINSTANCE, HWND,
    LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, VK_0, VK_C, VK_LBUTTON, VK_LEFT, VK_RIGHT, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetForegroundWindow, GetMessageW, IsDialogMessageW, IsWindow, IsWindowVisible, IsZoomed,
    KillTimer, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SetTimer,
    TranslateMessage, MSGFLT_ALLOW,
    EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZESTART,
    EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART, MSG, WM_CLOSE, WM_CONTEXTMENU,
    WM_CANCELMODE, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW,
    WNDCLASS_STYLES, WNDPROC, WS_EX_TOOLWINDOW, WS_POPUP,
};

use config::Config;
use dock::{DockSide, DockState};
use layout::tree::compute_zones;
use layout::{compute_golden_center_rect, Rect};
use overlay::Overlay;
use tray::Tray;
use win32::{
    cursor_position, get_visible_rect, is_caption_drag, is_manageable_window,
    place_window_visible, MonitorInfo, SnapSuppressor,
};

const MESSAGE_CLASS: PCWSTR = w!("ZoneDockMessage");
const MESSAGE_TITLE: PCWSTR = w!("ZoneDock Message");
const TIMER_PENDING_ACTION: usize = 1;
const TIMER_DELAY_AFTER_MOVESIZEEND_MS: u32 = 25;
const TIMER_DELAY_FALLBACK_LBUTTONUP_MS: u32 = 90;
const TIMER_DOCK_WATCHDOG: usize = 2;
const TIMER_DOCK_WATCHDOG_MS: u32 = 400;
const TIMER_TRAY_RETRY: usize = 3;
const TIMER_TRAY_RETRY_MS: u32 = 1000;
const MAX_TRAY_RETRY_ATTEMPTS: u32 = 120;
const ZONE_UNSNAP_TOLERANCE_PX: i32 = 30;

const HOTKEY_DOCK_RIGHT_SHRINK: i32 = 101;
const HOTKEY_DOCK_RIGHT_KEEP: i32 = 102;
const HOTKEY_DOCK_LEFT_SHRINK: i32 = 103;
const HOTKEY_RELEASE_ALL: i32 = 104;
const HOTKEY_CYCLE_PRESET: i32 = 105;
const HOTKEY_CENTER_GOLDEN: i32 = 106;
const HOTKEY_DOCK_LEFT_KEEP: i32 = 107;
const GOLDEN_CYCLE_WINDOW: Duration = Duration::from_secs(3);
const ARG_ELEVATED_RESTART: &str = "--elevated-restart";

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static APP_STATE: RefCell<Option<App>> = const { RefCell::new(None) };
}

struct DragSession {
    hwnd: HWND,
    initial_visible: Rect,
    grid_on: bool,
    hovered: Option<usize>,
    dock_hover: bool,
    dock_side: Option<DockSide>,
    dock_shrink: bool,
    golden_hover: bool,
    golden_tier_idx: usize,
    grid_anchor: Option<(i32, i32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ZoneSnappedWindow {
    hwnd: HWND,
    original_rect: Rect,
    snapped_rect: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZoneUnsnapOutcome {
    /// 仅轻微误碰（未离开分区且尺寸未变）：保留记录，不动窗口。
    KeepEntry,
    /// 窗口已被拉边框改宽/改高（非平移拖出）：移除记录，保留用户新尺寸。
    ForgetOnly,
    /// 确实平移拖出分区：移除记录并在松手位置恢复吸附前宽高。
    RestoreTo(Rect),
}

fn resolve_pre_snap_original_rect(
    existing_zone: Option<ZoneSnappedWindow>,
    docked_original: Option<Rect>,
    initial_visible: Rect,
    tolerance: i32,
) -> Rect {
    if let Some(rect) = docked_original {
        if rect.width() > 0 && rect.height() > 0 {
            return rect;
        }
    }
    let tol = i64::from(tolerance.max(0));
    if let Some(zone) = existing_zone {
        let same_width =
            (i64::from(initial_visible.width()) - i64::from(zone.snapped_rect.width())).abs() <= tol;
        let same_height = (i64::from(initial_visible.height())
            - i64::from(zone.snapped_rect.height()))
        .abs()
            <= tol;
        if same_width
            && same_height
            && zone.original_rect.width() > 0
            && zone.original_rect.height() > 0
        {
            return zone.original_rect;
        }
    }
    initial_visible
}

fn resolve_zone_unsnap(
    entry: ZoneSnappedWindow,
    drop_rect: Rect,
    work: Rect,
    tolerance: i32,
) -> ZoneUnsnapOutcome {
    if dock::is_moved_without_resize(
        drop_rect,
        entry.snapped_rect.left,
        entry.snapped_rect.top,
        entry.snapped_rect.width(),
        tolerance,
    ) {
        let target = dock::compute_drag_undock_restore_rect(drop_rect, entry.original_rect, work);
        ZoneUnsnapOutcome::RestoreTo(target)
    } else {
        let tol = i64::from(tolerance.max(0));
        let width_changed =
            (i64::from(drop_rect.width()) - i64::from(entry.snapped_rect.width())).abs() > tol;
        let height_changed =
            (i64::from(drop_rect.height()) - i64::from(entry.snapped_rect.height())).abs() > tol;
        if width_changed || height_changed {
            ZoneUnsnapOutcome::ForgetOnly
        } else {
            ZoneUnsnapOutcome::KeepEntry
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum PendingAction {
    DockSide { hwnd: HWND, side: DockSide, shrink: bool },
    SnapZone { hwnd: HWND, rect: Rect, pre_snap_rect: Rect },
    CenterGolden { hwnd: HWND, tier_idx: usize },
    CheckUndock { hwnd: HWND, drop_rect: Rect },
    CheckZoneUnsnap { hwnd: HWND, drop_rect: Rect },
    PruneDisturbed,
}

impl PendingAction {
    fn target_hwnd(&self) -> Option<HWND> {
        match *self {
            Self::DockSide { hwnd, .. }
            | Self::SnapZone { hwnd, .. }
            | Self::CenterGolden { hwnd, .. }
            | Self::CheckUndock { hwnd, .. }
            | Self::CheckZoneUnsnap { hwnd, .. } => Some(hwnd),
            Self::PruneDisturbed => None,
        }
    }
}

fn take_pending(slot: &mut Option<PendingAction>) -> Option<PendingAction> {
    slot.take()
}

struct Hotkeys {
    hwnd: HWND,
    registered: Vec<i32>,
}

impl Hotkeys {
    fn new(hwnd: HWND, enabled: bool) -> Self {
        let mut hotkeys = Self {
            hwnd,
            registered: Vec::new(),
        };
        if enabled {
            hotkeys.register_all();
        }
        hotkeys
    }

    fn register_all(&mut self) {
        let base = MOD_CONTROL | MOD_ALT | MOD_NOREPEAT;
        let modifiers_and_keys = [
            (HOTKEY_DOCK_RIGHT_SHRINK, base, VK_RIGHT.0 as u32),
            (HOTKEY_DOCK_RIGHT_KEEP, base | MOD_SHIFT, VK_RIGHT.0 as u32),
            (HOTKEY_DOCK_LEFT_SHRINK, base, VK_LEFT.0 as u32),
            (HOTKEY_DOCK_LEFT_KEEP, base | MOD_SHIFT, VK_LEFT.0 as u32),
            (HOTKEY_RELEASE_ALL, base, VK_0.0 as u32),
            (HOTKEY_CYCLE_PRESET, base, VK_TAB.0 as u32),
            (HOTKEY_CENTER_GOLDEN, base, VK_C.0 as u32),
        ];
        for (id, modifiers, virtual_key) in modifiers_and_keys {
            if unsafe { RegisterHotKey(Some(self.hwnd), id, modifiers, virtual_key) }.is_ok() {
                self.registered.push(id);
            }
        }
    }

    fn sync_enabled(&mut self, enabled: bool) {
        if !enabled {
            self.unregister_all();
        } else if self.registered.is_empty() {
            self.register_all();
        }
    }

    fn unregister_all(&mut self) {
        for id in self.registered.drain(..) {
            unsafe {
                let _ = UnregisterHotKey(Some(self.hwnd), id);
            }
        }
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        self.unregister_all();
    }
}

struct App {
    hinstance: HINSTANCE,
    msg_hwnd: HWND,
    config: Config,
    dock: DockState,
    zone_snapped: Vec<ZoneSnappedWindow>,
    overlay: Overlay,
    tray: Tray,
    _hooks: hooks::Hooks,
    hotkeys: Hotkeys,
    drag: Option<DragSession>,
    pending: Option<PendingAction>,
    last_center: Option<(HWND, usize, Instant)>,
    is_elevated: bool,
    watchdog_running: bool,
    tray_retry_running: bool,
    tray_retry_attempts: u32,
    snap_suppressor: SnapSuppressor,
}

fn format_tray_tip(preset_name: Option<&str>, is_elevated: bool) -> String {
    let prefix = if is_elevated {
        "ZoneDock [管理员]"
    } else {
        "ZoneDock"
    };
    match preset_name {
        Some(name) => format!("{prefix} — 布局：{name}"),
        None => prefix.to_string(),
    }
}

fn step_index(current: usize, len: usize, forward: bool) -> usize {
    if len == 0 {
        return 0;
    }
    let cur = current % len;
    if forward {
        (cur + 1) % len
    } else {
        (cur + len - 1) % len
    }
}

fn apply_golden_center(app: &mut App, hwnd: HWND, tier_idx: usize, now: Instant) {
    if !is_manageable_window(hwnd) {
        return;
    }
    let (resolved_idx, tier_pct) = {
        let tiers: &[f64] = if app.config.golden_center_percents.is_empty() {
            &[61.8]
        } else {
            &app.config.golden_center_percents
        };
        let idx = tier_idx % tiers.len();
        (idx, tiers[idx])
    };
    app.dock.detach_left_managed(hwnd);
    if app.dock.is_docked(hwnd) {
        app.dock
            .undock_window(hwnd, dock::UndockRestore::None, &app.config);
    }
    app.zone_snapped.retain(|entry| entry.hwnd != hwnd);
    sync_watchdog_timer(app);
    if let Some(monitor) = MonitorInfo::from_window(hwnd) {
        let area = if app.config.golden_center_adapt_dock {
            app.dock.effective_work_area(&monitor)
        } else {
            monitor.rc_monitor
        };
        let target = compute_golden_center_rect(area, tier_pct / 100.0);
        if place_window_visible(hwnd, target).is_some() {
            app.last_center = Some((hwnd, resolved_idx, now));
        }
    }
}

fn next_golden_tier(
    last: Option<(HWND, usize, Instant)>,
    hwnd: HWND,
    now: Instant,
    tier_count: usize,
) -> usize {
    if tier_count == 0 {
        return 0;
    }
    match last {
        Some((prev_hwnd, prev_idx, prev_time))
            if prev_hwnd == hwnd && now.duration_since(prev_time) <= GOLDEN_CYCLE_WINDOW =>
        {
            (prev_idx + 1) % tier_count
        }
        _ => 0,
    }
}

fn main() {
    // 必须是本进程的第一次 Win32 调用：Per-Monitor V2 DPI 感知。
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // 纯声明式布局没有任何系统级预留需要兜底清理，只保留原有 panic 输出。
        previous_hook(info);
    }));

    unsafe {
        run_application();
    }
}

unsafe fn acquire_single_instance() -> Option<windows::Win32::Foundation::HANDLE> {
    let wait_for_handoff = std::env::args().any(|arg| arg == ARG_ELEVATED_RESTART);
    let max_attempts = if wait_for_handoff { 60 } else { 1 };
    for attempt in 0..max_attempts {
        // 成功新建时系统不保证 LastError=0；必须先清零，避免被残留错误码误判为已运行。
        SetLastError(ERROR_SUCCESS);
        match CreateMutexW(None, false, w!("Local\\ZoneDock.SingleInstance.v0_1")) {
            Ok(handle) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = CloseHandle(handle);
                    if attempt + 1 < max_attempts {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    return None;
                }
                return Some(handle);
            }
            Err(_) => return None,
        }
    }
    None
}

fn create_message_window(hinstance: HINSTANCE, wndproc: WNDPROC) -> Result<HWND, String> {
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: WNDCLASS_STYLES(0),
        lpfnWndProc: wndproc,
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: Default::default(),
        hCursor: Default::default(),
        hbrBackground: Default::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: MESSAGE_CLASS,
        hIconSm: Default::default(),
    };
    if unsafe { RegisterClassExW(&class) } == 0 {
        return Err(format!(
            "注册消息窗口类失败（Win32 错误 {}）",
            unsafe { GetLastError() }.0
        ));
    }
    // 隐藏的真实顶层工具窗：支持热键/定时器/托盘回调，也允许 SetForegroundWindow 后弹出菜单。
    unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            MESSAGE_CLASS,
            MESSAGE_TITLE,
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|error| format!("创建消息窗口失败：{error}"))
}

unsafe fn run_application() {
    let Some(mutex) = acquire_single_instance() else {
        return;
    };

    let hinstance = match GetModuleHandleW(None) {
        Ok(module) => HINSTANCE(module.0),
        Err(error) => {
            tray::show_error(HWND(null_mut()), &format!("无法取得模块句柄：{error}"));
            let _ = CloseHandle(mutex);
            return;
        }
    };
    let taskbar_message = RegisterWindowMessageW(w!("TaskbarCreated"));
    TASKBAR_CREATED_MSG.store(taskbar_message, Ordering::Release);

    let mut startup_warning: Option<String> = None;
    let config = match Config::load_or_init() {
        Ok(config) => config,
        Err(error) => {
            startup_warning = Some(format!("配置加载失败，本次使用内置默认布局：\n{error}"));
            Config::default()
        }
    };

    let msg_hwnd = match create_message_window(hinstance, Some(wndproc)) {
        Ok(hwnd) => hwnd,
        Err(error) => {
            tray::show_error(HWND(null_mut()), &error);
            let _ = CloseHandle(mutex);
            return;
        }
    };
    if taskbar_message != 0 {
        let _ = unsafe { ChangeWindowMessageFilterEx(msg_hwnd, taskbar_message, MSGFLT_ALLOW, None) };
    }
    let mut overlay = match Overlay::new(hinstance, Some(wndproc)) {
        Ok(overlay) => overlay,
        Err(error) => {
            tray::show_error(msg_hwnd, &error);
            let _ = DestroyWindow(msg_hwnd);
            let _ = CloseHandle(mutex);
            return;
        }
    };
    let mut tray = match Tray::new(msg_hwnd, hinstance) {
        Ok(tray) => tray,
        Err(error) => {
            tray::show_error(msg_hwnd, &error);
            overlay.hide();
            let _ = DestroyWindow(msg_hwnd);
            let _ = CloseHandle(mutex);
            return;
        }
    };
    let hook_handle = match hooks::Hooks::install(hinstance, msg_hwnd) {
        Ok(hooks) => hooks,
        Err(error) => {
            tray::show_error(msg_hwnd, &error);
            tray.remove();
            let _ = DestroyWindow(msg_hwnd);
            let _ = CloseHandle(mutex);
            return;
        }
    };
    let hotkeys = Hotkeys::new(msg_hwnd, config.enable_hotkeys);
    let is_elevated = win32::is_process_elevated();

    let initial_tip = format_tray_tip(
        config.active_preset().map(|preset| preset.name.as_str()),
        is_elevated,
    );
    let _ = tray.set_tip(&initial_tip);
    let tray_added = tray.is_added();

    let mut snap_suppressor = SnapSuppressor::new();
    snap_suppressor.sync(config.suppress_windows_snap);

    let app = App {
        hinstance,
        msg_hwnd,
        config,
        dock: DockState::new(),
        zone_snapped: Vec::new(),
        overlay,
        tray,
        _hooks: hook_handle,
        hotkeys,
        drag: None,
        pending: None,
        last_center: None,
        is_elevated,
        watchdog_running: false,
        tray_retry_running: false,
        tray_retry_attempts: 0,
        snap_suppressor,
    };
    APP_STATE.with(|cell| {
        *cell.borrow_mut() = Some(app);
    });
    if !tray_added {
        with_state(sync_tray_retry_timer);
    }

    if let Some(warning) = startup_warning {
        tray::show_error(msg_hwnd, &warning);
    }

    let mut message = MSG::default();
    loop {
        let status = GetMessageW(&mut message, None, 0, 0);
        if status.0 == 0 {
            break;
        }
        if status.0 == -1 {
            break;
        }
        if let Some(ed_hwnd) = editor::active_hwnd() {
            if IsDialogMessageW(ed_hwnd, &message).as_bool() {
                continue;
            }
        }
        let _ = TranslateMessage(&message);
        DispatchMessageW(&message);
    }

    // 干净退出：先阻止新的拖拽输入，再关闭编辑器、释放停靠状态、托盘、热键、钩子。
    hooks::set_drag_active(false);
    editor::close_if_open();
    APP_STATE.with(|cell| {
        if let Some(mut app) = cell.borrow_mut().take() {
            unsafe {
                let _ = KillTimer(Some(app.msg_hwnd), TIMER_PENDING_ACTION);
                let _ = KillTimer(Some(app.msg_hwnd), TIMER_DOCK_WATCHDOG);
                let _ = KillTimer(Some(app.msg_hwnd), TIMER_TRAY_RETRY);
            }
            app.watchdog_running = false;
            app.pending = None;
            app.drag = None;
            app.overlay.hide();
            app.dock.clear_all(false, &app.config);
            app.zone_snapped.clear();
            app.snap_suppressor.restore();
            app.hotkeys.unregister_all();
            app.tray.remove();
            // 其余字段在 app 离开作用域时析构：_hooks 卸载钩子，tray Drop 销毁图标。
        }
    });
    let _ = DestroyWindow(msg_hwnd);
    TASKBAR_CREATED_MSG.store(0, Ordering::Release);
    let _ = CloseHandle(mutex);
}

fn with_state<R>(callback: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP_STATE.with(|cell| cell.borrow_mut().as_mut().map(callback))
}

fn clear_pending_action(app: &mut App) -> Option<PendingAction> {
    unsafe {
        let _ = KillTimer(Some(app.msg_hwnd), TIMER_PENDING_ACTION);
    }
    take_pending(&mut app.pending)
}

fn schedule_pending_action(app: &mut App, action: PendingAction, delay_ms: u32) {
    app.pending = Some(action);
    unsafe {
        let _ = KillTimer(Some(app.msg_hwnd), TIMER_PENDING_ACTION);
        SetTimer(Some(app.msg_hwnd), TIMER_PENDING_ACTION, delay_ms, None);
    }
}

fn sync_watchdog_timer(app: &mut App) {
    let need = !app.dock.is_empty();
    hooks::set_has_docked(need);
    if need && !app.watchdog_running {
        unsafe {
            SetTimer(
                Some(app.msg_hwnd),
                TIMER_DOCK_WATCHDOG,
                TIMER_DOCK_WATCHDOG_MS,
                None,
            );
        }
        app.watchdog_running = true;
    } else if !need && app.watchdog_running {
        unsafe {
            let _ = KillTimer(Some(app.msg_hwnd), TIMER_DOCK_WATCHDOG);
        }
        app.watchdog_running = false;
    }
}

fn sync_tray_retry_timer(app: &mut App) {
    let need = !app.tray.is_added() && app.tray_retry_attempts < MAX_TRAY_RETRY_ATTEMPTS;
    if need && !app.tray_retry_running {
        unsafe {
            SetTimer(
                Some(app.msg_hwnd),
                TIMER_TRAY_RETRY,
                TIMER_TRAY_RETRY_MS,
                None,
            );
        }
        app.tray_retry_running = true;
    } else if !need && app.tray_retry_running {
        unsafe {
            let _ = KillTimer(Some(app.msg_hwnd), TIMER_TRAY_RETRY);
        }
        app.tray_retry_running = false;
    }
}

fn release_all(app: &mut App) {
    let _ = clear_pending_action(app);
    app.drag = None;
    app.overlay.hide();
    app.zone_snapped.clear();
    hooks::set_drag_active(false);
    app.dock.clear_all(true, &app.config);
    sync_watchdog_timer(app);
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_message = TASKBAR_CREATED_MSG.load(Ordering::Acquire);
    if taskbar_message != 0 && message == taskbar_message {
        // RegisterWindowMessage 广播会送达所有顶层窗口；只由主消息窗口处理一次。
        if hwnd == get_message_window() {
            handle_taskbar_created();
        }
        return LRESULT(0);
    }
    match message {
        hooks::WM_APP_WINEVENT => {
            handle_win_event(wparam.0 as u32, HWND(lparam.0 as *mut core::ffi::c_void));
            LRESULT(0)
        }
        hooks::WM_APP_DRAG_MOVE => {
            hooks::clear_drag_move_pending();
            handle_drag_move();
            LRESULT(0)
        }
        hooks::WM_APP_TOGGLE_GRID => {
            handle_toggle_grid();
            LRESULT(0)
        }
        hooks::WM_APP_WHEEL_STEP => {
            handle_wheel_step(wparam.0 != 0);
            LRESULT(0)
        }
        hooks::WM_APP_LBUTTON_UP => {
            let intercepted = wparam.0 != 0;
            if intercepted {
                let drag_hwnd =
                    with_state(|app| app.drag.as_ref().map(|session| session.hwnd)).flatten();
                finish_drag_session(None, TIMER_DELAY_FALLBACK_LBUTTONUP_MS);
                hooks::set_intercept_lbutton_up(false);
                if let Some(target) = drag_hwnd {
                    unsafe {
                        let _ = PostMessageW(Some(target), WM_CANCELMODE, WPARAM(0), LPARAM(0));
                    }
                }
            } else {
                let has_drag = with_state(|app| app.drag.is_some()).unwrap_or(false);
                if has_drag {
                    finish_drag_session(None, TIMER_DELAY_FALLBACK_LBUTTONUP_MS);
                } else {
                    with_state(|app| {
                        if !app.dock.is_empty() && app.pending.is_none() {
                            schedule_pending_action(
                                app,
                                PendingAction::PruneDisturbed,
                                TIMER_DELAY_AFTER_MOVESIZEEND_MS,
                            );
                        }
                    });
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_PENDING_ACTION => {
            execute_pending_action();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_DOCK_WATCHDOG => {
            with_state(|app| {
                let left_down =
                    (unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000) != 0;
                // active-only：只在右栈非空、用户没有拖拽且没有待执行的落位动作时，
                // 清理已关闭/隐藏/被手动挪走或改宽的停靠窗，并同步左区最大化窗口。
                if app.drag.is_none() && app.pending.is_none() && !left_down {
                    app.dock.prune_disturbed_or_dead(&app.config);
                    if !app.dock.is_empty() {
                        app.dock.sync_left_maximized(&app.config);
                    }
                }
                sync_watchdog_timer(app);
            });
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TRAY_RETRY => {
            with_state(|app| {
                let tip = format_tray_tip(
                    app.config.active_preset().map(|preset| preset.name.as_str()),
                    app.is_elevated,
                );
                if !app.tray.try_install(&tip) {
                    app.tray_retry_attempts += 1;
                }
                sync_tray_retry_timer(app);
            });
            LRESULT(0)
        }
        WM_HOTKEY => {
            handle_hotkey(wparam.0 as i32);
            LRESULT(0)
        }
        tray::WM_APP_TRAY => {
            handle_tray_message(lparam);
            LRESULT(0)
        }
        editor::WM_APP_EDITOR_APPLIED => {
            if let Some(cfg) = editor::take_applied_config() {
                with_state(|app| {
                    install_config(app, cfg);
                    let _ = app.dock.reconcile(&app.config);
                    sync_watchdog_timer(app);
                });
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY if hwnd == get_message_window() => {
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn get_message_window() -> HWND {
    APP_STATE.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|app| app.msg_hwnd)
            .unwrap_or_else(|| HWND(null_mut()))
    })
}

fn handle_win_event(event: u32, hwnd: HWND) {
    match event {
        EVENT_SYSTEM_MOVESIZESTART => start_drag_session(hwnd),
        EVENT_SYSTEM_MOVESIZEEND => {
            finish_drag_session(Some(hwnd), TIMER_DELAY_AFTER_MOVESIZEEND_MS);
        }
        EVENT_SYSTEM_FOREGROUND => {
            with_state(|app| {
                if app.drag.is_none() && app.pending.is_none() {
                    app.dock.sync_left_maximized(&app.config);
                }
            });
        }
        EVENT_OBJECT_DESTROY | EVENT_OBJECT_HIDE | EVENT_SYSTEM_MINIMIZESTART => {
            with_state(|app| {
                if app
                    .drag
                    .as_ref()
                    .is_some_and(|session| session.hwnd == hwnd)
                {
                    app.drag = None;
                    app.overlay.hide();
                    hooks::set_drag_active(false);
                }
                app.dock.on_window_closed_or_minimized(hwnd, &app.config);
                app.zone_snapped.retain(|entry| entry.hwnd != hwnd);
                sync_watchdog_timer(app);
            });
        }
        _ => {}
    }
}

fn start_drag_session(hwnd: HWND) {
    if !is_manageable_window(hwnd) || !is_caption_drag(hwnd) {
        return;
    }
    let Some(initial_visible) = get_visible_rect(hwnd) else {
        return;
    };
    with_state(|app| {
        app.overlay.hide();
        app.drag = Some(DragSession {
            hwnd,
            initial_visible,
            grid_on: false,
            hovered: None,
            dock_hover: false,
            dock_side: None,
            dock_shrink: false,
            golden_hover: false,
            golden_tier_idx: 0,
            grid_anchor: None,
        });
        hooks::set_grid_active(false);
        hooks::set_drag_active(true);
    });
}

/// 纯几何：判定松开左键时是否应拦截 `WM_LBUTTONUP` 并发送 `WM_CANCELMODE`，
/// 避免 Windows 自带的 Aero Snap / Snap Assist 抢占或弹出左半屏选窗。
fn should_intercept_release(
    dock_side: Option<DockSide>,
    grid_on: bool,
    cursor: (i32, i32),
    monitor_rect: Rect,
) -> bool {
    if dock_side.is_some() {
        return true;
    }
    if grid_on {
        let edge = 4_i32;
        return cursor.0 <= monitor_rect.left.saturating_add(edge)
            || cursor.0 >= monitor_rect.right.saturating_sub(edge + 1)
            || cursor.1 <= monitor_rect.top.saturating_add(edge);
    }
    false
}

/// 根据当前光标更新 Overlay；只在拖拽期间由低层鼠标钩子间接驱动。
fn update_drag_preview(app: &mut App, session: &mut DragSession) {
    let Some(cursor) = cursor_position() else {
        hooks::set_intercept_lbutton_up(false);
        session.hovered = None;
        session.dock_hover = false;
        session.dock_side = None;
        app.overlay.hide();
        return;
    };
    let Some(monitor) = MonitorInfo::from_point(cursor) else {
        hooks::set_intercept_lbutton_up(false);
        session.hovered = None;
        session.dock_hover = false;
        session.dock_side = None;
        app.overlay.hide();
        return;
    };

    if session.grid_on {
        hooks::set_intercept_lbutton_up(should_intercept_release(
            None,
            true,
            (cursor.x, cursor.y),
            monitor.rc_monitor,
        ));
        session.dock_hover = false;
        session.dock_side = None;
        let Some(preset) = app.config.active_preset() else {
            hooks::set_intercept_lbutton_up(false);
            session.hovered = None;
            session.golden_hover = false;
            app.overlay.hide();
            return;
        };
        // 自由公式网格只切分右栈之外的剩余左侧工作区。
        let grid_area = app.dock.effective_work_area(&monitor);
        match compute_zones(
            &preset.root,
            grid_area,
            monitor.dpi,
            app.config.zone_gap_px,
        ) {
            Ok(zones) => {
                let anchor = session.grid_anchor.unwrap_or((cursor.x, cursor.y));
                let card_rect = overlay::golden_card_rect_at(anchor, grid_area, monitor.dpi);
                let golden_hover = card_rect.contains(cursor.x, cursor.y);
                let tiers: &[f64] = if app.config.golden_center_percents.is_empty() {
                    &[61.8]
                } else {
                    &app.config.golden_center_percents
                };
                session.golden_tier_idx %= tiers.len();
                let pct_text = config::format_golden_percents(&[tiers[session.golden_tier_idx]]);
                let (preview_rect, overlay_area) = if golden_hover {
                    session.golden_hover = true;
                    session.hovered = None;
                    let bench = if app.config.golden_center_adapt_dock {
                        grid_area
                    } else {
                        monitor.rc_monitor
                    };
                    let rect = compute_golden_center_rect(
                        bench,
                        tiers[session.golden_tier_idx] / 100.0,
                    );
                    (Some(rect), bench)
                } else {
                    session.golden_hover = false;
                    let hovered = zones
                        .iter()
                        .position(|zone| zone.rect.contains(cursor.x, cursor.y));
                    session.hovered = hovered;
                    (None, grid_area)
                };
                let golden_label = if tiers.len() > 1 {
                    format!("✦ 黄金居中 · {pct_text}（滚轮切档）")
                } else {
                    format!("✦ 黄金居中 · {pct_text}")
                };
                let preset_hint = if app.config.presets.len() > 1 {
                    format!("预设：{}  ·  滚轮切换", preset.name)
                } else {
                    format!("预设：{}", preset.name)
                };
                let golden = overlay::GoldenCardOverlay {
                    card_rect,
                    hovered: golden_hover,
                    preview_rect,
                    label: golden_label,
                };
                app.overlay.show_grid(
                    overlay_area,
                    &zones,
                    session.hovered,
                    monitor.dpi,
                    &preset_hint,
                    &golden,
                );
            }
            Err(_) => {
                hooks::set_intercept_lbutton_up(false);
                session.hovered = None;
                session.golden_hover = false;
                app.overlay.hide();
            }
        }
        return;
    }

    session.hovered = None;
    session.golden_hover = false;
    session.dock_side = None;
    hooks::set_intercept_lbutton_up(false);
    if app.dock.is_docked(session.hwnd) {
        session.dock_hover = false;
        app.overlay.hide();
        return;
    }
    let right_boundary = app.dock.right_stack_left_edge(&monitor);
    let left_boundary = app.dock.left_stack_right_edge(&monitor);
    let trigger = app.config.right_edge_trigger_px.max(1);
    let inside_monitor = cursor.x >= monitor.rc_monitor.left
        && cursor.x < monitor.rc_monitor.right
        && cursor.y >= monitor.rc_monitor.top
        && cursor.y < monitor.rc_monitor.bottom;
    let matched_side = if inside_monitor
        && cursor.x >= right_boundary.saturating_sub(trigger)
        && cursor.x <= monitor.rc_monitor.right
    {
        Some((DockSide::Right, right_boundary))
    } else if inside_monitor
        && cursor.x <= left_boundary.saturating_add(trigger)
        && cursor.x >= monitor.rc_monitor.left
    {
        Some((DockSide::Left, left_boundary))
    } else {
        None
    };
    session.dock_hover = matched_side.is_some();
    if let Some((side, boundary)) = matched_side {
        session.dock_side = Some(side);
        hooks::set_intercept_lbutton_up(should_intercept_release(
            session.dock_side,
            false,
            (cursor.x, cursor.y),
            monitor.rc_monitor,
        ));
        let shrink = overlay::is_dock_shrink_half(cursor.y, monitor.rc_work);
        session.dock_shrink = shrink;
        app.overlay
            .show_dock_preview(&monitor, side, boundary, shrink);
    } else {
        hooks::set_intercept_lbutton_up(false);
        session.dock_shrink = false;
        app.overlay.hide();
    }
}

fn handle_drag_move() {
    with_state(|app| {
        let Some(mut session) = app.drag.take() else {
            app.overlay.hide();
            return;
        };
        update_drag_preview(app, &mut session);
        app.drag = Some(session);
    });
}

fn handle_toggle_grid() {
    with_state(|app| {
        let Some(mut session) = app.drag.take() else {
            return;
        };
        session.grid_on = !session.grid_on;
        session.grid_anchor = if session.grid_on {
            cursor_position().map(|p| (p.x, p.y))
        } else {
            None
        };
        session.hovered = None;
        session.dock_hover = false;
        session.dock_side = None;
        session.golden_hover = false;
        session.golden_tier_idx = 0;
        hooks::set_grid_active(session.grid_on);
        app.overlay.hide();
        update_drag_preview(app, &mut session);
        app.drag = Some(session);
    });
}

fn handle_wheel_step(forward: bool) {
    with_state(|app| {
        let Some(mut session) = app.drag.take() else {
            hooks::set_grid_active(false);
            return;
        };
        if !session.grid_on {
            app.drag = Some(session);
            return;
        }
        if session.golden_hover && app.config.golden_center_percents.len() > 1 {
            session.golden_tier_idx = step_index(
                session.golden_tier_idx,
                app.config.golden_center_percents.len(),
                forward,
            );
        } else if app.config.presets.len() > 1 {
            let next = step_index(
                app.config.active_preset_index,
                app.config.presets.len(),
                forward,
            );
            let _ = select_preset(app, next);
        }
        update_drag_preview(app, &mut session);
        app.drag = Some(session);
    });
}

fn decide_pending_action(app: &App, session: &DragSession) -> Option<PendingAction> {
    let cursor = cursor_position()?;
    let monitor = MonitorInfo::from_point(cursor)?;
    let docked = app.dock.is_docked(session.hwnd);

    if session.grid_on {
        // 与预览一致：网格只切分左右停靠栈之外的中间剩余工作区。
        let grid_area = app.dock.effective_work_area(&monitor);
        let anchor = session.grid_anchor.unwrap_or((cursor.x, cursor.y));
        let card_rect = overlay::golden_card_rect_at(anchor, grid_area, monitor.dpi);
        if card_rect.contains(cursor.x, cursor.y) || session.golden_hover {
            return Some(PendingAction::CenterGolden {
                hwnd: session.hwnd,
                tier_idx: session.golden_tier_idx,
            });
        }
        let preset = app.config.active_preset()?;
        let zones = compute_zones(
            &preset.root,
            grid_area,
            monitor.dpi,
            app.config.zone_gap_px,
        )
        .ok()?;
        let index = zones
            .iter()
            .position(|zone| zone.rect.contains(cursor.x, cursor.y))
            .or_else(|| session.hovered.filter(|&i| i < zones.len()));
        if let Some(index) = index {
            return Some(PendingAction::SnapZone {
                hwnd: session.hwnd,
                rect: zones[index].rect,
                pre_snap_rect: session.initial_visible,
            });
        }
    }

    if docked {
        let drop_rect = get_visible_rect(session.hwnd).unwrap_or(session.initial_visible);
        return Some(PendingAction::CheckUndock {
            hwnd: session.hwnd,
            drop_rect,
        });
    }

    if !session.grid_on {
        let right_boundary = app.dock.right_stack_left_edge(&monitor);
        let left_boundary = app.dock.left_stack_right_edge(&monitor);
        let trigger = app.config.right_edge_trigger_px.max(1);
        let inside_monitor = cursor.x >= monitor.rc_monitor.left
            && cursor.x < monitor.rc_monitor.right
            && cursor.y >= monitor.rc_monitor.top
            && cursor.y < monitor.rc_monitor.bottom;
        // 极小显示器上左右触发带重叠时优先右缘，与预览保持一致。
        let matched_side = if inside_monitor
            && cursor.x >= right_boundary.saturating_sub(trigger)
            && cursor.x <= monitor.rc_monitor.right
        {
            Some(DockSide::Right)
        } else if inside_monitor
            && cursor.x <= left_boundary.saturating_add(trigger)
            && cursor.x >= monitor.rc_monitor.left
        {
            Some(DockSide::Left)
        } else {
            None
        };
        if let Some(side) = matched_side {
            let shrink = overlay::is_dock_shrink_half(cursor.y, monitor.rc_work);
            return Some(PendingAction::DockSide {
                hwnd: session.hwnd,
                side,
                shrink,
            });
        }
    }

    if app.zone_snapped.iter().any(|entry| entry.hwnd == session.hwnd) {
        let drop_rect = get_visible_rect(session.hwnd).unwrap_or(session.initial_visible);
        return Some(PendingAction::CheckZoneUnsnap {
            hwnd: session.hwnd,
            drop_rect,
        });
    }
    None
}

fn finish_drag_session(expected_hwnd: Option<HWND>, delay_ms: u32) {
    hooks::set_drag_active(false);
    with_state(|app| {
        let Some(session) = app.drag.take() else {
            app.overlay.hide();
            // 若 WM_APP_LBUTTON_UP 已提前结束会话，则在真正的 EVENT_SYSTEM_MOVESIZEEND
            // 到达时刷新落点并重新计时，确保 SetWindowPos 在模态拖动退出后再执行。
            if let Some(hwnd) = expected_hwnd {
                if let Some(mut action) = app.pending {
                    if action.target_hwnd() == Some(hwnd) {
                        match &mut action {
                            PendingAction::CheckUndock { drop_rect, .. }
                            | PendingAction::CheckZoneUnsnap { drop_rect, .. } => {
                                if let Some(latest) = get_visible_rect(hwnd) {
                                    *drop_rect = latest;
                                }
                            }
                            _ => {}
                        }
                        schedule_pending_action(app, action, TIMER_DELAY_AFTER_MOVESIZEEND_MS);
                    }
                }
            }
            return;
        };
        app.overlay.hide();
        if let Some(hwnd) = expected_hwnd {
            if session.hwnd != hwnd {
                return;
            }
        }
        let Some(action) = decide_pending_action(app, &session) else {
            // 非停靠窗口未命中任何目标：仅清除状态，不干预正常落点。
            return;
        };
        schedule_pending_action(app, action, delay_ms);
    });
}

fn execute_pending_action() {
    let action = with_state(clear_pending_action).flatten();
    let Some(action) = action else {
        return;
    };
    match action {
        PendingAction::DockSide { hwnd, side, shrink } => {
            with_state(|app| {
                if app.dock.dock_window(hwnd, side, shrink, &app.config).is_ok() {
                    app.zone_snapped.retain(|entry| entry.hwnd != hwnd);
                }
                sync_watchdog_timer(app);
            });
        }
        PendingAction::SnapZone {
            hwnd,
            rect,
            pre_snap_rect,
        } => {
            let original_rect = with_state(|app| {
                let existing = app
                    .zone_snapped
                    .iter()
                    .copied()
                    .find(|entry| entry.hwnd == hwnd);
                let orig = resolve_pre_snap_original_rect(
                    existing,
                    app.dock.original_rect_of(hwnd),
                    pre_snap_rect,
                    ZONE_UNSNAP_TOLERANCE_PX,
                );
                // 拖进左侧自由公式网格：先从 left_managed 摘除，再视情况取消右栈停靠，
                // 之后才按网格矩形落位，避免被下一次 reconcile 抢回。
                app.dock.detach_left_managed(hwnd);
                if app.dock.is_docked(hwnd) {
                    app.dock
                        .undock_window(hwnd, dock::UndockRestore::None, &app.config);
                }
                sync_watchdog_timer(app);
                orig
            })
            .unwrap_or(pre_snap_rect);
            if let Some(actual) = place_window_visible(hwnd, rect) {
                with_state(|app| {
                    app.zone_snapped.retain(|entry| unsafe {
                        entry.hwnd != hwnd
                            && IsWindow(Some(entry.hwnd)).as_bool()
                            && IsWindowVisible(entry.hwnd).as_bool()
                    });
                    app.zone_snapped.push(ZoneSnappedWindow {
                        hwnd,
                        original_rect,
                        snapped_rect: actual,
                    });
                });
            }
        }
        PendingAction::CenterGolden { hwnd, tier_idx } => {
            with_state(|app| {
                apply_golden_center(app, hwnd, tier_idx, Instant::now());
            });
        }
        PendingAction::CheckUndock { hwnd, drop_rect } => {
            with_state(|app| {
                app.dock.check_drag_undock(hwnd, drop_rect, &app.config);
                sync_watchdog_timer(app);
            });
        }
        PendingAction::CheckZoneUnsnap { hwnd, drop_rect } => {
            if unsafe { IsZoomed(hwnd).as_bool() } {
                with_state(|app| {
                    app.zone_snapped.retain(|entry| entry.hwnd != hwnd);
                });
                return;
            }
            let entry = with_state(|app| {
                app.zone_snapped
                    .iter()
                    .copied()
                    .find(|entry| entry.hwnd == hwnd)
            })
            .flatten();
            let Some(entry) = entry else {
                return;
            };
            let visible = get_visible_rect(hwnd).unwrap_or(drop_rect);
            let work = MonitorInfo::from_window(hwnd)
                .map(|monitor| monitor.rc_work)
                .unwrap_or(visible);
            match resolve_zone_unsnap(entry, visible, work, ZONE_UNSNAP_TOLERANCE_PX) {
                ZoneUnsnapOutcome::KeepEntry => {}
                ZoneUnsnapOutcome::ForgetOnly => {
                    with_state(|app| {
                        app.zone_snapped.retain(|item| item.hwnd != hwnd);
                    });
                }
                ZoneUnsnapOutcome::RestoreTo(target) => {
                    with_state(|app| {
                        app.zone_snapped.retain(|item| item.hwnd != hwnd);
                    });
                    let _ = place_window_visible(hwnd, target);
                }
            }
        }
        PendingAction::PruneDisturbed => {
            with_state(|app| {
                app.dock.prune_disturbed_or_dead(&app.config);
                sync_watchdog_timer(app);
            });
        }
    }
}

fn install_config(app: &mut App, config: Config) {
    app.config = config;
    app.snap_suppressor.sync(app.config.suppress_windows_snap);
    app.hotkeys.sync_enabled(app.config.enable_hotkeys);
    let tip = format_tray_tip(
        app.config.active_preset().map(|preset| preset.name.as_str()),
        app.is_elevated,
    );
    app.tray.set_tip(&tip);
    if let Some(mut session) = app.drag.take() {
        if session.grid_on {
            update_drag_preview(app, &mut session);
        }
        app.drag = Some(session);
    }
}

fn select_preset(app: &mut App, index: usize) -> Result<(), String> {
    if index >= app.config.presets.len() {
        return Ok(());
    }
    app.config.active_preset_index = index;
    let save_result = app.config.save();
    let tip = format_tray_tip(Some(app.config.presets[index].name.as_str()), app.is_elevated);
    app.tray.set_tip(&tip);
    if let Some(mut session) = app.drag.take() {
        if session.grid_on {
            update_drag_preview(app, &mut session);
        }
        app.drag = Some(session);
    }
    save_result
}

fn handle_hotkey(id: i32) {
    let mut error: Option<String> = None;
    let mut synced_config = None;
    with_state(|app| match id {
        HOTKEY_DOCK_RIGHT_SHRINK | HOTKEY_DOCK_RIGHT_KEEP => {
            let hwnd = unsafe { GetForegroundWindow() };
            if !hwnd.0.is_null() {
                let shrink = id == HOTKEY_DOCK_RIGHT_SHRINK;
                if app.dock.side_of(hwnd) == Some(DockSide::Left) {
                    app.dock.undock_window(
                        hwnd,
                        dock::UndockRestore::FullOriginalRect,
                        &app.config,
                    );
                } else if app
                    .dock
                    .dock_window(hwnd, DockSide::Right, shrink, &app.config)
                    .is_ok()
                {
                    app.zone_snapped.retain(|entry| entry.hwnd != hwnd);
                }
                sync_watchdog_timer(app);
            }
        }
        HOTKEY_DOCK_LEFT_SHRINK | HOTKEY_DOCK_LEFT_KEEP => {
            let hwnd = unsafe { GetForegroundWindow() };
            if !hwnd.0.is_null() {
                let shrink = id == HOTKEY_DOCK_LEFT_SHRINK;
                if app.dock.side_of(hwnd) == Some(DockSide::Right) {
                    app.dock.undock_window(
                        hwnd,
                        dock::UndockRestore::FullOriginalRect,
                        &app.config,
                    );
                } else if app
                    .dock
                    .dock_window(hwnd, DockSide::Left, shrink, &app.config)
                    .is_ok()
                {
                    app.zone_snapped.retain(|entry| entry.hwnd != hwnd);
                }
                sync_watchdog_timer(app);
            }
        }
        HOTKEY_RELEASE_ALL => release_all(app),
        HOTKEY_CYCLE_PRESET => {
            let count = app.config.presets.len();
            if count > 0 {
                let next = (app.config.active_preset_index + 1) % count;
                match select_preset(app, next) {
                    Ok(()) => synced_config = Some(app.config.clone()),
                    Err(save_error) => error = Some(save_error),
                }
            }
        }
        HOTKEY_CENTER_GOLDEN => {
            let hwnd = unsafe { GetForegroundWindow() };
            if is_manageable_window(hwnd) {
                let tier_count = app.config.golden_center_percents.len().max(1);
                let now = Instant::now();
                let tier_idx = next_golden_tier(app.last_center, hwnd, now, tier_count);
                apply_golden_center(app, hwnd, tier_idx, now);
            }
        }
        _ => {}
    });
    if let Some(cfg) = synced_config {
        editor::sync_external_config(&cfg);
    }
    if let Some(message) = error {
        tray::show_error(HWND(null_mut()), &message);
    }
}

fn handle_tray_message(lparam: LPARAM) {
    let mouse_event = (lparam.0 as u32) & 0xffff;
    if mouse_event == WM_LBUTTONDBLCLK {
        handle_tray_command(tray::TrayCommand::OpenEditor);
        return;
    }
    if mouse_event != WM_RBUTTONUP && mouse_event != WM_CONTEXTMENU {
        return;
    }
    let Some((names, active, hotkeys_enabled, is_elevated)) = with_state(|app| {
        (
            app.config
                .presets
                .iter()
                .map(|preset| preset.name.clone())
                .collect::<Vec<_>>(),
            app.config.active_preset_index,
            app.config.enable_hotkeys,
            app.is_elevated,
        )
    }) else {
        return;
    };
    let owner = get_message_window();
    if let Some(command) =
        tray::show_context_menu(owner, &names, active, hotkeys_enabled, is_elevated)
    {
        handle_tray_command(command);
    }
}

fn handle_tray_command(command: tray::TrayCommand) {
    let mut error: Option<String> = None;
    match command {
        tray::TrayCommand::SelectPreset(index) => {
            let result = with_state(|app| select_preset(app, index).map(|()| app.config.clone()));
            match result {
                Some(Ok(cfg)) => editor::sync_external_config(&cfg),
                Some(Err(save_error)) => error = Some(save_error),
                None => {}
            }
        }
        tray::TrayCommand::OpenEditor => {
            let params = with_state(|app| (app.hinstance, app.msg_hwnd, app.config.clone()));
            if let Some((hinstance, msg_hwnd, config)) = params {
                if let Err(open_err) = editor::open_or_focus(hinstance, msg_hwnd, &config) {
                    error = Some(open_err);
                }
            }
        }
        tray::TrayCommand::OpenConfig => {
            if !Config::config_path().exists() {
                if let Some(Err(save_error)) = with_state(|app| app.config.save()) {
                    error = Some(save_error);
                }
            }
            if error.is_none() {
                if let Err(open_error) = tray::open_config_file(&Config::config_path()) {
                    error = Some(open_error);
                }
            }
        }
        tray::TrayCommand::ReloadConfig => match Config::load() {
            Ok(config) => {
                let cfg = with_state(|app| {
                    install_config(app, config);
                    app.config.clone()
                });
                if let Some(cfg) = cfg {
                    editor::sync_external_config(&cfg);
                }
            }
            Err(load_error) => {
                error = Some(format!("重新加载失败，当前运行配置未变：\n{load_error}"));
            }
        },
        tray::TrayCommand::ToggleHotkeys => {
            let result = with_state(|app| {
                let next = !app.config.enable_hotkeys;
                app.config.enable_hotkeys = next;
                app.hotkeys.sync_enabled(next);
                let save_res = app.config.save();
                (next, save_res)
            });
            if let Some((next, save_res)) = result {
                editor::sync_external_enable_hotkeys(next);
                if let Err(save_err) = save_res {
                    error = Some(save_err);
                }
            }
        }
        tray::TrayCommand::ReleaseAll => {
            with_state(|app| release_all(app));
        }
        tray::TrayCommand::ShowHelp => {
            tray::show_help_nonblocking();
        }
        tray::TrayCommand::RestartAsAdmin => match tray::relaunch_as_admin() {
            Ok(true) => {
                with_state(|app| {
                    let _ = clear_pending_action(app);
                });
                unsafe {
                    PostQuitMessage(0);
                }
            }
            Ok(false) => {}
            Err(err) => {
                error = Some(err);
            }
        },
        tray::TrayCommand::Exit => {
            with_state(|app| {
                let _ = clear_pending_action(app);
            });
            unsafe {
                PostQuitMessage(0);
            }
        }
    }
    if let Some(message) = error {
        tray::show_error(HWND(null_mut()), &message);
    }
}

fn handle_taskbar_created() {
    with_state(|app| {
        let tip = format_tray_tip(
            app.config.active_preset().map(|preset| preset.name.as_str()),
            app.is_elevated,
        );
        app.tray_retry_attempts = 0;
        let _ = app.tray.reinstall(&tip);
        sync_tray_retry_timer(app);
        // 任务栏重建后实时读取最新工作区并重新渲染最终态。
        let _ = app.dock.reconcile(&app.config);
        sync_watchdog_timer(app);
    });
}

#[cfg(test)]
mod tests {
    use super::{
        resolve_pre_snap_original_rect, resolve_zone_unsnap, should_intercept_release,
        take_pending, PendingAction, ZoneSnappedWindow, ZoneUnsnapOutcome,
    };
    use crate::dock::DockSide;
    use crate::layout::Rect;
    use windows::Win32::Foundation::HWND;

    #[test]
    fn pending_action_target_hwnd_and_single_take() {
        let hwnd = HWND(42 as *mut core::ffi::c_void);
        let rect = Rect::new(0, 0, 1280, 1528);
        let pre = Rect::new(200, 120, 1000, 920);

        assert_eq!(
            PendingAction::DockSide {
                hwnd,
                side: crate::dock::DockSide::Right,
                shrink: false
            }
            .target_hwnd(),
            Some(hwnd)
        );
        assert_eq!(
            PendingAction::SnapZone {
                hwnd,
                rect,
                pre_snap_rect: pre
            }
            .target_hwnd(),
            Some(hwnd)
        );
        assert_eq!(
            PendingAction::CheckUndock {
                hwnd,
                drop_rect: rect
            }
            .target_hwnd(),
            Some(hwnd)
        );
        assert_eq!(
            PendingAction::CheckZoneUnsnap {
                hwnd,
                drop_rect: rect
            }
            .target_hwnd(),
            Some(hwnd)
        );
        assert_eq!(PendingAction::PruneDisturbed.target_hwnd(), None);

        let mut slot = Some(PendingAction::SnapZone {
            hwnd,
            rect,
            pre_snap_rect: pre,
        });
        let first = take_pending(&mut slot);
        assert!(matches!(
            first,
            Some(PendingAction::SnapZone { hwnd: h, rect: r, pre_snap_rect: p })
                if h == hwnd && r == rect && p == pre
        ));
        assert!(take_pending(&mut slot).is_none());
    }

    #[test]
    fn zone_unsnap_restores_on_drag_out_and_keeps_or_forgets_otherwise() {
        let hwnd = HWND(7 as *mut core::ffi::c_void);
        let work = Rect::new(0, 0, 2560, 1528);
        let orig = Rect::new(100, 80, 900, 1080); // 800x1000
        let snapped = Rect::new(0, 0, 1280, 1528);
        let entry = ZoneSnappedWindow {
            hwnd,
            original_rect: orig,
            snapped_rect: snapped,
        };

        // 平移拖出分区（宽高不变）：在松手左上角恢复吸附前宽高。
        let dropped = Rect::new(500, 200, 1780, 1728);
        assert_eq!(
            resolve_zone_unsnap(entry, dropped, work, 30),
            ZoneUnsnapOutcome::RestoreTo(Rect::new(500, 200, 1300, 1200))
        );

        // 轻微误碰（<= 30px）：保留记录，不动窗口。
        let nudged = Rect::new(20, 15, 1300, 1543);
        assert_eq!(
            resolve_zone_unsnap(entry, nudged, work, 30),
            ZoneUnsnapOutcome::KeepEntry
        );

        // 拉边框改宽（宽度变化 > 30px）：忘掉记录，保留用户新尺寸。
        let widened = Rect::new(0, 0, 1400, 1528);
        assert_eq!(
            resolve_zone_unsnap(entry, widened, work, 30),
            ZoneUnsnapOutcome::ForgetOnly
        );

        // 仅改高度（高度变化 > 30px）：忘掉记录，保留用户新尺寸。
        let shortened = Rect::new(0, 0, 1280, 1200);
        assert_eq!(
            resolve_zone_unsnap(entry, shortened, work, 30),
            ZoneUnsnapOutcome::ForgetOnly
        );
    }

    #[test]
    fn resolve_pre_snap_preserves_original_across_zones_and_from_dock() {
        let hwnd = HWND(9 as *mut core::ffi::c_void);
        let true_orig = Rect::new(120, 90, 920, 890); // 800x800
        let zone1 = Rect::new(0, 0, 1280, 1528);
        let zone_entry = ZoneSnappedWindow {
            hwnd,
            original_rect: true_orig,
            snapped_rect: zone1,
        };

        // 直接从 Zone 1 拖到 Zone 2：保留 true_orig。
        assert_eq!(
            resolve_pre_snap_original_rect(Some(zone_entry), None, zone1, 30),
            true_orig
        );

        // 从右侧停靠窗直接拖进 Zone：优先使用停靠前的原始尺寸。
        let docked_orig = Rect::new(300, 150, 1100, 950);
        let docked_cur = Rect::new(2091, 0, 2560, 1528);
        assert_eq!(
            resolve_pre_snap_original_rect(Some(zone_entry), Some(docked_orig), docked_cur, 30),
            docked_orig
        );

        // 若用户之前手动改过尺寸再重新拖入 Zone：以当前拖前尺寸为新的 original_rect。
        let resized = Rect::new(100, 100, 1100, 900); // 1000x800 != 1280x1528
        assert_eq!(
            resolve_pre_snap_original_rect(Some(zone_entry), None, resized, 30),
            resized
        );

        // 全新窗口首次拖入 Zone：记录 initial_visible。
        assert_eq!(
            resolve_pre_snap_original_rect(None, None, resized, 30),
            resized
        );
    }

    #[test]
    fn golden_center_tier_cycles_within_window_and_resets_otherwise() {
        let hwnd_a = HWND(1 as *mut core::ffi::c_void);
        let hwnd_b = HWND(2 as *mut core::ffi::c_void);
        let t0 = std::time::Instant::now();
        let within = t0 + std::time::Duration::from_secs(2);
        let expired = t0 + std::time::Duration::from_secs(4);

        assert_eq!(super::next_golden_tier(None, hwnd_a, t0, 3), 0);
        assert_eq!(super::next_golden_tier(Some((hwnd_a, 0, t0)), hwnd_a, within, 3), 1);
        assert_eq!(super::next_golden_tier(Some((hwnd_a, 1, t0)), hwnd_a, within, 3), 2);
        assert_eq!(super::next_golden_tier(Some((hwnd_a, 2, t0)), hwnd_a, within, 3), 0);
        // 换了窗口或超过 3 秒：重置回第 0 档（宽 70%）。
        assert_eq!(super::next_golden_tier(Some((hwnd_a, 1, t0)), hwnd_b, within, 3), 0);
        assert_eq!(super::next_golden_tier(Some((hwnd_a, 1, t0)), hwnd_a, expired, 3), 0);
    }

    #[test]
    fn step_index_wraps_both_directions_and_tray_tip_marks_admin() {
        assert_eq!(super::step_index(0, 3, true), 1);
        assert_eq!(super::step_index(2, 3, true), 0);
        assert_eq!(super::step_index(0, 3, false), 2);
        assert_eq!(super::step_index(1, 3, false), 0);
        assert_eq!(super::step_index(0, 0, true), 0);

        assert_eq!(
            super::format_tray_tip(Some("默认"), false),
            "ZoneDock — 布局：默认"
        );
        assert_eq!(
            super::format_tray_tip(Some("默认"), true),
            "ZoneDock [管理员] — 布局：默认"
        );
    }

    #[test]
    fn stage3_hotkey_ids_match_spec_and_are_unique() {
        let ids = [
            super::HOTKEY_DOCK_RIGHT_SHRINK,
            super::HOTKEY_DOCK_RIGHT_KEEP,
            super::HOTKEY_DOCK_LEFT_SHRINK,
            super::HOTKEY_RELEASE_ALL,
            super::HOTKEY_CYCLE_PRESET,
            super::HOTKEY_CENTER_GOLDEN,
            super::HOTKEY_DOCK_LEFT_KEEP,
        ];
        assert_eq!(ids, [101, 102, 103, 104, 105, 106, 107]);
        for (index, id) in ids.iter().enumerate() {
            assert!(!ids[index + 1..].contains(id), "duplicate hotkey id {id}");
        }
    }

    #[test]
    fn hotkeys_start_unregistered_when_disabled() {
        let hotkeys = super::Hotkeys::new(HWND(std::ptr::null_mut()), false);
        assert!(hotkeys.registered.is_empty());
    }

    #[test]
    fn intercept_release_guards_edge_dock_and_grid_edges() {
        let monitor = Rect::new(-1920, 0, 0, 1080);
        assert!(should_intercept_release(Some(DockSide::Right), false, (0, 500), monitor));
        assert!(should_intercept_release(Some(DockSide::Left), true, (-900, 500), monitor));
        assert!(!should_intercept_release(None, false, (-1, 500), monitor));

        assert!(should_intercept_release(None, true, (-1916, 500), monitor));
        assert!(should_intercept_release(None, true, (-4, 500), monitor));
        assert!(should_intercept_release(None, true, (-900, 4), monitor));
        assert!(should_intercept_release(None, true, (-1920, 500), monitor));
        assert!(should_intercept_release(None, true, (-900, 0), monitor));
        assert!(!should_intercept_release(None, true, (-1915, 500), monitor));
        assert!(should_intercept_release(None, true, (-5, 500), monitor));
        assert!(!should_intercept_release(None, true, (-6, 500), monitor));
        assert!(!should_intercept_release(None, true, (-900, 5), monitor));
        assert!(!should_intercept_release(None, true, (-900, 500), monitor));
        assert!(!should_intercept_release(None, true, (-900, 1079), monitor));
    }
}
