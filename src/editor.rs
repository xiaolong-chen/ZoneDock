//! 按需创建的纯 Rust + Win32 可视化布局编辑器。
//!
//! 独立 `thread_local!` 状态，绝不借用 `main.rs` 的 `APP_STATE`，避免 `CreateWindowExW` /
//! `SendMessageW` 回调重入导致 `RefCell` 重复借用。保存时通过 `PostMessageW` 通知主消息窗口，
//! 由主线程调用 [`take_applied_config`] 接管并热重载。

use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::ptr::null_mut;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, FrameRect,
    InvalidateRect, LineTo, MoveToEx, RedrawWindow, RoundRect, SelectObject, SetBkColor, SetBkMode,
    SetTextColor, ANTIALIASED_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_NORMAL,
    FW_SEMIBOLD, HBRUSH, HDC, HFONT, HGDIOBJ, OPAQUE, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID,
    RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE, RDW_UPDATENOW, SRCCOPY, TRANSPARENT,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetParent, GetSystemMetrics,
    GetWindow, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, IsWindow, LoadCursorW,
    MessageBoxW, PostMessageW, RegisterClassExW, SendMessageW, SetCursor, SetForegroundWindow,
    SetWindowPos, SetWindowTextW, ShowWindow, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_PUSHBUTTON,
    CBS_DROPDOWNLIST, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT, CB_SETCURSEL, CBN_SELCHANGE,
    CS_HREDRAW, CS_VREDRAW, EN_CHANGE, ES_AUTOHSCROLL, ES_NUMBER, GW_CHILD, GW_HWNDNEXT, HICON,
    HMENU, ICON_BIG, ICON_SMALL, IDC_ARROW, IDC_HAND, IDC_SIZENS, IDC_SIZEWE, MB_ICONERROR,
    MB_ICONQUESTION, MB_OK, MB_SETFOREGROUND, MB_YESNO, MINMAXINFO, SB_LINEDOWN, SB_LINEUP,
    SB_PAGEDOWN, SB_PAGEUP, SB_THUMBPOSITION, SB_THUMBTRACK, SB_VERT, SCROLLINFO, SIF_PAGE, SIF_POS,
    SIF_RANGE, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SW_HIDE, SW_RESTORE, SW_SHOW,
    SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOREDRAW, SWP_NOZORDER, WM_APP, WM_CANCELMODE,
    WM_CAPTURECHANGED, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC,
    WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_GETMINMAXINFO, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SETCURSOR, WM_SETFONT, WM_SETICON, WM_SIZE, WM_VSCROLL,
    WNDCLASSEXW, WNDCLASS_STYLES, WS_BORDER, WS_CHILD, WS_CLIPCHILDREN, WS_EX_CLIENTEDGE,
    WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

use crate::autostart::{self, AutostartError, AutostartMode, AutostartStatus};
use crate::config::{
    format_golden_percents, parse_golden_percents, Config, LayoutPreset, HARD_MAX_DOCK_RATIO,
};
use crate::layout::editor_ops::{
    add_sibling_zone, compute_editor_geometry, delete_zone, drag_divider, equalize_siblings,
    first_zone_path, set_zone_label, set_zone_size, split_zone, EditorDivider, EditorZoneRect,
    ZonePath,
};
use crate::layout::expr::parse_size;
use crate::layout::tree::{Direction, LayoutNode};
use crate::layout::Rect;
use crate::tray::{self, to_wide};
use crate::win32::MonitorInfo;

pub const WM_APP_EDITOR_APPLIED: u32 = WM_APP + 20;

const EDITOR_CLASS: PCWSTR = w!("ZoneDockEditor");
const CANVAS_CLASS: PCWSTR = w!("ZoneDockEditorCanvas");
const PANEL_CLASS: PCWSTR = w!("ZoneDockEditorPanel");
const WINDOW_TITLE: PCWSTR = w!("ZoneDock — 可视化布局编辑器");

const BST_CHECKED: usize = 1;
const BST_UNCHECKED: usize = 0;
const BN_CLICKED: u16 = 0;
const IDYES: i32 = 6;

// 控件 ID
const ID_PRESET_COMBO: i32 = 1001;
const ID_PRESET_NAME: i32 = 1002;
const ID_BTN_NEW_PRESET: i32 = 1003;
const ID_BTN_DUP_PRESET: i32 = 1004;
const ID_BTN_DEL_PRESET: i32 = 1005;

const ID_CANVAS: i32 = 1010;
const ID_TAB_ZONE: i32 = 1015;
const ID_TAB_GLOBAL: i32 = 1016;

const ID_LBL_ZONE_INFO: i32 = 1020;
const ID_EDIT_FORMULA: i32 = 1021;
const ID_LBL_FORMULA_ERR: i32 = 1022;
const ID_EDIT_LABEL: i32 = 1023;

const ID_BTN_SPLIT_V: i32 = 1030;
const ID_BTN_SPLIT_H: i32 = 1031;
const ID_BTN_EQUALIZE: i32 = 1033;
const ID_BTN_ADD_SIBLING: i32 = 1034;
const ID_BTN_DELETE_ZONE: i32 = 1035;

const FORMULA_GUIDE_TEXT: &str = "30 = 占30% · 50/3 = 50%分3份 · 469px = 固定像素 · auto = 填满剩余";
const GOLDEN_GUIDE_TEXT: &str = "填数字，多档用逗号隔开（如 61.8 或 61.8, 70, 80）";

const ID_EDIT_GAP: i32 = 1040;
const ID_EDIT_MAX_RATIO: i32 = 1041;
const ID_CHK_FILL_HEIGHT: i32 = 1042;
const ID_EDIT_GOLDEN_TIERS: i32 = 1043;
const ID_CHK_GOLDEN_ADAPT: i32 = 1044;
const ID_CHK_ENABLE_HOTKEYS: i32 = 1045;
const ID_CHK_SUPPRESS_SNAP: i32 = 1046;
const ID_CHK_AUTOSTART: i32 = 1047;
const ID_CHK_AUTOSTART_ADMIN: i32 = 1048;
const ID_LBL_AUTOSTART_HINT: i32 = 1049;

const ID_LBL_STATUS: i32 = 1050;
const ID_BTN_APPLY: i32 = 1051;
const ID_BTN_REVERT: i32 = 1052;
const ID_BTN_CLOSE: i32 = 1053;

// 配色（深石板 + 亮蓝强调）
const COL_BG: COLORREF = rgb(15, 23, 42); // #0F172A
const COL_PANEL: COLORREF = rgb(30, 41, 59); // #1E293B
const COL_ZONE_FILL: COLORREF = rgb(30, 41, 59); // #1E293B
const COL_ZONE_HOVER: COLORREF = rgb(51, 65, 85); // #334155
const COL_ZONE_SEL_FILL: COLORREF = rgb(14, 165, 233); // #0EA5E9
const COL_ZONE_BORDER: COLORREF = rgb(100, 116, 139); // #64748B
const COL_ZONE_SEL_BORDER: COLORREF = rgb(103, 232, 249); // #67E8F9
const COL_DESKTOP_FRAME: COLORREF = rgb(2, 6, 23); // #020617
const COL_TASKBAR: COLORREF = rgb(17, 24, 39); // #111827
const COL_TEXT: COLORREF = rgb(241, 245, 249); // #F1F5F9
const COL_TEXT_MUTED: COLORREF = rgb(148, 163, 184); // #94A3B8
const COL_ERR: COLORREF = rgb(248, 113, 113); // #F87171
const COL_OK: COLORREF = rgb(52, 211, 153); // #34D399
const COL_WARN: COLORREF = rgb(251, 191, 36); // #FBBF24

// `SetScrollInfo` / `ShowScrollBar` 属于 Win32_UI_Controls；本工程未启用该 feature 且禁止改
// Cargo.toml，因此直接链接 user32 的同名导出函数，保持零新增依赖与动态滚动条能力。
#[link(name = "user32")]
extern "system" {
    #[link_name = "SetScrollInfo"]
    fn raw_set_scroll_info(
        hwnd: HWND,
        nbar: i32,
        lpsi: *const SCROLLINFO,
        redraw: i32,
    ) -> i32;
    #[link_name = "ShowScrollBar"]
    fn raw_show_scroll_bar(hwnd: HWND, wbar: i32, bshow: i32) -> i32;
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

#[derive(Clone, Copy)]
struct EditorTheme {
    brush_bg: isize,
    brush_panel: isize,
    lbl_formula_err: isize,
    formula_has_error: bool,
    lbl_golden_hint: isize,
    golden_has_error: bool,
    hint_labels: [isize; 6],
    lbl_autostart_hint: isize,
    autostart_tone: StatusTone,
    lbl_status: isize,
    status_tone: StatusTone,
}

impl EditorTheme {
    const fn empty() -> Self {
        Self {
            brush_bg: 0,
            brush_panel: 0,
            lbl_formula_err: 0,
            formula_has_error: false,
            lbl_golden_hint: 0,
            golden_has_error: false,
            hint_labels: [0; 6],
            lbl_autostart_hint: 0,
            autostart_tone: StatusTone::Normal,
            lbl_status: 0,
            status_tone: StatusTone::Normal,
        }
    }
}

thread_local! {
    static EDITOR_STATE: RefCell<Option<EditorState>> = const { RefCell::new(None) };
    static EDITOR_THEME: Cell<EditorTheme> = const { Cell::new(EditorTheme::empty()) };
    static APPLIED_CONFIG: RefCell<Option<Config>> = const { RefCell::new(None) };
    static CLASSES_REGISTERED: RefCell<bool> = const { RefCell::new(false) };
}

fn publish_theme(st: &EditorState) {
    EDITOR_THEME.with(|cell| {
        cell.set(EditorTheme {
            brush_bg: st.brush_bg.0 as isize,
            brush_panel: st.brush_panel.0 as isize,
            lbl_formula_err: st.controls.lbl_formula_err.0 as isize,
            formula_has_error: st.formula_error.is_some(),
            lbl_golden_hint: st.controls.lbl_golden_hint.0 as isize,
            golden_has_error: st.golden_error.is_some(),
            hint_labels: [
                st.controls.lbl_gap_hint.0 as isize,
                st.controls.lbl_ratio_hint.0 as isize,
                st.controls.lbl_fill_hint.0 as isize,
                st.controls.lbl_golden_adapt_hint.0 as isize,
                st.controls.lbl_hotkeys_hint.0 as isize,
                st.controls.lbl_suppress_snap_hint.0 as isize,
            ],
            lbl_autostart_hint: st.controls.lbl_autostart_hint.0 as isize,
            autostart_tone: st.autostart_tone,
            lbl_status: st.controls.lbl_status.0 as isize,
            status_tone: st.status_tone,
        });
    });
}

fn clear_theme() {
    EDITOR_THEME.with(|cell| cell.set(EditorTheme::empty()));
}

/// 可重入安全的独占访问：先 `.take()` 释放 `RefCell` 借用，执行完毕再放回并同步主题快照。
/// 这样 `SetWindowPos` / `SetWindowTextW` / `SendMessageW` 同步重入 `wndproc` 时绝不会 panic。
fn with_editor_mut<R>(f: impl FnOnce(&mut EditorState) -> R) -> Option<R> {
    let mut state = EDITOR_STATE.with(|cell| cell.try_borrow_mut().ok()?.take())?;
    let result = f(&mut state);
    publish_theme(&state);
    EDITOR_STATE.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = Some(state);
        } else {
            state.free_gdi();
        }
    });
    Some(result)
}

