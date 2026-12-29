//! 全局事件钩子：WinEvent（主线程）与 WH_MOUSE_LL（只做原子读 + PostMessage）。

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, PostMessageW, SetWindowsHookExW, UnhookWindowsHookEx, CHILDID_SELF,
    EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZESTART,
    EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART, HHOOK, MSLLHOOKSTRUCT, OBJID_WINDOW,
    WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP,
};

pub const WM_APP_DRAG_MOVE: u32 = WM_APP + 2;
pub const WM_APP_TOGGLE_GRID: u32 = WM_APP + 3;
pub const WM_APP_LBUTTON_UP: u32 = WM_APP + 4;
pub const WM_APP_WHEEL_STEP: u32 = WM_APP + 5;
pub const WM_APP_WINEVENT: u32 = WM_APP + 10;

static MESSAGE_HWND: AtomicIsize = AtomicIsize::new(0);
static IS_DRAGGING_WINDOW: AtomicBool = AtomicBool::new(false);
static IS_GRID_ACTIVE: AtomicBool = AtomicBool::new(false);
static HAS_DOCKED_WINDOWS: AtomicBool = AtomicBool::new(false);
static DRAG_MOVE_PENDING: AtomicBool = AtomicBool::new(false);
static SWALLOW_NEXT_RBUTTONUP: AtomicBool = AtomicBool::new(false);
static INTERCEPT_LBUTTON_UP: AtomicBool = AtomicBool::new(false);

pub struct Hooks {
    win_events: Vec<isize>,
    mouse: Option<isize>,
}

impl Hooks {
    pub fn install(hinstance: HINSTANCE, message_hwnd: HWND) -> Result<Self, String> {
        if message_hwnd.0.is_null() {
            return Err("消息窗口句柄为空，无法安装钩子".to_string());
        }
        MESSAGE_HWND.store(message_hwnd.0 as isize, Ordering::Release);
        DRAG_MOVE_PENDING.store(false, Ordering::Release);
        SWALLOW_NEXT_RBUTTONUP.store(false, Ordering::Release);
        INTERCEPT_LBUTTON_UP.store(false, Ordering::Release);

        let event_pairs = [
            (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZESTART),
            (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_DESTROY),
            (EVENT_OBJECT_HIDE, EVENT_OBJECT_HIDE),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZESTART),
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        ];
        let mut win_events = Vec::with_capacity(event_pairs.len());
        for (event_min, event_max) in event_pairs {
            let hook = unsafe {
                SetWinEventHook(
                    event_min,
                    event_max,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            if hook.0.is_null() {
                let mut hooks = Self {
                    win_events,
                    mouse: None,
                };
                hooks.unhook_partial();
                return Err("SetWinEventHook 安装失败".to_string());
            }
            win_events.push(hook.0 as isize);
        }

        let mouse = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(hinstance), 0) };
        let mouse = match mouse {
            Ok(hook) => hook,
            Err(error) => {
                let mut hooks = Self {
                    win_events,
                    mouse: None,
                };
                hooks.unhook_partial();
                return Err(format!("WH_MOUSE_LL 安装失败：{error}"));
            }
        };
        Ok(Self {
            win_events,
            mouse: Some(mouse.0 as isize),
        })
    }

    fn unhook_partial(&mut self) {
        for raw in self.win_events.drain(..) {
            unsafe {
                let _ = UnhookWinEvent(HWINEVENTHOOK(raw as *mut core::ffi::c_void));
            }
        }
        if let Some(raw) = self.mouse.take() {
            unsafe {
                let _ = UnhookWindowsHookEx(HHOOK(raw as *mut core::ffi::c_void));
            }
        }
        IS_DRAGGING_WINDOW.store(false, Ordering::Release);
        IS_GRID_ACTIVE.store(false, Ordering::Release);
        HAS_DOCKED_WINDOWS.store(false, Ordering::Release);
        DRAG_MOVE_PENDING.store(false, Ordering::Release);
        SWALLOW_NEXT_RBUTTONUP.store(false, Ordering::Release);
        INTERCEPT_LBUTTON_UP.store(false, Ordering::Release);
        MESSAGE_HWND.store(0, Ordering::Release);
    }

}

impl Drop for Hooks {
    fn drop(&mut self) {
        self.unhook_partial();
    }
}