#[derive(Debug, Clone)]
struct DragDividerState {
    split_path: ZonePath,
    direction: Direction,
    left_index: usize,
    pair_start_px: i32,
    pair_span_px: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusTone {
    Normal,
    Dirty,
    Ok,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorTab {
    Zone,
    Global,
}

/// 纯几何：根据内容高度与视口高度计算裁剪滚动条的 `(clamped_scroll, max_scroll)`。
fn compute_panel_scroll(content_h: i32, viewport_h: i32, current_scroll: i32) -> (i32, i32) {
    let max_scroll = content_h.saturating_sub(viewport_h.max(0)).max(0);
    let clamped = current_scroll.clamp(0, max_scroll);
    (clamped, max_scroll)
}

fn merge_external_config(
    saved: &mut Config,
    draft: &mut Config,
    dirty: bool,
    incoming: &Config,
) -> bool {
    *saved = incoming.clone();
    if !dirty {
        *draft = incoming.clone();
        true
    } else {
        false
    }
}

struct EditorControls {
    preset_combo: HWND,
    preset_name: HWND,
    btn_new: HWND,
    btn_dup: HWND,
    btn_del: HWND,
    canvas: HWND,
    tab_zone: HWND,
    tab_global: HWND,
    panel: HWND,

    lbl_preset_title: HWND,
    lbl_name_title: HWND,
    lbl_zone_info: HWND,
    lbl_formula_title: HWND,
    edit_formula: HWND,
    lbl_formula_err: HWND,
    lbl_label_title: HWND,
    edit_label: HWND,

    btn_split_v: HWND,
    btn_split_h: HWND,
    btn_equalize: HWND,
    btn_add_sibling: HWND,
    btn_del_zone: HWND,

    lbl_global_title: HWND,
    lbl_gap_title: HWND,
    lbl_gap_hint: HWND,
    edit_gap: HWND,
    lbl_ratio_title: HWND,
    lbl_ratio_hint: HWND,
    edit_max_ratio: HWND,
    chk_fill_height: HWND,
    lbl_fill_hint: HWND,
    lbl_golden_title: HWND,
    edit_golden_tiers: HWND,
    lbl_golden_hint: HWND,
    chk_golden_adapt: HWND,
    lbl_golden_adapt_hint: HWND,
    chk_enable_hotkeys: HWND,
    lbl_hotkeys_hint: HWND,
    chk_suppress_snap: HWND,
    lbl_suppress_snap_hint: HWND,
    chk_autostart: HWND,
    chk_autostart_admin: HWND,
    lbl_autostart_hint: HWND,

    lbl_status: HWND,
    btn_apply: HWND,
    btn_revert: HWND,
    btn_close: HWND,
}

struct EditorState {
    hwnd: HWND,
    msg_hwnd: HWND,
    dpi: i32,
    font: HFONT,
    font_bold: HFONT,
    font_small: HFONT,
    brush_bg: HBRUSH,
    brush_panel: HBRUSH,
    controls: EditorControls,

    /// 已保存的基线配置（用于“还原已保存”和未保存判定）。
    saved_config: Config,
    /// 当前编辑中的草稿配置。
    draft: Config,
    selected_path: ZonePath,
    dirty: bool,
    syncing_controls: bool,
    formula_error: Option<String>,
    golden_error: Option<String>,
    status_text: String,
    status_tone: StatusTone,
    autostart_status: AutostartStatus,
    autostart_note: Option<(String, StatusTone)>,
    autostart_tone: StatusTone,
    active_tab: EditorTab,
    panel_scroll_y: i32,
    panel_max_scroll: i32,
    panel_content_h: i32,

    // 画布交互缓存（在每次 WM_PAINT 时刷新）
    primary_work: Rect,
    primary_monitor: Rect,
    desktop_rect: Rect,
    work_draw_rect: Rect,
    zones_draw: Vec<EditorZoneRect>,
    zones_real: Vec<EditorZoneRect>,
    dividers_draw: Vec<EditorDivider>,
    hover_zone: Option<usize>,
    hover_divider: Option<usize>,
    dragging_divider: Option<DragDividerState>,
}

impl EditorState {
    fn free_gdi(&mut self) {
        unsafe {
            for f in [self.font, self.font_bold, self.font_small] {
                if !f.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(f.0));
                }
            }
            for b in [self.brush_bg, self.brush_panel] {
                if !b.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(b.0));
                }
            }
        }
        self.font = HFONT(null_mut());
        self.font_bold = HFONT(null_mut());
        self.font_small = HFONT(null_mut());
        self.brush_bg = HBRUSH(null_mut());
        self.brush_panel = HBRUSH(null_mut());
    }
}

pub fn active_hwnd() -> Option<HWND> {
    EDITOR_STATE.with(|cell| {
        let borrow = cell.try_borrow().ok()?;
        borrow.as_ref().and_then(|st| {
            if !st.hwnd.0.is_null() && unsafe { IsWindow(Some(st.hwnd)).as_bool() } {
                Some(st.hwnd)
            } else {
                None
            }
        })
    })
}

pub fn take_applied_config() -> Option<Config> {
    APPLIED_CONFIG.with(|cell| cell.borrow_mut().take())
}

pub fn close_if_open() {
    let hwnd = active_hwnd();
    if let Some(h) = hwnd {
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
    EDITOR_STATE.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            if let Some(mut st) = slot.take() {
                st.free_gdi();
            }
        }
    });
    clear_theme();
}

pub fn open_or_focus(hinstance: HINSTANCE, msg_hwnd: HWND, config: &Config) -> Result<(), String> {
    if let Some(hwnd) = active_hwnd() {
        let status = autostart::query_status();
        with_editor_mut(|st| {
            st.autostart_status = status;
            st.autostart_note = None;
            sync_autostart_controls(st);
        });
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = ShowWindow(hwnd, SW_SHOW);
            redraw_tree(hwnd);
            let _ = SetForegroundWindow(hwnd);
        }
        return Ok(());
    }

    ensure_classes_registered(hinstance)?;

    let cursor_pt = crate::win32::cursor_position().unwrap_or_default();
    let monitor = MonitorInfo::from_point(cursor_pt).ok_or_else(|| "无法获取主显示器信息".to_string())?;
    let dpi = monitor.dpi.max(96);
    let scale = |dip: i32| ((f64::from(dip) * f64::from(dpi)) / 96.0).round() as i32;

    let max_win_w = (monitor.rc_work.width() - scale(40)).max(1);
    let min_win_w = scale(760).min(max_win_w);
    let win_w = scale(880).min(max_win_w).max(min_win_w);
    let max_win_h = (monitor.rc_work.height() - scale(40)).max(1);
    let min_win_h = scale(480).min(max_win_h);
    let win_h = scale(580).min(max_win_h).max(min_win_h);
    let win_x = monitor.rc_work.left + (monitor.rc_work.width() - win_w) / 2;
    let win_y = monitor.rc_work.top + (monitor.rc_work.height() - win_h) / 2;

    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            EDITOR_CLASS,
            WINDOW_TITLE,
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            win_x,
            win_y,
            win_w,
            win_h,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("创建编辑器窗口失败：{e}"))?;

    let (big_icon, small_icon) = load_editor_icons(hinstance);
    unsafe {
        if !big_icon.0.is_null() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(big_icon.0 as isize)),
            );
        }
        if !small_icon.0.is_null() {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(small_icon.0 as isize)),
            );
        }
    }

    let font = make_font(scale(14), FW_NORMAL.0 as i32);
    let font_bold = make_font(scale(14), FW_SEMIBOLD.0 as i32);
    let font_small = make_font(scale(12), FW_NORMAL.0 as i32);
    let brush_bg = unsafe { CreateSolidBrush(COL_BG) };
    let brush_panel = unsafe { CreateSolidBrush(COL_PANEL) };

    let controls = create_controls(hwnd, hinstance, font, font_bold, font_small)?;

    let draft = config.clone();
    let selected_path = draft
        .active_preset()
        .map(|p| first_zone_path(&p.root))
        .unwrap_or_default();
    let autostart_status = autostart::query_status();

    let mut state = EditorState {
        hwnd,
        msg_hwnd,
        dpi,
        font,
        font_bold,
        font_small,
        brush_bg,
        brush_panel,
        controls,
        saved_config: config.clone(),
        draft,
        selected_path,
        dirty: false,
        syncing_controls: false,
        formula_error: None,
        golden_error: None,
        status_text: "点击分区选中；拖动分隔线实时调比例；改完点「应用并保存」".to_string(),
        status_tone: StatusTone::Normal,
        autostart_status,
        autostart_note: None,
        autostart_tone: StatusTone::Normal,
        active_tab: EditorTab::Zone,
        panel_scroll_y: 0,
        panel_max_scroll: 0,
        panel_content_h: 0,
        primary_work: monitor.rc_work,
        primary_monitor: monitor.rc_monitor,
        desktop_rect: Rect::default(),
        work_draw_rect: Rect::default(),
        zones_draw: Vec::new(),
        zones_real: Vec::new(),
        dividers_draw: Vec::new(),
        hover_zone: None,
        hover_divider: None,
        dragging_divider: None,
    };

    layout_controls(&mut state);
    switch_tab(&mut state, EditorTab::Zone);
    sync_all_controls(&mut state);
    recompute_canvas_geometry(&mut state);
    publish_theme(&state);

    EDITOR_STATE.with(|cell| {
        *cell.borrow_mut() = Some(state);
    });

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        redraw_tree(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

/// 主程序外部重载或切换预设后同步到编辑器；草稿未保存时保留草稿并提示冲突。
pub fn sync_external_config(config: &Config) {
    let hwnd = with_editor_mut(|st| {
        if merge_external_config(&mut st.saved_config, &mut st.draft, st.dirty, config) {
            st.formula_error = None;
            st.golden_error = None;
            recompute_canvas_geometry(st);
            if !st.zones_real.iter().any(|z| z.path == st.selected_path) {
                st.selected_path = st
                    .draft
                    .active_preset()
                    .map(|p| first_zone_path(&p.root))
                    .unwrap_or_default();
            }
            sync_all_controls(st);
            recompute_canvas_geometry(st);
            Some(st.hwnd)
        } else {
            set_status(
                st,
                "外部配置已更新：点「应用并保存」将覆盖，或点「还原已保存」载入最新",
                StatusTone::Dirty,
            );
            None
        }
    })
    .flatten();
    if let Some(hwnd) = hwnd {
        redraw_tree(hwnd);
    }
}

/// 托盘菜单切换「启用全局快捷键」后，将主程序的新状态同步回已打开的编辑器，
/// 避免编辑器稍后保存旧草稿把开关覆盖回去。
pub fn sync_external_enable_hotkeys(enabled: bool) {
    with_editor_mut(|st| {
        st.saved_config.enable_hotkeys = enabled;
        st.draft.enable_hotkeys = enabled;
        let prev = st.syncing_controls;
        st.syncing_controls = true;
        let check = if enabled { BST_CHECKED } else { BST_UNCHECKED };
        unsafe {
            let _ = SendMessageW(
                st.controls.chk_enable_hotkeys,
                BM_SETCHECK,
                Some(WPARAM(check)),
                None,
            );
        }
        st.syncing_controls = prev;
    });
}

fn load_editor_icons(hinstance: HINSTANCE) -> (HICON, HICON) {
    let big = tray::load_app_icon_sized(
        hinstance,
        unsafe { GetSystemMetrics(SM_CXICON) },
        unsafe { GetSystemMetrics(SM_CYICON) },
        true,
    )
    .unwrap_or(HICON(null_mut()));
    let small = tray::load_app_icon_sized(
        hinstance,
        unsafe { GetSystemMetrics(SM_CXSMICON) },
        unsafe { GetSystemMetrics(SM_CYSMICON) },
        true,
    )
    .unwrap_or(HICON(null_mut()));
    (big, small)
}

fn ensure_classes_registered(hinstance: HINSTANCE) -> Result<(), String> {
    let already = CLASSES_REGISTERED.with(|c| *c.borrow());
    if already {
        return Ok(());
    }
    let arrow = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
    let bg_brush = unsafe { CreateSolidBrush(COL_BG) };
    let (big_icon, small_icon) = load_editor_icons(hinstance);
    let editor_cls = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: WNDCLASS_STYLES(0),
        lpfnWndProc: Some(editor_wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: big_icon,
        hCursor: arrow,
        hbrBackground: bg_brush,
        lpszMenuName: PCWSTR::null(),
        lpszClassName: EDITOR_CLASS,
        hIconSm: small_icon,
    };
    if unsafe { RegisterClassExW(&editor_cls) } == 0 {
        let code = unsafe { GetLastError() }.0;
        if code != 1410 {
            return Err(format!("注册编辑器窗口类失败（Win32 错误 {code}）"));
        }
    }
    let canvas_cls = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: WNDCLASS_STYLES(0),
        lpfnWndProc: Some(canvas_wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: Default::default(),
        hCursor: arrow,
        hbrBackground: HBRUSH(null_mut()),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: CANVAS_CLASS,
        hIconSm: Default::default(),
    };
    if unsafe { RegisterClassExW(&canvas_cls) } == 0 {
        let code = unsafe { GetLastError() }.0;
        if code != 1410 {
            return Err(format!("注册编辑器画布类失败（Win32 错误 {code}）"));
        }
    }
    let panel_cls = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(panel_wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: Default::default(),
        hCursor: arrow,
        hbrBackground: bg_brush,
        lpszMenuName: PCWSTR::null(),
        lpszClassName: PANEL_CLASS,
        hIconSm: Default::default(),
    };
    if unsafe { RegisterClassExW(&panel_cls) } == 0 {
        let code = unsafe { GetLastError() }.0;
        if code != 1410 {
            return Err(format!("注册编辑器面板类失败（Win32 错误 {code}）"));
        }
    }
    CLASSES_REGISTERED.with(|c| *c.borrow_mut() = true);
    Ok(())
}

fn make_font(height_px: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -height_px.max(10),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            u32::from(DEFAULT_PITCH.0) | u32::from(FF_DONTCARE.0),
            w!("Microsoft YaHei UI"),
        )
    }
}

fn set_font(hwnd: HWND, font: HFONT) {
    unsafe {
        let _ = SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
    }
}

fn apply_font_to_children(parent: HWND, font: HFONT) {
    unsafe {
        if let Ok(mut child) = GetWindow(parent, GW_CHILD) {
            loop {
                set_font(child, font);
                apply_font_to_children(child, font);
                match GetWindow(child, GW_HWNDNEXT) {
                    Ok(next) => child = next,
                    Err(_) => break,
                }
            }
        }
    }
}

fn rebuild_fonts_for_dpi(st: &mut EditorState, new_dpi: i32) {
    if new_dpi < 96 || new_dpi == st.dpi {
        return;
    }
    st.dpi = new_dpi;
    unsafe {
        for f in [st.font, st.font_bold, st.font_small] {
            if !f.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(f.0));
            }
        }
    }
    let scale = |dip: i32| ((f64::from(dip) * f64::from(new_dpi)) / 96.0).round() as i32;
    st.font = make_font(scale(14), FW_NORMAL.0 as i32);
    st.font_bold = make_font(scale(14), FW_SEMIBOLD.0 as i32);
    st.font_small = make_font(scale(12), FW_NORMAL.0 as i32);
    apply_font_to_children(st.hwnd, st.font);
    let zone_active = st.active_tab == EditorTab::Zone;
    set_font(
        st.controls.tab_zone,
        if zone_active { st.font_bold } else { st.font },
    );
    set_font(
        st.controls.tab_global,
        if zone_active { st.font } else { st.font_bold },
    );
    layout_controls(st);
}

fn make_child(
    parent: HWND,
    hinstance: HINSTANCE,
    class: PCWSTR,
    text: &str,
    style: windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE,
    ex_style: windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE,
    id: i32,
    font: HFONT,
) -> Result<HWND, String> {
    let wide = to_wide(text);
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class,
            PCWSTR(wide.as_ptr()),
            WS_CHILD | WS_VISIBLE | style,
            0,
            0,
            10,
            10,
            Some(parent),
            Some(HMENU(id as isize as *mut core::ffi::c_void)),
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("创建控件 {id} 失败：{e}"))?;
    set_font(hwnd, font);
    Ok(hwnd)
}

fn create_controls(
    parent: HWND,
    hinstance: HINSTANCE,
    font: HFONT,
    font_bold: HFONT,
    font_small: HFONT,
) -> Result<EditorControls, String> {
    let btn_style = windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_PUSHBUTTON as u32) | WS_TABSTOP;
    let edit_style = windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32) | WS_TABSTOP;
    let num_edit_style =
        windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE((ES_AUTOHSCROLL | ES_NUMBER) as u32)
            | WS_TABSTOP;
    let combo_style =
        windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(CBS_DROPDOWNLIST as u32)
            | WS_VSCROLL
            | WS_TABSTOP;
    let chk_style = windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP;
    let no_ex = windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE(0);
    let inspector = make_child(
        parent,
        hinstance,
        PANEL_CLASS,
        "",
        WS_CLIPCHILDREN,
        no_ex,
        0,
        font,
    )?;

    Ok(EditorControls {
        lbl_preset_title: make_child(parent, hinstance, w!("STATIC"), "预设：", Default::default(), no_ex, 0, font_bold)?,
        preset_combo: make_child(parent, hinstance, w!("COMBOBOX"), "", combo_style, no_ex, ID_PRESET_COMBO, font)?,
        lbl_name_title: make_child(parent, hinstance, w!("STATIC"), "名称：", Default::default(), no_ex, 0, font)?,
        preset_name: make_child(parent, hinstance, w!("EDIT"), "", edit_style, WS_EX_CLIENTEDGE, ID_PRESET_NAME, font)?,
        btn_new: make_child(parent, hinstance, w!("BUTTON"), "新建预设", btn_style, no_ex, ID_BTN_NEW_PRESET, font)?,
        btn_dup: make_child(parent, hinstance, w!("BUTTON"), "复制预设", btn_style, no_ex, ID_BTN_DUP_PRESET, font)?,
        btn_del: make_child(parent, hinstance, w!("BUTTON"), "删除预设", btn_style, no_ex, ID_BTN_DEL_PRESET, font)?,

        canvas: make_child(parent, hinstance, CANVAS_CLASS, "", WS_BORDER, no_ex, ID_CANVAS, font)?,

        tab_zone: make_child(parent, hinstance, w!("BUTTON"), "● 当前分区", btn_style, no_ex, ID_TAB_ZONE, font_bold)?,
        tab_global: make_child(parent, hinstance, w!("BUTTON"), "  全局选项", btn_style, no_ex, ID_TAB_GLOBAL, font)?,
        panel: inspector,

        lbl_zone_info: make_child(inspector, hinstance, w!("STATIC"), "分区 #1", Default::default(), no_ex, ID_LBL_ZONE_INFO, font_bold)?,
        lbl_formula_title: make_child(inspector, hinstance, w!("STATIC"), "当前格宽度（相对所在行）：", Default::default(), no_ex, 0, font_small)?,
        edit_formula: make_child(inspector, hinstance, w!("EDIT"), "", edit_style, WS_EX_CLIENTEDGE, ID_EDIT_FORMULA, font)?,
        lbl_formula_err: make_child(inspector, hinstance, w!("STATIC"), FORMULA_GUIDE_TEXT, Default::default(), no_ex, ID_LBL_FORMULA_ERR, font_small)?,
        lbl_label_title: make_child(inspector, hinstance, w!("STATIC"), "分区标签（可选，拖拽网格中显示）：", Default::default(), no_ex, 0, font_small)?,
        edit_label: make_child(inspector, hinstance, w!("EDIT"), "", edit_style, WS_EX_CLIENTEDGE, ID_EDIT_LABEL, font)?,

        btn_split_v: make_child(inspector, hinstance, w!("BUTTON"), "竖切 ｜", btn_style, no_ex, ID_BTN_SPLIT_V, font)?,
        btn_split_h: make_child(inspector, hinstance, w!("BUTTON"), "横切 —", btn_style, no_ex, ID_BTN_SPLIT_H, font)?,
        btn_equalize: make_child(inspector, hinstance, w!("BUTTON"), "同级均分", btn_style, no_ex, ID_BTN_EQUALIZE, font)?,
        btn_add_sibling: make_child(inspector, hinstance, w!("BUTTON"), "同级加一格 +", btn_style, no_ex, ID_BTN_ADD_SIBLING, font)?,
        btn_del_zone: make_child(inspector, hinstance, w!("BUTTON"), "删除当前分区 ✕", btn_style, no_ex, ID_BTN_DELETE_ZONE, font)?,

        lbl_global_title: make_child(inspector, hinstance, w!("STATIC"), "全局选项（影响网格与左右停靠）", Default::default(), no_ex, 0, font_bold)?,
        lbl_gap_title: make_child(inspector, hinstance, w!("STATIC"), "格子间留白 (px)：", Default::default(), no_ex, 0, font_small)?,
        lbl_gap_hint: make_child(inspector, hinstance, w!("STATIC"), "分区之间的缝隙宽度，0 = 无缝紧贴", Default::default(), no_ex, 0, font_small)?,
        edit_gap: make_child(inspector, hinstance, w!("EDIT"), "", num_edit_style, WS_EX_CLIENTEDGE, ID_EDIT_GAP, font)?,
        lbl_ratio_title: make_child(inspector, hinstance, w!("STATIC"), "左右贴边总上限 (%)：", Default::default(), no_ex, 0, font_small)?,
        lbl_ratio_hint: make_child(inspector, hinstance, w!("STATIC"), "左+右停靠总宽最多占屏宽（10–70%）", Default::default(), no_ex, 0, font_small)?,
        edit_max_ratio: make_child(inspector, hinstance, w!("EDIT"), "", num_edit_style, WS_EX_CLIENTEDGE, ID_EDIT_MAX_RATIO, font)?,
        chk_fill_height: make_child(inspector, hinstance, w!("BUTTON"), "贴边停靠窗自动拉满屏幕高度", chk_style, no_ex, ID_CHK_FILL_HEIGHT, font)?,
        lbl_fill_hint: make_child(inspector, hinstance, w!("STATIC"), "取消勾选则保留窗口停靠前的原高度", Default::default(), no_ex, 0, font_small)?,
        lbl_golden_title: make_child(inspector, hinstance, w!("STATIC"), "黄金居中档位：", Default::default(), no_ex, 0, font_small)?,
        edit_golden_tiers: make_child(inspector, hinstance, w!("EDIT"), "", edit_style, WS_EX_CLIENTEDGE, ID_EDIT_GOLDEN_TIERS, font)?,
        lbl_golden_hint: make_child(inspector, hinstance, w!("STATIC"), GOLDEN_GUIDE_TEXT, Default::default(), no_ex, 0, font_small)?,
        chk_golden_adapt: make_child(inspector, hinstance, w!("BUTTON"), "黄金居中避让左右停靠区", chk_style, no_ex, ID_CHK_GOLDEN_ADAPT, font)?,
        lbl_golden_adapt_hint: make_child(inspector, hinstance, w!("STATIC"), "默认关闭：按整屏居中；勾选则在中间剩余区居中", Default::default(), no_ex, 0, font_small)?,
        chk_enable_hotkeys: make_child(inspector, hinstance, w!("BUTTON"), "启用全局快捷键", chk_style, no_ex, ID_CHK_ENABLE_HOTKEYS, font)?,
        lbl_hotkeys_hint: make_child(inspector, hinstance, w!("STATIC"), "默认关闭以防冲突；勾选启用 Ctrl+Alt 快捷键", Default::default(), no_ex, 0, font_small)?,
        chk_suppress_snap: make_child(inspector, hinstance, w!("BUTTON"), "运行时屏蔽 Windows 原生贴靠", chk_style, no_ex, ID_CHK_SUPPRESS_SNAP, font)?,
        lbl_suppress_snap_hint: make_child(inspector, hinstance, w!("STATIC"), "默认关闭；勾选后拖拽贴边时不再出现系统毛玻璃", Default::default(), no_ex, 0, font_small)?,
        chk_autostart: make_child(inspector, hinstance, w!("BUTTON"), "开机自动启动", chk_style, no_ex, ID_CHK_AUTOSTART, font)?,
        chk_autostart_admin: make_child(inspector, hinstance, w!("BUTTON"), "以管理员身份自启（免 UAC，支持 Everything）", chk_style, no_ex, ID_CHK_AUTOSTART_ADMIN, font)?,
        lbl_autostart_hint: make_child(inspector, hinstance, w!("STATIC"), "", Default::default(), no_ex, ID_LBL_AUTOSTART_HINT, font_small)?,

        lbl_status: make_child(parent, hinstance, w!("STATIC"), "", Default::default(), no_ex, ID_LBL_STATUS, font_small)?,
        btn_apply: make_child(parent, hinstance, w!("BUTTON"), "应用并保存", btn_style, no_ex, ID_BTN_APPLY, font_bold)?,
        btn_revert: make_child(parent, hinstance, w!("BUTTON"), "还原已保存", btn_style, no_ex, ID_BTN_REVERT, font)?,
        btn_close: make_child(parent, hinstance, w!("BUTTON"), "关闭", btn_style, no_ex, ID_BTN_CLOSE, font)?,
    })
}

fn move_ctrl(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            w.max(1),
            h.max(1),
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOCOPYBITS | SWP_NOREDRAW,
        );
    }
}

/// Invalidate and synchronously repaint a window together with all of its
/// children.  Call this only after `with_editor_mut` has returned, otherwise
/// the synchronous `WM_PAINT` would re-enter while `EDITOR_STATE` is `None`.
fn redraw_tree(hwnd: HWND) {
    if !hwnd.0.is_null() {
        unsafe {
            let _ = RedrawWindow(
                Some(hwnd),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
            );
        }
    }
}

fn layout_controls(st: &mut EditorState) {
    let mut rc = RECT::default();
    if unsafe { GetClientRect(st.hwnd, &mut rc) }.is_err() {
        return;
    }
    let client_w = (rc.right - rc.left).max(1);
    let client_h = (rc.bottom - rc.top).max(1);
    let dpi = st.dpi.max(96);
    let s = |dip: i32| ((f64::from(dip) * f64::from(dpi)) / 96.0).round() as i32;

    let pad = s(12);
    let gap = s(6);
    let bar_h = s(32);

    // 顶部预设栏
    let mut x = pad;
    let y_top = pad;
    move_ctrl(st.controls.lbl_preset_title, x, y_top + s(6), s(44), s(22));
    x += s(46);
    let combo_w = s(160);
    move_ctrl(st.controls.preset_combo, x, y_top + s(2), combo_w, s(220));
    x += combo_w + gap * 2;
    move_ctrl(st.controls.lbl_name_title, x, y_top + s(6), s(44), s(22));
    x += s(46);
    let btn_w = s(72);
    let right_buttons_w = btn_w * 3 + gap * 2;
    let name_w = (client_w - pad - right_buttons_w - gap - x).max(s(90));
    move_ctrl(st.controls.preset_name, x, y_top + s(2), name_w, s(28));
    let mut bx = client_w - pad - right_buttons_w;
    move_ctrl(st.controls.btn_new, bx, y_top + s(1), btn_w, bar_h - s(2));
    bx += btn_w + gap;
    move_ctrl(st.controls.btn_dup, bx, y_top + s(1), btn_w, bar_h - s(2));
    bx += btn_w + gap;
    move_ctrl(st.controls.btn_del, bx, y_top + s(1), btn_w, bar_h - s(2));

    // 底部按钮条
    let bottom_h = s(40);
    let y_bottom = client_h - pad - bottom_h + s(4);
    let action_btn_w = s(96);
    let close_w = s(72);
    let right_bottom_w = action_btn_w * 2 + close_w + gap * 2;
    let status_w = (client_w - pad * 2 - right_bottom_w - gap).max(s(120));
    move_ctrl(st.controls.lbl_status, pad, y_bottom + s(8), status_w, s(24));
    let mut rbx = client_w - pad - right_bottom_w;
    move_ctrl(st.controls.btn_apply, rbx, y_bottom + s(2), action_btn_w, s(32));
    rbx += action_btn_w + gap;
    move_ctrl(st.controls.btn_revert, rbx, y_bottom + s(2), action_btn_w, s(32));
    rbx += action_btn_w + gap;
    move_ctrl(st.controls.btn_close, rbx, y_bottom + s(2), close_w, s(32));

    // 中部：左画布 (~63%) + 右检查器 (~37%)
    let body_top = y_top + bar_h + pad;
    let body_bottom = (y_bottom - pad).max(body_top);
    let body_h = (body_bottom - body_top).max(1);
    let available_inspector = (client_w - pad * 3 - s(200)).max(s(180));
    let inspector_w = (client_w * 37 / 100)
        .clamp(s(280), s(350))
        .min(available_inspector);
    let canvas_w = (client_w - pad * 3 - inspector_w).max(s(120));
    move_ctrl(st.controls.canvas, pad, body_top, canvas_w, body_h);

    let ix = pad * 2 + canvas_w;
    let iw = inspector_w;
    let tab_gap = s(4);
    let tab_h = s(30).min((body_h - s(2)).max(1));
    let tab_w = ((iw - tab_gap) / 2).max(1);
    move_ctrl(st.controls.tab_zone, ix, body_top, tab_w, tab_h);
    move_ctrl(
        st.controls.tab_global,
        ix + tab_w + tab_gap,
        body_top,
        (iw - tab_w - tab_gap).max(1),
        tab_h,
    );
    let panel_top = (body_top + tab_h + s(6)).min(body_bottom.saturating_sub(1).max(body_top));
    let panel_h = (body_bottom - panel_top).max(1);
    move_ctrl(st.controls.panel, ix, panel_top, iw, panel_h);
    layout_panel_contents(st);

    recompute_canvas_geometry(st);
}