pub fn set_drag_active(active: bool) {
    IS_DRAGGING_WINDOW.store(active, Ordering::Release);
    if !active {
        IS_GRID_ACTIVE.store(false, Ordering::Release);
        DRAG_MOVE_PENDING.store(false, Ordering::Release);
        INTERCEPT_LBUTTON_UP.store(false, Ordering::Release);
    }
}

pub fn set_intercept_lbutton_up(intercept: bool) {
    INTERCEPT_LBUTTON_UP.store(intercept, Ordering::Release);
}

pub fn set_grid_active(active: bool) {
    IS_GRID_ACTIVE.store(active, Ordering::Release);
}

pub fn set_has_docked(has: bool) {
    HAS_DOCKED_WINDOWS.store(has, Ordering::Release);
}

pub fn clear_drag_move_pending() {
    DRAG_MOVE_PENDING.store(false, Ordering::Release);
}

fn message_hwnd() -> Option<HWND> {
    let raw = MESSAGE_HWND.load(Ordering::Acquire);
    if raw == 0 {
        None
    } else {
        Some(HWND(raw as *mut core::ffi::c_void))
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if hwnd.0.is_null() {
        return;
    }
    if (event == EVENT_OBJECT_DESTROY || event == EVENT_OBJECT_HIDE)
        && (id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32)
    {
        return;
    }
    if let Some(message_hwnd) = message_hwnd() {
        let _ = PostMessageW(
            Some(message_hwnd),
            WM_APP_WINEVENT,
            WPARAM(event as usize),
            LPARAM(hwnd.0 as isize),
        );
    }
}

unsafe extern "system" fn mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 {
        let message = wparam.0 as u32;
        match message {
            WM_RBUTTONDOWN => {
                let dragging = IS_DRAGGING_WINDOW.load(Ordering::Acquire);
                let left_down =
                    (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0;
                if dragging && left_down {
                    SWALLOW_NEXT_RBUTTONUP.store(true, Ordering::Release);
                    if let Some(hwnd) = message_hwnd() {
                        let _ = PostMessageW(Some(hwnd), WM_APP_TOGGLE_GRID, WPARAM(0), LPARAM(0));
                    }
                    return LRESULT(1);
                }
            }
            WM_RBUTTONUP => {
                if SWALLOW_NEXT_RBUTTONUP.swap(false, Ordering::AcqRel) {
                    return LRESULT(1);
                }
            }
            WM_LBUTTONUP => {
                if IS_DRAGGING_WINDOW.load(Ordering::Acquire)
                    && INTERCEPT_LBUTTON_UP.swap(false, Ordering::AcqRel)
                {
                    if let Some(hwnd) = message_hwnd() {
                        let _ = PostMessageW(Some(hwnd), WM_APP_LBUTTON_UP, WPARAM(1), LPARAM(0));
                    }
                    return LRESULT(1);
                }
                if IS_DRAGGING_WINDOW.load(Ordering::Acquire)
                    || HAS_DOCKED_WINDOWS.load(Ordering::Acquire)
                {
                    if let Some(hwnd) = message_hwnd() {
                        let _ = PostMessageW(Some(hwnd), WM_APP_LBUTTON_UP, WPARAM(0), LPARAM(0));
                    }
                }
            }
            WM_MOUSEWHEEL => {
                if IS_DRAGGING_WINDOW.load(Ordering::Acquire)
                    && IS_GRID_ACTIVE.load(Ordering::Acquire)
                {
                    let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
                    let delta = ((info.mouseData >> 16) & 0xffff) as u16 as i16;
                    if delta != 0 {
                        if let Some(hwnd) = message_hwnd() {
                            let forward = usize::from(delta < 0);
                            let _ = PostMessageW(
                                Some(hwnd),
                                WM_APP_WHEEL_STEP,
                                WPARAM(forward),
                                LPARAM(0),
                            );
                        }
                    }
                    return LRESULT(1);
                }
            }
            WM_MOUSEMOVE => {
                if IS_DRAGGING_WINDOW.load(Ordering::Acquire)
                    && !DRAG_MOVE_PENDING.swap(true, Ordering::AcqRel)
                {
                    let posted = message_hwnd().is_some_and(|hwnd| {
                        PostMessageW(Some(hwnd), WM_APP_DRAG_MOVE, WPARAM(0), LPARAM(0)).is_ok()
                    });
                    if !posted {
                        DRAG_MOVE_PENDING.store(false, Ordering::Release);
                    }
                }
            }
            _ => {}
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}