fn panel_size(st: &EditorState) -> (i32, i32) {
    let mut rc = RECT::default();
    if unsafe { GetClientRect(st.controls.panel, &mut rc) }.is_ok() {
        ((rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1))
    } else {
        (1, 1)
    }
}

fn update_panel_scrollbar(st: &EditorState, viewport_h: i32) {
    let show = st.panel_max_scroll > 0;
    let info = SCROLLINFO {
        cbSize: size_of::<SCROLLINFO>() as u32,
        fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
        nMin: 0,
        nMax: st.panel_content_h.saturating_sub(1).max(0),
        nPage: viewport_h.max(0) as u32,
        nPos: st.panel_scroll_y.max(0),
        nTrackPos: 0,
    };
    unsafe {
        let _ = raw_set_scroll_info(st.controls.panel, SB_VERT.0, &info, 1);
        let _ = raw_show_scroll_bar(st.controls.panel, SB_VERT.0, if show { 1 } else { 0 });
    }
}

/// 只布局当前页签的控件，并把它们相对面板顶部平移 `-panel_scroll_y`。
/// 面板始终裁剪子控件；内容高于视口时才显示垂直滚动条。
fn layout_panel_contents(st: &mut EditorState) {
    layout_panel_contents_inner(st, true);
}

fn layout_panel_contents_inner(st: &mut EditorState, allow_retry: bool) {
    let (pw, ph) = panel_size(st);
    let dpi = st.dpi.max(96);
    let s = |dip: i32| ((f64::from(dip) * f64::from(dpi)) / 96.0).round() as i32;
    let pad = s(8);
    let gap = s(8);
    let scroll = st.panel_scroll_y;
    let cw = (pw - pad * 2).max(s(120));
    let mut y = pad;

    match st.active_tab {
        EditorTab::Zone => {
            move_ctrl(st.controls.lbl_zone_info, pad, y - scroll, cw, s(24));
            y += s(28);
            move_ctrl(st.controls.lbl_formula_title, pad, y - scroll, cw, s(22));
            y += s(23);
            move_ctrl(st.controls.edit_formula, pad, y - scroll, cw, s(28));
            y += s(32);
            move_ctrl(st.controls.lbl_formula_err, pad, y - scroll, cw, s(38));
            y += s(42);
            move_ctrl(st.controls.lbl_label_title, pad, y - scroll, cw, s(20));
            y += s(22);
            move_ctrl(st.controls.edit_label, pad, y - scroll, cw, s(28));
            y += s(38);

            let half_w = ((cw - gap) / 2).max(1);
            let qh = s(32);
            move_ctrl(st.controls.btn_split_v, pad, y - scroll, half_w, qh);
            move_ctrl(
                st.controls.btn_split_h,
                pad + half_w + gap,
                y - scroll,
                (cw - half_w - gap).max(1),
                qh,
            );
            y += qh + gap;
            move_ctrl(st.controls.btn_add_sibling, pad, y - scroll, half_w, qh);
            move_ctrl(
                st.controls.btn_equalize,
                pad + half_w + gap,
                y - scroll,
                (cw - half_w - gap).max(1),
                qh,
            );
            y += qh + gap;
            move_ctrl(st.controls.btn_del_zone, pad, y - scroll, cw, qh);
            y += qh;
        }
        EditorTab::Global => {
            move_ctrl(st.controls.lbl_global_title, pad, y - scroll, cw, s(26));
            y += s(32);
            let label_w = s(144);
            let field_w = (cw - label_w - gap).max(s(64));
            move_ctrl(st.controls.lbl_gap_title, pad, y - scroll + s(5), label_w, s(22));
            move_ctrl(st.controls.edit_gap, pad + label_w + gap, y - scroll, field_w, s(26));
            y += s(30);
            move_ctrl(st.controls.lbl_gap_hint, pad, y - scroll, cw, s(22));
            y += s(26);
            move_ctrl(st.controls.lbl_ratio_title, pad, y - scroll + s(5), label_w, s(22));
            move_ctrl(st.controls.edit_max_ratio, pad + label_w + gap, y - scroll, field_w, s(26));
            y += s(30);
            move_ctrl(st.controls.lbl_ratio_hint, pad, y - scroll, cw, s(36));
            y += s(40);
            move_ctrl(st.controls.chk_fill_height, pad, y - scroll, cw, s(24));
            y += s(24);
            move_ctrl(
                st.controls.lbl_fill_hint,
                pad + s(20),
                y - scroll,
                (cw - s(20)).max(s(120)),
                s(22),
            );
            y += s(26);
            move_ctrl(st.controls.lbl_golden_title, pad, y - scroll + s(5), label_w, s(22));
            move_ctrl(
                st.controls.edit_golden_tiers,
                pad + label_w + gap,
                y - scroll,
                field_w,
                s(26),
            );
            y += s(30);
            move_ctrl(st.controls.lbl_golden_hint, pad, y - scroll, cw, s(36));
            y += s(40);
            move_ctrl(st.controls.chk_golden_adapt, pad, y - scroll, cw, s(24));
            y += s(24);
            move_ctrl(
                st.controls.lbl_golden_adapt_hint,
                pad + s(20),
                y - scroll,
                (cw - s(20)).max(s(120)),
                s(36),
            );
            y += s(40);
            move_ctrl(st.controls.chk_enable_hotkeys, pad, y - scroll, cw, s(24));
            y += s(24);
            move_ctrl(
                st.controls.lbl_hotkeys_hint,
                pad + s(20),
                y - scroll,
                (cw - s(20)).max(s(120)),
                s(36),
            );
            y += s(40);
            move_ctrl(st.controls.chk_suppress_snap, pad, y - scroll, cw, s(24));
            y += s(24);
            move_ctrl(
                st.controls.lbl_suppress_snap_hint,
                pad + s(20),
                y - scroll,
                (cw - s(20)).max(s(120)),
                s(36),
            );
            y += s(40);
            move_ctrl(st.controls.chk_autostart, pad, y - scroll, cw, s(24));
            y += s(24);
            move_ctrl(st.controls.chk_autostart_admin, pad, y - scroll, cw, s(24));
            y += s(24);
            move_ctrl(
                st.controls.lbl_autostart_hint,
                pad + s(20),
                y - scroll,
                (cw - s(20)).max(s(120)),
                s(36),
            );
            y += s(40);
        }
    }

    let content_h = (y + pad).max(0);
    let (clamped, max_scroll) = compute_panel_scroll(content_h, ph, scroll);
    st.panel_content_h = content_h;
    st.panel_max_scroll = max_scroll;
    st.panel_scroll_y = clamped;
    update_panel_scrollbar(st, ph);
    if allow_retry && (clamped != scroll || panel_size(st).0 != pw) {
        layout_panel_contents_inner(st, false);
    }
}

fn set_ctrl_visible(hwnd: HWND, visible: bool) {
    unsafe {
        let _ = ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE });
    }
}

fn switch_tab(st: &mut EditorState, tab: EditorTab) {
    st.active_tab = tab;
    st.panel_scroll_y = 0;
    let zone_active = tab == EditorTab::Zone;
    set_edit_text(
        st.controls.tab_zone,
        if zone_active { "● 当前分区" } else { "  当前分区" },
    );
    set_edit_text(
        st.controls.tab_global,
        if zone_active { "  全局选项" } else { "● 全局选项" },
    );
    set_font(st.controls.tab_zone, if zone_active { st.font_bold } else { st.font });
    set_font(st.controls.tab_global, if zone_active { st.font } else { st.font_bold });

    for hwnd in [
        st.controls.lbl_zone_info,
        st.controls.lbl_formula_title,
        st.controls.edit_formula,
        st.controls.lbl_formula_err,
        st.controls.lbl_label_title,
        st.controls.edit_label,
        st.controls.btn_split_v,
        st.controls.btn_split_h,
        st.controls.btn_equalize,
        st.controls.btn_add_sibling,
        st.controls.btn_del_zone,
    ] {
        set_ctrl_visible(hwnd, zone_active);
    }
    for hwnd in [
        st.controls.lbl_global_title,
        st.controls.lbl_gap_title,
        st.controls.lbl_gap_hint,
        st.controls.edit_gap,
        st.controls.lbl_ratio_title,
        st.controls.lbl_ratio_hint,
        st.controls.edit_max_ratio,
        st.controls.chk_fill_height,
        st.controls.lbl_fill_hint,
        st.controls.lbl_golden_title,
        st.controls.edit_golden_tiers,
        st.controls.lbl_golden_hint,
        st.controls.chk_golden_adapt,
        st.controls.lbl_golden_adapt_hint,
        st.controls.chk_enable_hotkeys,
        st.controls.lbl_hotkeys_hint,
        st.controls.chk_suppress_snap,
        st.controls.lbl_suppress_snap_hint,
        st.controls.chk_autostart,
        st.controls.chk_autostart_admin,
        st.controls.lbl_autostart_hint,
    ] {
        set_ctrl_visible(hwnd, !zone_active);
    }
    layout_panel_contents(st);
    unsafe {
        let _ = InvalidateRect(Some(st.controls.panel), None, true);
    }
}

fn get_edit_text(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0_u16; len as usize + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..copied.max(0) as usize])
}

fn set_edit_text(hwnd: HWND, text: &str) {
    let wide = to_wide(text);
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
    }
}

fn set_status(st: &mut EditorState, text: impl Into<String>, tone: StatusTone) {
    st.status_text = text.into();
    st.status_tone = tone;
    set_edit_text(st.controls.lbl_status, &st.status_text);
    unsafe {
        let _ = InvalidateRect(Some(st.controls.lbl_status), None, true);
    }
}

fn mark_dirty(st: &mut EditorState) {
    st.dirty = true;
    set_status(st, "● 有未保存修改 — 点击「应用并保存」立即生效", StatusTone::Dirty);
}

fn sync_preset_combo(st: &mut EditorState) {
    let prev = st.syncing_controls;
    st.syncing_controls = true;
    unsafe {
        let _ = SendMessageW(st.controls.preset_combo, CB_RESETCONTENT, None, None);
        for preset in &st.draft.presets {
            let wide = to_wide(&preset.name);
            let _ = SendMessageW(
                st.controls.preset_combo,
                CB_ADDSTRING,
                None,
                Some(LPARAM(wide.as_ptr() as isize)),
            );
        }
        let _ = SendMessageW(
            st.controls.preset_combo,
            CB_SETCURSEL,
            Some(WPARAM(st.draft.active_preset_index)),
            None,
        );
    }
    if let Some(p) = st.draft.active_preset() {
        set_edit_text(st.controls.preset_name, &p.name);
    }
    st.syncing_controls = prev;
}

fn sync_zone_inspector(st: &mut EditorState) {
    let prev = st.syncing_controls;
    st.syncing_controls = true;
    if let Some(zone) = st
        .zones_real
        .iter()
        .find(|z| z.path == st.selected_path)
        .or_else(|| st.zones_real.first())
        .cloned()
    {
        st.selected_path = zone.path.clone();
        let info = format!(
            "分区 #{}  ·  {} × {} px（实际工作区）",
            zone.index,
            zone.rect.width(),
            zone.rect.height()
        );
        set_edit_text(st.controls.lbl_zone_info, &info);
        let formula_title = match zone.parent_direction {
            Some(Direction::Horizontal) => "当前格宽度（相对所在行）：",
            Some(Direction::Vertical) => "当前格高度（相对所在列）：",
            None => "整屏单分区（先竖切 / 横切再设尺寸）：",
        };
        set_edit_text(st.controls.lbl_formula_title, formula_title);
        if st.formula_error.is_none() {
            set_edit_text(st.controls.edit_formula, &zone.size_expr);
        }
        set_edit_text(
            st.controls.edit_label,
            zone.label.as_deref().unwrap_or(""),
        );
    }
    let guide_or_err = st.formula_error.as_deref().unwrap_or(FORMULA_GUIDE_TEXT);
    set_edit_text(st.controls.lbl_formula_err, guide_or_err);
    publish_theme(st);
    unsafe {
        let _ = InvalidateRect(Some(st.controls.lbl_formula_err), None, true);
    }
    st.syncing_controls = prev;
}

fn sync_global_controls(st: &mut EditorState) {
    let prev = st.syncing_controls;
    st.syncing_controls = true;
    set_edit_text(st.controls.edit_gap, &st.draft.zone_gap_px.to_string());
    let ratio_pct = (st.draft.max_dock_ratio * 100.0).round() as i32;
    set_edit_text(st.controls.edit_max_ratio, &ratio_pct.to_string());
    let check = if st.draft.dock_fill_height {
        BST_CHECKED
    } else {
        BST_UNCHECKED
    };
    unsafe {
        let _ = SendMessageW(st.controls.chk_fill_height, BM_SETCHECK, Some(WPARAM(check)), None);
    }
    set_edit_text(
        st.controls.edit_golden_tiers,
        &format_golden_percents(&st.draft.golden_center_percents),
    );
    let golden_hint = st.golden_error.as_deref().unwrap_or(GOLDEN_GUIDE_TEXT);
    set_edit_text(st.controls.lbl_golden_hint, golden_hint);
    let adapt_check = if st.draft.golden_center_adapt_dock {
        BST_CHECKED
    } else {
        BST_UNCHECKED
    };
    unsafe {
        let _ = SendMessageW(
            st.controls.chk_golden_adapt,
            BM_SETCHECK,
            Some(WPARAM(adapt_check)),
            None,
        );
    }
    let hotkeys_check = if st.draft.enable_hotkeys {
        BST_CHECKED
    } else {
        BST_UNCHECKED
    };
    unsafe {
        let _ = SendMessageW(
            st.controls.chk_enable_hotkeys,
            BM_SETCHECK,
            Some(WPARAM(hotkeys_check)),
            None,
        );
    }
    let suppress_check = if st.draft.suppress_windows_snap {
        BST_CHECKED
    } else {
        BST_UNCHECKED
    };
    unsafe {
        let _ = SendMessageW(
            st.controls.chk_suppress_snap,
            BM_SETCHECK,
            Some(WPARAM(suppress_check)),
            None,
        );
    }
    publish_theme(st);
    unsafe {
        let _ = InvalidateRect(Some(st.controls.lbl_golden_hint), None, true);
    }
    st.syncing_controls = prev;
}

/// 把真实自启状态映射到两个复选框与提示标签；不修改 `draft`/`dirty`。
fn sync_autostart_controls(st: &mut EditorState) {
    let prev = st.syncing_controls;
    st.syncing_controls = true;

    let status = st.autostart_status.clone();
    let enabled = status.mode != AutostartMode::Disabled
        || status.has_registry_entry
        || status.has_task_entry
        || status.registered_path.is_some();
    let admin = status.mode == AutostartMode::Elevated || status.has_task_entry;
    let master_check = if enabled { BST_CHECKED } else { BST_UNCHECKED };
    let admin_check = if admin { BST_CHECKED } else { BST_UNCHECKED };
    unsafe {
        let _ = SendMessageW(
            st.controls.chk_autostart,
            BM_SETCHECK,
            Some(WPARAM(master_check)),
            None,
        );
        let _ = SendMessageW(
            st.controls.chk_autostart_admin,
            BM_SETCHECK,
            Some(WPARAM(admin_check)),
            None,
        );
    }

    let (base_text, base_tone) = match status.mode {
        AutostartMode::Disabled => (
            "未开启 · 立即生效；便携版卸载前取消勾选即彻底清理",
            StatusTone::Normal,
        ),
        AutostartMode::Standard if status.path_matches_current => (
            "已开启（标准自启，注册表 Run）· 立即生效",
            StatusTone::Ok,
        ),
        AutostartMode::Elevated if status.path_matches_current => (
            "已开启（管理员免 UAC，计划任务）· 立即生效",
            StatusTone::Ok,
        ),
        AutostartMode::Standard | AutostartMode::Elevated => (
            "已开启但指向旧目录 · 取消可清理，重新勾选更新为当前路径",
            StatusTone::Dirty,
        ),
    };
    let (text, tone) = match &st.autostart_note {
        Some((message, tone)) => (message.clone(), *tone),
        None => (base_text.to_string(), base_tone),
    };
    set_edit_text(st.controls.lbl_autostart_hint, &text);
    st.autostart_tone = tone;
    publish_theme(st);
    unsafe {
        let _ = InvalidateRect(Some(st.controls.lbl_autostart_hint), None, true);
    }
    st.syncing_controls = prev;
}

fn sync_all_controls(st: &mut EditorState) {
    sync_preset_combo(st);
    sync_global_controls(st);
    sync_autostart_controls(st);
    recompute_canvas_geometry(st);
    sync_zone_inspector(st);
    set_edit_text(st.controls.lbl_status, &st.status_text);
    layout_panel_contents(st);
}

fn refresh_after_tree_change(st: &mut EditorState, clear_formula_err: bool) {
    if clear_formula_err {
        st.formula_error = None;
    }
    recompute_canvas_geometry(st);
    if !st.zones_real.iter().any(|z| z.path == st.selected_path) {
        if let Some(p) = st.draft.active_preset() {
            st.selected_path = first_zone_path(&p.root);
        }
    }
    sync_zone_inspector(st);
    unsafe {
        let _ = InvalidateRect(Some(st.controls.canvas), None, false);
    }
}

fn project_axis_pos(
    pos: i32,
    real_start: i32,
    real_span: i32,
    draw_start: i32,
    draw_span: i32,
) -> i32 {
    let offset = ((f64::from(pos) - f64::from(real_start)) * f64::from(draw_span)
        / f64::from(real_span.max(1)))
    .round() as i32;
    draw_start.saturating_add(offset)
}

fn project_rect_to_canvas(rect: Rect, real_work: Rect, draw_work: Rect) -> Rect {
    Rect::new(
        project_axis_pos(rect.left, real_work.left, real_work.width(), draw_work.left, draw_work.width()),
        project_axis_pos(rect.top, real_work.top, real_work.height(), draw_work.top, draw_work.height()),
        project_axis_pos(rect.right, real_work.left, real_work.width(), draw_work.left, draw_work.width()),
        project_axis_pos(rect.bottom, real_work.top, real_work.height(), draw_work.top, draw_work.height()),
    )
}

fn project_dividers_to_canvas(
    dividers_real: &[EditorDivider],
    real_work: Rect,
    draw_work: Rect,
    screen_dpi: i32,
) -> Vec<EditorDivider> {
    let half_band = ((4.0 * f64::from(screen_dpi.max(96))) / 96.0)
        .round()
        .max(4.0) as i32;
    dividers_real
        .iter()
        .map(|div| {
            let mut out = div.clone();
            let cross = project_rect_to_canvas(div.rect, real_work, draw_work);
            match div.direction {
                Direction::Horizontal => {
                    let seam = project_axis_pos(
                        div.seam_pos_px,
                        real_work.left,
                        real_work.width(),
                        draw_work.left,
                        draw_work.width(),
                    );
                    let start = project_axis_pos(
                        div.container_start_px,
                        real_work.left,
                        real_work.width(),
                        draw_work.left,
                        draw_work.width(),
                    );
                    let end = project_axis_pos(
                        div.container_start_px.saturating_add(div.container_span_px),
                        real_work.left,
                        real_work.width(),
                        draw_work.left,
                        draw_work.width(),
                    );
                    out.seam_pos_px = seam;
                    out.container_start_px = start;
                    out.container_span_px = end.saturating_sub(start).max(0);
                    out.rect = Rect::new(
                        seam.saturating_sub(half_band),
                        cross.top,
                        seam.saturating_add(half_band),
                        cross.bottom,
                    );
                }
                Direction::Vertical => {
                    let seam = project_axis_pos(
                        div.seam_pos_px,
                        real_work.top,
                        real_work.height(),
                        draw_work.top,
                        draw_work.height(),
                    );
                    let start = project_axis_pos(
                        div.container_start_px,
                        real_work.top,
                        real_work.height(),
                        draw_work.top,
                        draw_work.height(),
                    );
                    let end = project_axis_pos(
                        div.container_start_px.saturating_add(div.container_span_px),
                        real_work.top,
                        real_work.height(),
                        draw_work.top,
                        draw_work.height(),
                    );
                    out.seam_pos_px = seam;
                    out.container_start_px = start;
                    out.container_span_px = end.saturating_sub(start).max(0);
                    out.rect = Rect::new(
                        cross.left,
                        seam.saturating_sub(half_band),
                        cross.right,
                        seam.saturating_add(half_band),
                    );
                }
            }
            out
        })
        .collect()
}

fn recompute_canvas_geometry(st: &mut EditorState) {
    if let Some(mon) = MonitorInfo::from_window(st.hwnd) {
        st.primary_work = mon.rc_work;
        st.primary_monitor = mon.rc_monitor;
    }
    let mut rc = RECT::default();
    if unsafe { GetClientRect(st.controls.canvas, &mut rc) }.is_err() {
        return;
    }
    let cw = (rc.right - rc.left).max(1);
    let ch = (rc.bottom - rc.top).max(1);
    let margin = ((24.0 * f64::from(st.dpi.max(96))) / 96.0).round() as i32;
    let avail_w = (cw - margin * 2).max(10);
    let avail_h = (ch - margin * 2).max(10);

    let mon_w = st.primary_monitor.width().max(1);
    let mon_h = st.primary_monitor.height().max(1);
    let scale = (f64::from(avail_w) / f64::from(mon_w))
        .min(f64::from(avail_h) / f64::from(mon_h))
        .max(0.01);
    let draw_w = (f64::from(mon_w) * scale).round().max(10.0) as i32;
    let draw_h = (f64::from(mon_h) * scale).round().max(10.0) as i32;
    let dx = (cw - draw_w) / 2;
    let dy = (ch - draw_h) / 2;
    st.desktop_rect = Rect::new(dx, dy, dx + draw_w, dy + draw_h);

    let wl = ((f64::from(st.primary_work.left - st.primary_monitor.left)) * scale).round() as i32;
    let wt = ((f64::from(st.primary_work.top - st.primary_monitor.top)) * scale).round() as i32;
    let wr = ((f64::from(st.primary_work.right - st.primary_monitor.left)) * scale).round() as i32;
    let wb = ((f64::from(st.primary_work.bottom - st.primary_monitor.top)) * scale).round() as i32;
    st.work_draw_rect = Rect::new(
        dx + wl.clamp(0, draw_w),
        dy + wt.clamp(0, draw_h),
        dx + wr.clamp(0, draw_w),
        dy + wb.clamp(0, draw_h),
    );

    let computed = st.draft.active_preset().and_then(|preset| {
        compute_editor_geometry(
            &preset.root,
            st.primary_work,
            st.dpi,
            st.draft.zone_gap_px,
        )
        .ok()
    });
    if let Some((zones_real, dividers_real)) = computed {
        st.zones_draw = zones_real
            .iter()
            .map(|z| {
                let mut projected = z.clone();
                projected.rect =
                    project_rect_to_canvas(z.rect, st.primary_work, st.work_draw_rect);
                projected
            })
            .collect();
        st.dividers_draw = project_dividers_to_canvas(
            &dividers_real,
            st.primary_work,
            st.work_draw_rect,
            st.dpi,
        );
        st.zones_real = zones_real;
    } else {
        st.zones_real.clear();
        st.zones_draw.clear();
        st.dividers_draw.clear();
    }
}

fn find_divider_at(st: &EditorState, x: i32, y: i32) -> Option<usize> {
    st.dividers_draw.iter().position(|d| d.rect.contains(x, y))
}

fn find_zone_at(st: &EditorState, x: i32, y: i32) -> Option<usize> {
    st.zones_draw.iter().position(|z| z.rect.contains(x, y))
}

fn pair_bounds_for_divider(st: &EditorState, div: &EditorDivider) -> (i32, i32) {
    let mut left_min = i32::MAX;
    let mut right_max = i32::MIN;
    let depth = div.split_path.len();
    for z in &st.zones_draw {
        if z.path.len() <= depth || z.path[..depth] != div.split_path[..] {
            continue;
        }
        let child_idx = z.path[depth];
        if child_idx == div.left_index || child_idx == div.left_index + 1 {
            let (s, e) = match div.direction {
                Direction::Horizontal => (z.rect.left, z.rect.right),
                Direction::Vertical => (z.rect.top, z.rect.bottom),
            };
            left_min = left_min.min(s);
            right_max = right_max.max(e);
        }
    }
    if left_min < right_max {
        (left_min, right_max - left_min)
    } else {
        (div.container_start_px, div.container_span_px.max(1))
    }
}

fn paint_canvas(st: &mut EditorState, hdc: HDC) {
    let mut rc = RECT::default();
    if unsafe { GetClientRect(st.controls.canvas, &mut rc) }.is_err() {
        return;
    }
    let cw = (rc.right - rc.left).max(1);
    let ch = (rc.bottom - rc.top).max(1);

    // 双缓冲：避免拖动分隔线时闪烁
    let mem_dc = unsafe { CreateCompatibleDC(Some(hdc)) };
    if mem_dc.0.is_null() {
        return;
    }
    let mem_bmp = unsafe { CreateCompatibleBitmap(hdc, cw, ch) };
    if mem_bmp.0.is_null() {
        unsafe {
            let _ = DeleteDC(mem_dc);
        }
        return;
    }
    let old_bmp = unsafe { SelectObject(mem_dc, HGDIOBJ(mem_bmp.0)) };

    // 背景
    let bg_rc = RECT {
        left: 0,
        top: 0,
        right: cw,
        bottom: ch,
    };
    unsafe {
        let _ = FillRect(mem_dc, &bg_rc, st.brush_bg);
    }

    // 显示器外框与任务栏示意条
    let desk_brush = unsafe { CreateSolidBrush(COL_DESKTOP_FRAME) };
    let frame_pen = unsafe { CreatePen(PS_SOLID, 1, COL_ZONE_BORDER) };
    let dr = RECT {
        left: st.desktop_rect.left,
        top: st.desktop_rect.top,
        right: st.desktop_rect.right,
        bottom: st.desktop_rect.bottom,
    };
    unsafe {
        let old_p = SelectObject(mem_dc, HGDIOBJ(frame_pen.0));
        let old_b = SelectObject(mem_dc, HGDIOBJ(desk_brush.0));
        let _ = RoundRect(mem_dc, dr.left, dr.top, dr.right, dr.bottom, 10, 10);
        let _ = SelectObject(mem_dc, old_b);
        let _ = SelectObject(mem_dc, old_p);
        let _ = DeleteObject(HGDIOBJ(desk_brush.0));
        let _ = DeleteObject(HGDIOBJ(frame_pen.0));
    }

    // 任务栏区域示意
    if st.work_draw_rect.bottom < st.desktop_rect.bottom {
        let tb_brush = unsafe { CreateSolidBrush(COL_TASKBAR) };
        let tb_rc = RECT {
            left: st.desktop_rect.left + 1,
            top: st.work_draw_rect.bottom,
            right: st.desktop_rect.right - 1,
            bottom: st.desktop_rect.bottom - 1,
        };
        unsafe {
            let _ = FillRect(mem_dc, &tb_rc, tb_brush);
            let _ = DeleteObject(HGDIOBJ(tb_brush.0));
        }
    }

    let dpi = st.dpi.max(96);
    let s = |dip: i32| ((f64::from(dip) * f64::from(dpi)) / 96.0).round() as i32;
    let fill_normal = unsafe { CreateSolidBrush(COL_ZONE_FILL) };
    let fill_hover = unsafe { CreateSolidBrush(COL_ZONE_HOVER) };
    let fill_sel = unsafe { CreateSolidBrush(COL_ZONE_SEL_FILL) };
    let pen_normal = unsafe { CreatePen(PS_SOLID, 1, COL_ZONE_BORDER) };
    let pen_sel = unsafe { CreatePen(PS_SOLID, 2, COL_ZONE_SEL_BORDER) };

    unsafe {
        let _ = SetBkMode(mem_dc, TRANSPARENT);
    }

    for (idx, zone) in st.zones_draw.iter().enumerate() {
        let is_sel = zone.path == st.selected_path;
        let is_hover = st.hover_zone == Some(idx) && st.hover_divider.is_none();
        let brush = if is_sel {
            fill_sel
        } else if is_hover {
            fill_hover
        } else {
            fill_normal
        };
        let pen = if is_sel { pen_sel } else { pen_normal };
        let inset = s(1);
        let zl = zone.rect.left + inset;
        let zt = zone.rect.top + inset;
        let zr = (zone.rect.right - inset).max(zl + 2);
        let zb = (zone.rect.bottom - inset).max(zt + 2);

        unsafe {
            let old_p = SelectObject(mem_dc, HGDIOBJ(pen.0));
            let old_b = SelectObject(mem_dc, HGDIOBJ(brush.0));
            let _ = RoundRect(mem_dc, zl, zt, zr, zb, s(8), s(8));
            let _ = SelectObject(mem_dc, old_b);
            let _ = SelectObject(mem_dc, old_p);
        }

        // 文本：序号+公式、可选标签、实际像素尺寸
        let zw = zr - zl;
        let zh = zb - zt;
        if zw < s(32) || zh < s(24) {
            continue;
        }
        let title = format!("{} · {}", zone.index, zone.size_expr);
        let real_dim = st
            .zones_real
            .get(idx)
            .map(|rz| format!("{} × {} px", rz.rect.width(), rz.rect.height()))
            .unwrap_or_default();

        let center_y = zt + zh / 2;
        let line_h = s(20);
        let text_col = if is_sel { rgb(255, 255, 255) } else { COL_TEXT };
        let sub_col = if is_sel {
            rgb(224, 242, 254)
        } else {
            COL_TEXT_MUTED
        };

        let mut lines: Vec<(String, HFONT, COLORREF)> = vec![(title, st.font_bold, text_col)];
        if let Some(label) = zone.label.as_deref().filter(|l| !l.is_empty()) {
            if zh >= line_h * 3 + s(8) {
                lines.push((label.to_string(), st.font_small, sub_col));
            }
        }
        if zh >= line_h * 2 + s(4) && !real_dim.is_empty() {
            lines.push((real_dim, st.font_small, sub_col));
        }

        let total_h = lines.len() as i32 * line_h;
        let mut ly = center_y - total_h / 2;
        for (text, font, color) in lines {
            let mut utf16: Vec<u16> = text.encode_utf16().collect();
            let mut tr = RECT {
                left: zl + s(4),
                top: ly,
                right: zr - s(4),
                bottom: ly + line_h,
            };
            unsafe {
                let old_f = SelectObject(mem_dc, HGDIOBJ(font.0));
                let _ = SetTextColor(mem_dc, color);
                let _ = DrawTextW(
                    mem_dc,
                    &mut utf16,
                    &mut tr,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                let _ = SelectObject(mem_dc, old_f);
            }
            ly += line_h;
        }
    }

    // 高亮悬停或正在拖动的分隔线
    let active_div_idx = st.hover_divider;
    if let Some(div) = active_div_idx.and_then(|i| st.dividers_draw.get(i)) {
        let div_pen = unsafe { CreatePen(PS_SOLID, s(3).max(2), COL_ZONE_SEL_BORDER) };
        unsafe {
            let old_p = SelectObject(mem_dc, HGDIOBJ(div_pen.0));
            match div.direction {
                Direction::Horizontal => {
                    let _ = MoveToEx(mem_dc, div.seam_pos_px, div.rect.top + 2, None);
                    let _ = LineTo(mem_dc, div.seam_pos_px, div.rect.bottom - 2);
                }
                Direction::Vertical => {
                    let _ = MoveToEx(mem_dc, div.rect.left + 2, div.seam_pos_px, None);
                    let _ = LineTo(mem_dc, div.rect.right - 2, div.seam_pos_px);
                }
            }
            let _ = SelectObject(mem_dc, old_p);
            let _ = DeleteObject(HGDIOBJ(div_pen.0));
        }
    }

    // 底部提示文字
    let hint = "点击选中分区  ·  拖动蓝色分隔线实时调比例  ·  右侧可改宽/高公式与标签";
    let mut hint_u16: Vec<u16> = hint.encode_utf16().collect();
    let mut hint_rc = RECT {
        left: s(10),
        top: (ch - s(22)).max(0),
        right: (cw - s(10)).max(s(10)),
        bottom: ch,
    };
    unsafe {
        let old_f = SelectObject(mem_dc, HGDIOBJ(st.font_small.0));
        let _ = SetTextColor(mem_dc, COL_TEXT_MUTED);
        let _ = DrawTextW(
            mem_dc,
            &mut hint_u16,
            &mut hint_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        let _ = SelectObject(mem_dc, old_f);
    }

    // 边框
    let border_brush = unsafe { CreateSolidBrush(COL_ZONE_BORDER) };
    unsafe {
        let _ = FrameRect(mem_dc, &bg_rc, border_brush);
        let _ = DeleteObject(HGDIOBJ(border_brush.0));
        let _ = DeleteObject(HGDIOBJ(fill_normal.0));
        let _ = DeleteObject(HGDIOBJ(fill_hover.0));
        let _ = DeleteObject(HGDIOBJ(fill_sel.0));
        let _ = DeleteObject(HGDIOBJ(pen_normal.0));
        let _ = DeleteObject(HGDIOBJ(pen_sel.0));
        let _ = BitBlt(hdc, 0, 0, cw, ch, Some(mem_dc), 0, 0, SRCCOPY);
        let _ = SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(HGDIOBJ(mem_bmp.0));
        let _ = DeleteDC(mem_dc);
    }
}

fn handle_command(
    st: &mut EditorState,
    id: i32,
    code: u16,
) -> (Option<String>, Option<HWND>, Option<AutostartMode>) {
    if st.syncing_controls {
        return (None, None, None);
    }
    let mut modal_error: Option<String> = None;
    let mut redraw_target: Option<HWND> = None;
    let mut autostart_request: Option<AutostartMode> = None;
    match (id, code) {
        (ID_TAB_ZONE, BN_CLICKED) => {
            switch_tab(st, EditorTab::Zone);
            redraw_target = Some(st.hwnd);
        }
        (ID_TAB_GLOBAL, BN_CLICKED) => {
            switch_tab(st, EditorTab::Global);
            redraw_target = Some(st.hwnd);
        }
        (ID_PRESET_COMBO, c) if c == CBN_SELCHANGE as u16 => {
            let idx = unsafe { SendMessageW(st.controls.preset_combo, CB_GETCURSEL, None, None) }.0;
            if idx >= 0 && (idx as usize) < st.draft.presets.len() {
                st.draft.active_preset_index = idx as usize;
                st.selected_path = first_zone_path(&st.draft.presets[idx as usize].root);
                st.formula_error = None;
                let prev = st.syncing_controls;
                st.syncing_controls = true;
                set_edit_text(st.controls.preset_name, &st.draft.presets[idx as usize].name);
                st.syncing_controls = prev;
                mark_dirty(st);
                refresh_after_tree_change(st, true);
                redraw_target = Some(st.hwnd);
            }
        }
        (ID_PRESET_NAME, c) if c == EN_CHANGE as u16 => {
            let name = get_edit_text(st.controls.preset_name);
            let trimmed = name.trim().to_string();
            if let Some(p) = st.draft.presets.get_mut(st.draft.active_preset_index) {
                p.name = if trimmed.is_empty() {
                    "未命名布局".to_string()
                } else {
                    trimmed
                };
            }
            mark_dirty(st);
            let idx = st.draft.active_preset_index;
            let prev = st.syncing_controls;
            st.syncing_controls = true;
            unsafe {
                let _ = SendMessageW(st.controls.preset_combo, CB_RESETCONTENT, None, None);
                for preset in &st.draft.presets {
                    let wide = to_wide(&preset.name);
                    let _ = SendMessageW(
                        st.controls.preset_combo,
                        CB_ADDSTRING,
                        None,
                        Some(LPARAM(wide.as_ptr() as isize)),
                    );
                }
                let _ = SendMessageW(
                    st.controls.preset_combo,
                    CB_SETCURSEL,
                    Some(WPARAM(idx)),
                    None,
                );
            }
            st.syncing_controls = prev;
        }
        (ID_BTN_NEW_PRESET, BN_CLICKED) => {
            let new_idx = st.draft.presets.len() + 1;
            let preset = LayoutPreset {
                name: format!("自定义布局 {new_idx}"),
                root: LayoutNode::split(
                    Direction::Horizontal,
                    vec![("50", LayoutNode::zone(None)), ("50", LayoutNode::zone(None))],
                ),
            };
            st.draft.presets.push(preset);
            st.draft.active_preset_index = st.draft.presets.len() - 1;
            st.selected_path = first_zone_path(&st.draft.presets[st.draft.active_preset_index].root);
            st.formula_error = None;
            mark_dirty(st);
            sync_preset_combo(st);
            refresh_after_tree_change(st, true);
            redraw_target = Some(st.hwnd);
        }
        (ID_BTN_DUP_PRESET, BN_CLICKED) => {
            if let Some(cur) = st.draft.active_preset().cloned() {
                let copy = LayoutPreset {
                    name: format!("{} (副本)", cur.name),
                    root: cur.root,
                };
                st.draft.presets.push(copy);
                st.draft.active_preset_index = st.draft.presets.len() - 1;
                st.selected_path = first_zone_path(&st.draft.presets[st.draft.active_preset_index].root);
                st.formula_error = None;
                mark_dirty(st);
                sync_preset_combo(st);
                refresh_after_tree_change(st, true);
                redraw_target = Some(st.hwnd);
            }
        }
        (ID_BTN_DEL_PRESET, BN_CLICKED) => {
            if st.draft.presets.len() <= 1 {
                set_status(st, "至少需要保留 1 套布局预设", StatusTone::Error);
                return (None, None, None);
            }
            st.draft.presets.remove(st.draft.active_preset_index);
            if st.draft.active_preset_index >= st.draft.presets.len() {
                st.draft.active_preset_index = st.draft.presets.len() - 1;
            }
            st.selected_path = first_zone_path(&st.draft.presets[st.draft.active_preset_index].root);
            st.formula_error = None;
            mark_dirty(st);
            sync_preset_combo(st);
            refresh_after_tree_change(st, true);
            redraw_target = Some(st.hwnd);
        }
        (ID_EDIT_FORMULA, c) if c == EN_CHANGE as u16 => {
            let text = get_edit_text(st.controls.edit_formula);
            if let Err(err) = parse_size(&text) {
                st.formula_error = Some(format!("公式错误：{err}"));
                set_edit_text(st.controls.lbl_formula_err, st.formula_error.as_deref().unwrap_or(""));
                publish_theme(st);
                unsafe {
                    let _ = InvalidateRect(Some(st.controls.lbl_formula_err), None, true);
                }
                return (None, None, None);
            }
            if let Some(p) = st.draft.presets.get_mut(st.draft.active_preset_index) {
                match set_zone_size(&mut p.root, &st.selected_path, &text) {
                    Ok(()) => {
                        st.formula_error = None;
                        set_edit_text(st.controls.lbl_formula_err, FORMULA_GUIDE_TEXT);
                        publish_theme(st);
                        mark_dirty(st);
                        recompute_canvas_geometry(st);
                        if let Some(z) = st.zones_real.iter().find(|z| z.path == st.selected_path) {
                            let info = format!(
                                "分区 #{}  ·  {} × {} px（实际工作区）",
                                z.index,
                                z.rect.width(),
                                z.rect.height()
                            );
                            set_edit_text(st.controls.lbl_zone_info, &info);
                        }
                        unsafe {
                            let _ = InvalidateRect(Some(st.controls.canvas), None, false);
                            let _ = InvalidateRect(Some(st.controls.lbl_formula_err), None, true);
                        }
                    }
                    Err(err) => {
                        st.formula_error = Some(err);
                        set_edit_text(st.controls.lbl_formula_err, st.formula_error.as_deref().unwrap_or(""));
                        publish_theme(st);
                        unsafe {
                            let _ = InvalidateRect(Some(st.controls.lbl_formula_err), None, true);
                        }
                    }
                }
            }
        }
        (ID_EDIT_LABEL, c) if c == EN_CHANGE as u16 => {
            let text = get_edit_text(st.controls.edit_label);
            if let Some(p) = st.draft.presets.get_mut(st.draft.active_preset_index) {
                if set_zone_label(&mut p.root, &st.selected_path, Some(text)).is_ok() {
                    mark_dirty(st);
                    recompute_canvas_geometry(st);
                    unsafe {
                        let _ = InvalidateRect(Some(st.controls.canvas), None, false);
                    }
                }
            }
        }
        (ID_BTN_SPLIT_V, BN_CLICKED) => {
            apply_tree_op(st, |root, path| {
                split_zone(root, path, Direction::Horizontal)
            });
            redraw_target = Some(st.hwnd);
        }
        (ID_BTN_SPLIT_H, BN_CLICKED) => {
            apply_tree_op(st, |root, path| {
                split_zone(root, path, Direction::Vertical)
            });
            redraw_target = Some(st.hwnd);
        }
        (ID_BTN_EQUALIZE, BN_CLICKED) => {
            let path = st.selected_path.clone();
            let res = st
                .draft
                .presets
                .get_mut(st.draft.active_preset_index)
                .ok_or_else(|| "没有当前预设".to_string())
                .and_then(|p| equalize_siblings(&mut p.root, &path));
            match res {
                Ok(()) => {
                    mark_dirty(st);
                    refresh_after_tree_change(st, true);
                }
                Err(err) => set_status(st, err, StatusTone::Error),
            }
            redraw_target = Some(st.hwnd);
        }
        (ID_BTN_ADD_SIBLING, BN_CLICKED) => {
            apply_tree_op(st, add_sibling_zone);
            redraw_target = Some(st.hwnd);
        }
        (ID_BTN_DELETE_ZONE, BN_CLICKED) => {
            apply_tree_op(st, delete_zone);
            redraw_target = Some(st.hwnd);
        }
        (ID_EDIT_GAP, c) if c == EN_CHANGE as u16 => {
            let text = get_edit_text(st.controls.edit_gap);
            if let Ok(val) = text.trim().parse::<i32>() {
                st.draft.zone_gap_px = val.clamp(0, 64);
                mark_dirty(st);
                recompute_canvas_geometry(st);
                unsafe {
                    let _ = InvalidateRect(Some(st.controls.canvas), None, false);
                }
            }
        }
        (ID_EDIT_MAX_RATIO, c) if c == EN_CHANGE as u16 => {
            let text = get_edit_text(st.controls.edit_max_ratio);
            if let Ok(pct) = text.trim().parse::<f64>() {
                let clamped = (pct / 100.0).clamp(0.10, HARD_MAX_DOCK_RATIO);
                st.draft.max_dock_ratio = clamped;
                mark_dirty(st);
            }
        }
        (ID_CHK_FILL_HEIGHT, BN_CLICKED) => {
            let checked =
                unsafe { SendMessageW(st.controls.chk_fill_height, BM_GETCHECK, None, None) }.0
                    == BST_CHECKED as isize;
            st.draft.dock_fill_height = checked;
            mark_dirty(st);
        }
        (ID_EDIT_GOLDEN_TIERS, c) if c == EN_CHANGE as u16 => {
            let text = get_edit_text(st.controls.edit_golden_tiers);
            match parse_golden_percents(&text) {
                Ok(values) => {
                    st.draft.golden_center_percents = values;
                    st.golden_error = None;
                    set_edit_text(st.controls.lbl_golden_hint, GOLDEN_GUIDE_TEXT);
                    publish_theme(st);
                    mark_dirty(st);
                }
                Err(err) => {
                    st.golden_error = Some(err.clone());
                    set_edit_text(st.controls.lbl_golden_hint, &err);
                    publish_theme(st);
                }
            }
            unsafe {
                let _ = InvalidateRect(Some(st.controls.lbl_golden_hint), None, true);
            }
        }
        (ID_CHK_GOLDEN_ADAPT, BN_CLICKED) => {
            let checked =
                unsafe { SendMessageW(st.controls.chk_golden_adapt, BM_GETCHECK, None, None) }.0
                    == BST_CHECKED as isize;
            st.draft.golden_center_adapt_dock = checked;
            mark_dirty(st);
        }
        (ID_CHK_ENABLE_HOTKEYS, BN_CLICKED) => {
            let checked =
                unsafe { SendMessageW(st.controls.chk_enable_hotkeys, BM_GETCHECK, None, None) }.0
                    == BST_CHECKED as isize;
            st.draft.enable_hotkeys = checked;
            mark_dirty(st);
        }
        (ID_CHK_SUPPRESS_SNAP, BN_CLICKED) => {
            let checked =
                unsafe { SendMessageW(st.controls.chk_suppress_snap, BM_GETCHECK, None, None) }.0
                    == BST_CHECKED as isize;
            st.draft.suppress_windows_snap = checked;
            mark_dirty(st);
        }
        (ID_CHK_AUTOSTART, BN_CLICKED) => {
            let checked =
                unsafe { SendMessageW(st.controls.chk_autostart, BM_GETCHECK, None, None) }.0
                    == BST_CHECKED as isize;
            autostart_request = Some(if checked {
                AutostartMode::Standard
            } else {
                AutostartMode::Disabled
            });
        }
        (ID_CHK_AUTOSTART_ADMIN, BN_CLICKED) => {
            let checked = unsafe {
                SendMessageW(st.controls.chk_autostart_admin, BM_GETCHECK, None, None)
            }
            .0 == BST_CHECKED as isize;
            let request = if checked {
                AutostartMode::Elevated
            } else if st.autostart_status.mode == AutostartMode::Elevated {
                AutostartMode::Standard
            } else {
                AutostartMode::Disabled
            };
            autostart_request = Some(request);
        }
        (ID_BTN_APPLY, BN_CLICKED) => {
            if let Some(err) = st.formula_error.clone() {
                set_status(st, format!("请先修正公式：{err}"), StatusTone::Error);
                return (None, None, None);
            }
            if let Some(err) = st.golden_error.clone() {
                set_status(st, format!("请先修正黄金居中档位：{err}"), StatusTone::Error);
                return (None, None, None);
            }
            match st.draft.clone().sanitized() {
                Ok(clean) => {
                    if let Err(err) = clean.save() {
                        set_status(st, format!("保存失败：{err}"), StatusTone::Error);
                        modal_error = Some(err);
                    } else {
                        st.saved_config = clean.clone();
                        st.draft = clean.clone();
                        st.dirty = false;
                        sync_all_controls(st);
                        set_status(st, "✓ 已保存并立即生效（layouts.json 已更新）", StatusTone::Ok);
                        APPLIED_CONFIG.with(|cell| {
                            *cell.borrow_mut() = Some(clean);
                        });
                        if !st.msg_hwnd.0.is_null() {
                            unsafe {
                                let _ = PostMessageW(
                                    Some(st.msg_hwnd),
                                    WM_APP_EDITOR_APPLIED,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        }
                        redraw_target = Some(st.hwnd);
                    }
                }
                Err(err) => {
                    set_status(st, format!("校验失败：{err}"), StatusTone::Error);
                }
            }
        }
        (ID_BTN_REVERT, BN_CLICKED) => {
            st.draft = st.saved_config.clone();
            st.selected_path = st
                .draft
                .active_preset()
                .map(|p| first_zone_path(&p.root))
                .unwrap_or_default();
            st.formula_error = None;
            st.golden_error = None;
            st.dirty = false;
            sync_all_controls(st);
            set_status(st, "已还原到上次保存的配置", StatusTone::Normal);
            unsafe {
                let _ = InvalidateRect(Some(st.controls.canvas), None, false);
            }
            redraw_target = Some(st.hwnd);
        }
        (ID_BTN_CLOSE, BN_CLICKED) => {
            let hwnd = st.hwnd;
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        _ => {}
    }
    (modal_error, redraw_target, autostart_request)
}

fn apply_tree_op<F>(st: &mut EditorState, op: F)
where
    F: FnOnce(&mut LayoutNode, &[usize]) -> Result<ZonePath, String>,
{
    let path = st.selected_path.clone();
    let res = st
        .draft
        .presets
        .get_mut(st.draft.active_preset_index)
        .ok_or_else(|| "没有当前预设".to_string())
        .and_then(|p| op(&mut p.root, &path));
    match res {
        Ok(new_path) => {
            st.selected_path = new_path;
            mark_dirty(st);
            refresh_after_tree_change(st, true);
        }
        Err(err) => set_status(st, err, StatusTone::Error),
    }
}

unsafe extern "system" fn editor_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_GETMINMAXINFO => {
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let scale = |dip: i32| ((f64::from(dip) * f64::from(dpi)) / 96.0).round() as i32;
            let desired_min_w = scale(760);
            let desired_min_h = scale(480);
            let min_w = MonitorInfo::from_window(hwnd)
                .map(|monitor| {
                    desired_min_w.min(
                        monitor
                            .rc_work
                            .width()
                            .saturating_sub(scale(40))
                            .max(1),
                    )
                })
                .unwrap_or(desired_min_w);
            let min_h = MonitorInfo::from_window(hwnd)
                .map(|monitor| {
                    desired_min_h.min(
                        monitor
                            .rc_work
                            .height()
                            .saturating_sub(scale(40))
                            .max(1),
                    )
                })
                .unwrap_or(desired_min_h);
            let mmi = lparam.0 as *mut MINMAXINFO;
            if !mmi.is_null() {
                (*mmi).ptMinTrackSize.x = min_w;
                (*mmi).ptMinTrackSize.y = min_h;
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xffff) as i32;
            let suggested = lparam.0 as *const RECT;
            if !suggested.is_null() {
                let rc = *suggested;
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    rc.left,
                    rc.top,
                    (rc.right - rc.left).max(1),
                    (rc.bottom - rc.top).max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOCOPYBITS | SWP_NOREDRAW,
                );
            }
            with_editor_mut(|st| rebuild_fonts_for_dpi(st, new_dpi));
            redraw_tree(hwnd);
            LRESULT(0)
        }
        WM_SIZE => {
            with_editor_mut(|st| {
                let new_dpi = GetDpiForWindow(hwnd) as i32;
                if new_dpi >= 96 && new_dpi != st.dpi {
                    rebuild_fonts_for_dpi(st, new_dpi);
                } else {
                    layout_controls(st);
                }
                let _ = InvalidateRect(Some(st.controls.canvas), None, false);
            });
            redraw_tree(hwnd);
            LRESULT(0)
        }
        WM_COMMAND => {
            let raw = wparam.0 as u32;
            let id = (raw & 0xffff) as i32;
            let code = ((raw >> 16) & 0xffff) as u16;
            let (modal_error, redraw_target, autostart_request) =
                with_editor_mut(|st| handle_command(st, id, code))
                    .unwrap_or((None, None, None));
            if let Some(requested) = autostart_request {
                // UAC 提示会阻塞并可能重入消息循环，绝不能在 with_editor_mut 的闭包内调用。
                let (fresh_status, note) = match autostart::apply_mode(hwnd, requested) {
                    Ok(status) => (status, None),
                    Err(AutostartError::UserCancelled) => (
                        autostart::query_status(),
                        Some((
                            "已取消管理员授权，计划任务未更改".to_string(),
                            StatusTone::Dirty,
                        )),
                    ),
                    Err(AutostartError::Failed(message)) => (
                        autostart::query_status(),
                        Some((format!("自启设置失败：{message}"), StatusTone::Error)),
                    ),
                };
                let panel = with_editor_mut(|st| {
                    st.autostart_status = fresh_status;
                    st.autostart_note = note;
                    sync_autostart_controls(st);
                    st.controls.panel
                });
                if let Some(panel) = panel {
                    redraw_tree(panel);
                }
            }
            if let Some(target) = redraw_target {
                redraw_tree(target);
            }
            if let Some(err) = modal_error {
                let msg = to_wide(&err);
                let _ = MessageBoxW(
                    Some(hwnd),
                    PCWSTR(msg.as_ptr()),
                    w!("ZoneDock 保存失败"),
                    MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
                );
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = HDC(wparam.0 as *mut core::ffi::c_void);
            let ctrl = lparam.0;
            let theme = EDITOR_THEME.with(Cell::get);
            if theme.brush_bg == 0 {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let _ = SetBkMode(hdc, OPAQUE);
            let _ = SetBkColor(hdc, COL_BG);
            let color = if ctrl == theme.lbl_formula_err {
                if theme.formula_has_error {
                    COL_ERR
                } else {
                    COL_TEXT_MUTED
                }
            } else if ctrl == theme.lbl_golden_hint {
                if theme.golden_has_error {
                    COL_ERR
                } else {
                    COL_TEXT_MUTED
                }
            } else if ctrl == theme.lbl_autostart_hint {
                match theme.autostart_tone {
                    StatusTone::Normal => COL_TEXT_MUTED,
                    StatusTone::Ok => COL_OK,
                    StatusTone::Dirty => COL_WARN,
                    StatusTone::Error => COL_ERR,
                }
            } else if theme.hint_labels.contains(&ctrl) {
                COL_TEXT_MUTED
            } else if ctrl == theme.lbl_status {
                match theme.status_tone {
                    StatusTone::Normal => COL_TEXT_MUTED,
                    StatusTone::Dirty => COL_WARN,
                    StatusTone::Ok => COL_OK,
                    StatusTone::Error => COL_ERR,
                }
            } else {
                COL_TEXT
            };
            let _ = SetTextColor(hdc, color);
            LRESULT(theme.brush_bg)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut core::ffi::c_void);
            let theme = EDITOR_THEME.with(Cell::get);
            if theme.brush_panel == 0 {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let _ = SetTextColor(hdc, COL_TEXT);
            let _ = SetBkColor(hdc, COL_PANEL);
            LRESULT(theme.brush_panel)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 as u32 >> 16) & 0xffff) as u16 as i16;
            if delta != 0 {
                let (cursor_x, cursor_y) = mouse_xy(lparam);
                let notches = (i32::from(delta).abs() / 120).max(1);
                let direction = if delta > 0 { -1 } else { 1 };
                let target = with_editor_mut(|st| {
                    if st.panel_max_scroll <= 0 {
                        return None;
                    }
                    let mut rc = RECT::default();
                    if unsafe { GetWindowRect(st.controls.panel, &mut rc) }.is_err() {
                        return None;
                    }
                    if cursor_x < rc.left
                        || cursor_x >= rc.right
                        || cursor_y < rc.top
                        || cursor_y >= rc.bottom
                    {
                        return None;
                    }
                    let dpi = st.dpi.max(96);
                    let step = ((36.0 * f64::from(dpi)) / 96.0).round() as i32;
                    scroll_panel_by(st, direction * step * notches);
                    Some(st.controls.panel)
                })
                .flatten();
                if let Some(panel) = target {
                    redraw_tree(panel);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let dirty = EDITOR_STATE.with(|cell| {
                cell.try_borrow()
                    .ok()
                    .and_then(|b| b.as_ref().map(|st| st.dirty))
                    .unwrap_or(false)
            });
            if dirty {
                let choice = MessageBoxW(
                    Some(hwnd),
                    w!("当前有未保存的布局修改，确定放弃并关闭吗？"),
                    w!("ZoneDock"),
                    MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND,
                );
                if choice.0 != IDYES {
                    return LRESULT(0);
                }
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            clear_theme();
            EDITOR_STATE.with(|cell| {
                if let Ok(mut slot) = cell.try_borrow_mut() {
                    if let Some(mut st) = slot.take() {
                        st.free_gdi();
                    }
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_panel_scroll, merge_external_config, project_rect_to_canvas};
    use crate::config::Config;
    use crate::layout::editor_ops::compute_editor_geometry;
    use crate::layout::tree::{Direction, LayoutNode, SplitChild};
    use crate::layout::Rect;

    #[test]
    fn panel_scroll_clamps_and_hides_when_viewport_fits() {
        assert_eq!(compute_panel_scroll(320, 500, 0), (0, 0));
        assert_eq!(compute_panel_scroll(320, 320, 40), (0, 0));
        assert_eq!(compute_panel_scroll(520, 320, 0), (0, 200));
        assert_eq!(compute_panel_scroll(520, 320, 999), (200, 200));
        assert_eq!(compute_panel_scroll(520, 320, -30), (0, 200));
        assert_eq!(compute_panel_scroll(0, 0, 80), (0, 0));
        assert_eq!(compute_panel_scroll(100, -10, 50), (50, 100));
    }

    #[test]
    fn merge_external_config_replaces_clean_draft_only() {
        let mut saved = Config::default();
        let mut incoming = Config::default();
        incoming.zone_gap_px = 17;
        let mut draft = Config::default();

        assert!(merge_external_config(&mut saved, &mut draft, false, &incoming));
        assert_eq!(saved.zone_gap_px, 17);
        assert_eq!(draft.zone_gap_px, 17);

        draft.zone_gap_px = 42;
        assert!(!merge_external_config(&mut saved, &mut draft, true, &incoming));
        assert_eq!(saved.zone_gap_px, 17);
        assert_eq!(draft.zone_gap_px, 42);
    }

    #[test]
    fn dip_zone_projects_from_real_work_to_draw_work_proportionally() {
        let root = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![
                SplitChild {
                    size: "100dip".to_string(),
                    node: LayoutNode::zone(None),
                },
                SplitChild {
                    size: "auto".to_string(),
                    node: LayoutNode::zone(None),
                },
            ],
        };
        let real_work = Rect::new(0, 0, 1920, 1040);
        let draw_work = Rect::new(10, 10, 610, 336);
        let (zones_real, dividers_real) =
            compute_editor_geometry(&root, real_work, 144, 0).unwrap();
        assert_eq!(zones_real[0].rect.width(), 150);
        let projected = project_rect_to_canvas(zones_real[0].rect, real_work, draw_work);
        let share = f64::from(projected.width()) / f64::from(draw_work.width());
        assert!((share - 0.078).abs() < 0.002, "share was {share}");
        assert!((share - 0.25).abs() > 0.1);
        let projected_divs =
            super::project_dividers_to_canvas(&dividers_real, real_work, draw_work, 144);
        assert_eq!(projected_divs.len(), 1);
        assert!(projected_divs[0]
            .rect
            .contains(projected_divs[0].seam_pos_px, draw_work.top + 1));
    }
}

fn scroll_panel_by(st: &mut EditorState, delta: i32) -> bool {
    let target = st.panel_scroll_y.saturating_add(delta);
    let (clamped, _) = compute_panel_scroll(st.panel_content_h, panel_size(st).1, target);
    if clamped != st.panel_scroll_y {
        st.panel_scroll_y = clamped;
        layout_panel_contents(st);
        true
    } else {
        false
    }
}

unsafe extern "system" fn panel_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLOREDIT => {
            if let Ok(parent) = GetParent(hwnd) {
                return SendMessageW(parent, msg, Some(wparam), Some(lparam));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_VSCROLL => {
            let cmd = (wparam.0 as u32 & 0xffff) as i32;
            let thumb_pos = ((wparam.0 as u32 >> 16) & 0xffff) as i32;
            let target = with_editor_mut(|st| {
                let dpi = st.dpi.max(96);
                let line = ((36.0 * f64::from(dpi)) / 96.0).round() as i32;
                let viewport = panel_size(st).1;
                let page = (viewport - line).max(line);
                let delta = if cmd == SB_LINEUP.0 {
                    -line
                } else if cmd == SB_LINEDOWN.0 {
                    line
                } else if cmd == SB_PAGEUP.0 {
                    -page
                } else if cmd == SB_PAGEDOWN.0 {
                    page
                } else if cmd == SB_THUMBTRACK.0 || cmd == SB_THUMBPOSITION.0 {
                    let (clamped, _) =
                        compute_panel_scroll(st.panel_content_h, viewport, thumb_pos);
                    clamped - st.panel_scroll_y
                } else {
                    0
                };
                if delta != 0 && scroll_panel_by(st, delta) {
                    Some(st.controls.panel)
                } else {
                    None
                }
            })
            .flatten();
            if let Some(panel) = target {
                redraw_tree(panel);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 as u32 >> 16) & 0xffff) as u16 as i16;
            if delta != 0 {
                let notches = (i32::from(delta).abs() / 120).max(1);
                let direction = if delta > 0 { -1 } else { 1 };
                let target = with_editor_mut(|st| {
                    let dpi = st.dpi.max(96);
                    let step = ((36.0 * f64::from(dpi)) / 96.0).round() as i32;
                    if scroll_panel_by(st, direction * step * notches) {
                        Some(st.controls.panel)
                    } else {
                        None
                    }
                })
                .flatten();
                if let Some(panel) = target {
                    redraw_tree(panel);
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn mouse_xy(lparam: LPARAM) -> (i32, i32) {
    let raw = lparam.0 as u32;
    let x = (raw & 0xffff) as u16 as i16 as i32;
    let y = ((raw >> 16) & 0xffff) as u16 as i16 as i32;
    (x, y)
}

unsafe extern "system" fn canvas_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            with_editor_mut(|st| {
                paint_canvas(st, hdc);
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let cursor_id = EDITOR_STATE.with(|cell| {
                let borrow = cell.try_borrow().ok()?;
                let st = borrow.as_ref()?;
                let div_idx = st.hover_divider?;
                let div = st.dividers_draw.get(div_idx)?;
                Some(match div.direction {
                    Direction::Horizontal => IDC_SIZEWE,
                    Direction::Vertical => IDC_SIZENS,
                })
            });
            let wanted = match cursor_id {
                Some(id) => id,
                None => {
                    let over_zone = EDITOR_STATE.with(|cell| {
                        cell.try_borrow()
                            .ok()
                            .and_then(|b| b.as_ref().map(|st| st.hover_zone.is_some()))
                            .unwrap_or(false)
                    });
                    if over_zone {
                        IDC_HAND
                    } else {
                        IDC_ARROW
                    }
                }
            };
            if let Ok(cur) = LoadCursorW(None, wanted) {
                let _ = SetCursor(Some(cur));
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = mouse_xy(lparam);
            let (captured, redraw_target) = with_editor_mut(|st| {
                if let Some(div_idx) = find_divider_at(st, x, y) {
                    let div = st.dividers_draw[div_idx].clone();
                    let (pair_start_px, pair_span_px) = pair_bounds_for_divider(st, &div);
                    st.dragging_divider = Some(DragDividerState {
                        split_path: div.split_path,
                        direction: div.direction,
                        left_index: div.left_index,
                        pair_start_px,
                        pair_span_px,
                    });
                    st.hover_divider = Some(div_idx);
                    return (true, None);
                }
                let mut redraw_target = None;
                if let Some(z_idx) = find_zone_at(st, x, y) {
                    st.selected_path = st.zones_draw[z_idx].path.clone();
                    st.formula_error = None;
                    if st.active_tab != EditorTab::Zone {
                        switch_tab(st, EditorTab::Zone);
                        redraw_target = Some(st.hwnd);
                    }
                    sync_zone_inspector(st);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                (false, redraw_target)
            })
            .unwrap_or((false, None));
            if captured {
                let _ = SetCapture(hwnd);
            }
            if let Some(target) = redraw_target {
                redraw_tree(target);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = mouse_xy(lparam);
            with_editor_mut(|st| {
                if let Some(drag) = st.dragging_divider.clone() {
                    let pos = match drag.direction {
                        Direction::Horizontal => x,
                        Direction::Vertical => y,
                    };
                    let ratio = f64::from(pos - drag.pair_start_px)
                        / f64::from(drag.pair_span_px.max(1));
                    let res = st
                        .draft
                        .presets
                        .get_mut(st.draft.active_preset_index)
                        .ok_or_else(|| "没有当前预设".to_string())
                        .and_then(|p| drag_divider(&mut p.root, &drag.split_path, drag.left_index, ratio));
                    match res {
                        Ok(()) => {
                            mark_dirty(st);
                            recompute_canvas_geometry(st);
                            sync_zone_inspector(st);
                            st.hover_divider = st.dividers_draw.iter().position(|d| {
                                d.split_path == drag.split_path && d.left_index == drag.left_index
                            });
                            let _ = InvalidateRect(Some(hwnd), None, false);
                        }
                        Err(err) => {
                            set_status(st, err, StatusTone::Error);
                        }
                    }
                    return;
                }
                let new_div = find_divider_at(st, x, y);
                let new_zone = find_zone_at(st, x, y);
                if new_div != st.hover_divider || new_zone != st.hover_zone {
                    st.hover_divider = new_div;
                    st.hover_zone = new_zone;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let was_dragging =
                with_editor_mut(|st| st.dragging_divider.take().is_some()).unwrap_or(false);
            if was_dragging {
                let _ = ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            with_editor_mut(|st| st.dragging_divider = None);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
