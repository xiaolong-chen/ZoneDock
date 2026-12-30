//! 程序化托盘图标与右键菜单、全局热键回调命令、Shell 打开配置。

use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, SetLastError, HINSTANCE, HWND, LPARAM, POINT, WIN32_ERROR, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
    DIB_RGB_COLORS, HGDIOBJ,
};
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    GetSystemMetrics, LoadImageW, MessageBoxW, PostMessageW, SetForegroundWindow, TrackPopupMenu,
    HICON, ICONINFO, IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, MB_ICONERROR, MB_ICONINFORMATION, MB_OK,
    MB_SETFOREGROUND, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, SM_CXSMICON,
    SM_CYSMICON, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_NULL,
};

pub const APP_ICON_RES_ID: u16 = 1;
pub const WM_APP_TRAY: u32 = WM_APP + 1;
const TRAY_ICON_ID: u32 = 1;
const MENU_ID_OPEN: u32 = 1;
const MENU_ID_RELOAD: u32 = 2;
const MENU_ID_RELEASE: u32 = 3;
const MENU_ID_EXIT: u32 = 4;
const MENU_ID_HELP: u32 = 5;
const MENU_ID_EDITOR: u32 = 6;
const MENU_ID_RESTART_ADMIN: u32 = 7;
const MENU_ID_TOGGLE_HOTKEYS: u32 = 8;
const MENU_ID_PRESET_BASE: u32 = 1000;

static HELP_OPEN: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    SelectPreset(usize),
    OpenEditor,
    OpenConfig,
    ReloadConfig,
    ToggleHotkeys,
    ReleaseAll,
    ShowHelp,
    RestartAsAdmin,
    Exit,
}

pub struct Tray {
    hwnd: HWND,
    hicon: HICON,
    added: bool,
}

/// 仅 `ERROR_ACCESS_DENIED (5)`（如低完整性沙箱目录）视为致命错误并弹窗退出；
/// 开机早于 explorer.exe 任务栏就绪时的 `0x80004005 (E_FAIL)`、`1460 (ERROR_TIMEOUT)` 等
/// 属于瞬态错误，允许后台延迟重试并监听 `TaskbarCreated`。
pub fn is_fatal_tray_error(code: u32) -> bool {
    code == 5
}

impl Tray {
    pub fn new(hwnd: HWND, hinstance: HINSTANCE) -> Result<Self, String> {
        let width = unsafe { GetSystemMetrics(SM_CXSMICON) };
        let height = unsafe { GetSystemMetrics(SM_CYSMICON) };
        let hicon = match load_app_icon_sized(hinstance, width, height, false) {
            Some(icon) => icon,
            None => create_app_icon()?,
        };
        let mut tray = Self {
            hwnd,
            hicon,
            added: false,
        };
        let initial_tip = "ZoneDock — 左右贴边停靠 · 公式分屏";
        if let Err(code) = tray.install_with_tip(initial_tip, 3) {
            if is_fatal_tray_error(code) {
                unsafe {
                    let _ = DestroyIcon(tray.hicon);
                }
                tray.hicon = HICON(null_mut());
                return Err(
                    "Shell_NotifyIconW(NIM_ADD) 添加托盘图标失败（Win32 错误 5：拒绝访问 / UIPI 拦截）。\n\n\
                     原因：当前目录带有 Windows 低完整性（Low Mandatory Level）沙箱标记，低权限进程无法注册托盘图标或移动普通程序窗口。\n\n\
                     解决办法：请将 ZoneDock.exe「复制」到桌面或普通可写文件夹后再双击运行。"
                        .to_string(),
                );
            }
            return Ok(tray);
        }
        let _ = tray.set_tip(initial_tip);
        Ok(tray)
    }

    fn notification_data(&self, tip: Option<&str>) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: self.hicon,
            ..Default::default()
        };
        if let Some(tip) = tip {
            fill_wide_buffer(&mut data.szTip, tip);
        }
        data
    }

    fn install_with_tip(&mut self, tip: &str, max_attempts: usize) -> Result<(), u32> {
        let data = self.notification_data(Some(tip));
        let mut last_err = 0_u32;
        for attempt in 0..max_attempts {
            unsafe { SetLastError(WIN32_ERROR(0)) };
            if unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
                self.added = true;
                return Ok(());
            }
            last_err = unsafe { GetLastError() }.0;
            if !is_fatal_tray_error(last_err) && attempt + 1 < max_attempts {
                // 开机早于 explorer.exe 任务栏就绪：Shell 可能尚未接受 NIM_ADD，短暂重试。
                std::thread::sleep(Duration::from_millis(150));
                continue;
            }
            break;
        }
        self.added = false;
        Err(last_err)
    }

    pub fn is_added(&self) -> bool {
        self.added
    }

    pub fn try_install(&mut self, tip: &str) -> bool {
        let data = self.notification_data(Some(tip));
        unsafe { SetLastError(WIN32_ERROR(0)) };
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool();
        self.added = added;
        added
    }

    /// Explorer 重启后任务栏图标会丢失；收到 TaskbarCreated 时重新添加。
    pub fn reinstall(&mut self, tip: &str) -> bool {
        self.added = false;
        self.try_install(tip)
    }

    pub fn set_tip(&self, tip: &str) -> bool {
        if !self.added {
            return false;
        }
        let data = self.notification_data(Some(tip));
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool()
    }

    pub fn remove(&mut self) {
        if self.added {
            let data = self.notification_data(None);
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            }
            self.added = false;
        }
    }
}

/// Load the embedded application icon at a specific size.  Shared handles are
/// owned by the system and must not be destroyed; non-shared handles belong
/// to the caller.
pub fn load_app_icon_sized(
    hinstance: HINSTANCE,
    width: i32,
    height: i32,
    shared: bool,
) -> Option<HICON> {
    let flags = if shared {
        LR_DEFAULTCOLOR | LR_SHARED
    } else {
        LR_DEFAULTCOLOR
    };
    unsafe {
        LoadImageW(
            Some(hinstance),
            PCWSTR(APP_ICON_RES_ID as usize as *const u16),
            IMAGE_ICON,
            width.max(1),
            height.max(1),
            flags,
        )
    }
    .ok()
    .map(|handle| HICON(handle.0))
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.remove();
        if !self.hicon.0.is_null() {
            unsafe {
                let _ = DestroyIcon(self.hicon);
            }
            self.hicon = HICON(null_mut());
        }
    }
}

fn fill_wide_buffer<const N: usize>(buffer: &mut [u16; N], text: &str) {
    let mut index = 0_usize;
    for unit in text.encode_utf16() {
        if index + 1 >= N {
            break;
        }
        buffer[index] = unit;
        index += 1;
    }
    if index < N {
        buffer[index] = 0;
    }
}

fn fill_pixel(pixels: &mut [u32], width: i32, height: i32, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
    if x < 0 || y < 0 || x >= width || y >= height {
        return;
    }
    let alpha = u32::from(a);
    let premul_r = (u32::from(r) * alpha / 255) as u8;
    let premul_g = (u32::from(g) * alpha / 255) as u8;
    let premul_b = (u32::from(b) * alpha / 255) as u8;
    let color = (alpha << 24)
        | (u32::from(premul_r) << 16)
        | (u32::from(premul_g) << 8)
        | u32::from(premul_b);
    pixels[(y * width + x) as usize] = color;
}

fn fill_round_block(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    radius: i32,
    color: (u8, u8, u8),
) {
    for y in top..bottom {
        for x in left..right {
            let dx = if x < left + radius {
                left + radius - 1 - x
            } else if x >= right - radius {
                x - (right - radius)
            } else {
                0
            };
            let dy = if y < top + radius {
                top + radius - 1 - y
            } else if y >= bottom - radius {
                y - (bottom - radius)
            } else {
                0
            };
            if dx > 0 && dy > 0 && dx * dx + dy * dy > radius * radius {
                continue;
            }
            fill_pixel(pixels, width, height, x, y, color.0, color.1, color.2, 255);
        }
    }
}

/// 32×32 透明底图标：亮蓝左分区 + 青绿右缘停靠条，不依赖任何外部 .ico 文件。
fn create_app_icon() -> Result<HICON, String> {
    let width = 32_i32;
    let height = 32_i32;
    let mut info = BITMAPINFO::default();
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width,
        biHeight: -height,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: (width * height * 4) as u32,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    let mut bits: *mut core::ffi::c_void = null_mut();
    let color_bitmap = unsafe {
        CreateDIBSection(
            None,
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )
    }
    .map_err(|error| format!("CreateDIBSection 失败：{error}"))?;
    if bits.is_null() {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(color_bitmap.0));
        }
        return Err("CreateDIBSection 返回空像素缓冲".to_string());
    }

    let pixels =
        unsafe { std::slice::from_raw_parts_mut(bits as *mut u32, (width * height) as usize) };
    pixels.fill(0);
    // 蓝色左侧分区（略高、圆角），青色右侧停靠条（更细，象征贴边）。
    fill_round_block(pixels, width, height, 3, 5, 16, 27, 4, (59, 130, 246));
    fill_round_block(pixels, width, height, 6, 8, 13, 24, 2, (147, 197, 253));
    fill_round_block(pixels, width, height, 19, 4, 29, 28, 3, (20, 184, 166));
    fill_round_block(pixels, width, height, 23, 7, 27, 25, 2, (94, 234, 212));

    // 单色 AND mask 全 0 = 全部由彩色位图决定；每行按 WORD 对齐（32 位 -> 4 字节）。
    let mask_bytes = vec![0_u8; 4 * height as usize];
    let mask_bitmap = unsafe {
        CreateBitmap(
            width,
            height,
            1,
            1,
            Some(mask_bytes.as_ptr() as *const core::ffi::c_void),
        )
    };
    if mask_bitmap.0.is_null() {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(color_bitmap.0));
        }
        return Err("CreateBitmap 创建图标掩码失败".to_string());
    }

    let icon_info = ICONINFO {
        fIcon: BOOL(1),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bitmap,
        hbmColor: color_bitmap,
    };
    let result = unsafe { CreateIconIndirect(&icon_info) };
    unsafe {
        let _ = DeleteObject(HGDIOBJ(color_bitmap.0));
        let _ = DeleteObject(HGDIOBJ(mask_bitmap.0));
    }
    result.map_err(|error| format!("CreateIconIndirect 失败：{error}"))
}

fn append_menu_item(menu: windows::Win32::UI::WindowsAndMessaging::HMENU, flags: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS, id: usize, text: &str) -> bool {
    let wide = to_wide(text);
    unsafe { AppendMenuW(menu, flags, id, PCWSTR(wide.as_ptr())) }.is_ok()
}

/// 弹出右键菜单并返回用户选择的语义命令；在 `TrackPopupMenu` 期间调用方不得持有状态借用。
pub fn show_context_menu(
    hwnd: HWND,
    preset_names: &[String],
    active_preset_index: usize,
    hotkeys_enabled: bool,
    is_elevated: bool,
) -> Option<TrayCommand> {
    let menu = unsafe { CreatePopupMenu() }.ok()?;
    let mut built = true;
    for (index, name) in preset_names.iter().enumerate() {
        let flags = MF_STRING
            | if index == active_preset_index {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
        built &= append_menu_item(menu, flags, (MENU_ID_PRESET_BASE as usize) + index, name);
    }
    built &= unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) }.is_ok();
    built &= append_menu_item(menu, MF_STRING, MENU_ID_EDITOR as usize, "可视化编辑布局...");
    built &= append_menu_item(menu, MF_STRING, MENU_ID_OPEN as usize, "打开配置文件 (layouts.json)");
    built &= append_menu_item(menu, MF_STRING, MENU_ID_RELOAD as usize, "重新加载配置");
    built &= append_menu_item(
        menu,
        MF_STRING
            | if hotkeys_enabled {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            },
        MENU_ID_TOGGLE_HOTKEYS as usize,
        "启用全局快捷键",
    );
    built &= append_menu_item(
        menu,
        MF_STRING,
        MENU_ID_RELEASE as usize,
        "全部释放 & 重置工作区",
    );
    built &= append_menu_item(
        menu,
        MF_STRING,
        MENU_ID_HELP as usize,
        "帮助（快捷键与操作说明）",
    );
    if is_elevated {
        built &= append_menu_item(
            menu,
            MF_STRING | MF_GRAYED,
            0,
            "✓ 当前已是管理员权限",
        );
    } else {
        built &= append_menu_item(
            menu,
            MF_STRING,
            MENU_ID_RESTART_ADMIN as usize,
            "以管理员身份重启（支持 Everything 等）",
        );
    }
    built &= unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) }.is_ok();
    built &= append_menu_item(menu, MF_STRING, MENU_ID_EXIT as usize, "退出 ZoneDock");

    let mut point = POINT::default();
    let _ = unsafe { GetCursorPos(&mut point) };
    unsafe {
        let _ = SetForegroundWindow(hwnd);
    }
    let selected = if built {
        unsafe {
            TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                None,
                hwnd,
                None,
            )
        }
        .0 as u32
    } else {
        0
    };
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
    }

    match selected {
        0 => None,
        MENU_ID_EDITOR => Some(TrayCommand::OpenEditor),
        MENU_ID_OPEN => Some(TrayCommand::OpenConfig),
        MENU_ID_RELOAD => Some(TrayCommand::ReloadConfig),
        MENU_ID_TOGGLE_HOTKEYS => Some(TrayCommand::ToggleHotkeys),
        MENU_ID_RELEASE => Some(TrayCommand::ReleaseAll),
        MENU_ID_HELP => Some(TrayCommand::ShowHelp),
        MENU_ID_RESTART_ADMIN => Some(TrayCommand::RestartAsAdmin),
        MENU_ID_EXIT => Some(TrayCommand::Exit),
        id if id >= MENU_ID_PRESET_BASE => {
            let index = (id - MENU_ID_PRESET_BASE) as usize;
            if index < preset_names.len() {
                Some(TrayCommand::SelectPreset(index))
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn path_to_wide(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn open_config_file(path: &Path) -> Result<(), String> {
    let wide = path_to_wide(path);
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    if (result.0 as isize) <= 32 {
        Err(format!(
            "无法用系统默认程序打开 {}（ShellExecuteW 返回 {}）",
            path.display(),
            result.0 as isize
        ))
    } else {
        Ok(())
    }
}

/// 通过 `runas` 以管理员权限拉起新实例（附带 `--elevated-restart` 以便平滑接管单实例锁）。
/// 返回 `Ok(true)` 表示已拉起新进程（调用方应退出）；`Ok(false)` 表示用户取消了 UAC。
pub fn relaunch_as_admin() -> Result<bool, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
    let wide = path_to_wide(&exe);
    let args = w!("--elevated-restart");
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(wide.as_ptr()),
            args,
            PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    let code = result.0 as isize;
    if code > 32 {
        return Ok(true);
    }
    let last_err = unsafe { GetLastError() }.0;
    if last_err == 1223 || code == 5 {
        return Ok(false);
    }
    Err(format!(
        "请求管理员权限重启失败（ShellExecuteW 返回 {code}，错误码 {last_err}）"
    ))
}

pub fn show_error(hwnd: HWND, text: &str) {
    let wide = to_wide(text);
    unsafe {
        let _ = MessageBoxW(
            Some(hwnd),
            PCWSTR(wide.as_ptr()),
            w!("ZoneDock"),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

/// 在独立线程中弹出帮助说明，避免阻塞主线程消息循环、热键和拖拽钩子。
pub fn show_help_nonblocking() {
    if HELP_OPEN.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(|| {
        let text = "\
【纯鼠标 — 左右双向自由停靠（自动为中间腾出工作区）】
  • 拖拽到屏幕右缘「上半 50%」松手：保持当前宽度贴右停靠（超上限则压到上限）
  • 拖拽到屏幕右缘「下半 50%」松手：压到最小宽度贴右停靠（适合微信小程序）
  • 拖拽到屏幕左缘「上半 50%」松手：保持当前宽度贴左停靠（超上限则压到上限）
  • 拖拽到屏幕左缘「下半 50%」松手：压到最小宽度贴左停靠
  • 左右两侧共用停靠总宽上限；拖动停靠窗离开停靠带：自动出列并在松手处还原停靠前宽高

【纯鼠标 — 公式网格与黄金居中（方案 B）】
  • 拖拽窗口时点一下「鼠标右键」：在光标正下方弹出「✦ 黄金居中」卡片并显示分区网格
  • 卡片直接跟随光标生成：立即松手即执行黄金居中
  • 光标移开卡片：自动高亮下方公式分区，松手贴合该分区
  • 网格显示期间滚动滚轮：循环切换布局预设；光标悬停卡片时滚动切换黄金档位
  • 悬停卡片时实时预览 1.618:1 居中框（默认单档 61.8，可在编辑器增减循环档位）

【全局快捷键开关（默认关闭，避免与其他应用冲突）】
  • 默认不注册任何全局快捷键；可在托盘菜单或可视化编辑器「全局选项」勾选「启用全局快捷键」
  • 两处开关实时双向同步，关闭后立即注销全部全局快捷键
  • 启用后：Ctrl + Alt + ← / Ctrl + Alt + Shift + ←  向左停靠（Shift 版保持宽度）；若已贴右则出列还原
  • 启用后：Ctrl + Alt + → / Ctrl + Alt + Shift + →  向右停靠（Shift 版保持宽度）；若已贴左则出列还原
  • 启用后：Ctrl + Alt + 0  一键释放全部停靠窗（也可点托盘菜单）
  • 启用后：Ctrl + Alt + Tab  循环切换布局预设；Ctrl + Alt + C  黄金矩形居中

【Windows 原生贴靠（可选）】
  • 可视化编辑器「全局选项」可勾选「运行时屏蔽 Windows 原生贴靠」；默认关闭，仅内存临时生效并在退出时自动恢复

【管理管理员窗口（如 Everything、任务管理器）】
  • 若某窗口无法拖动或缩放，右键托盘图标点击「以管理员身份重启」

【自定义布局（可视化编辑器 / layouts.json）】
  • 双击托盘图标或右键菜单点击「可视化编辑布局...」：点按钮加横/竖线、拖动分隔线、改公式实时预览
  • 也可在托盘菜单点击「打开配置文件」手动修改，保存后点击「重新加载配置」立即生效
  • 支持写法：50%、50、100/2、50/3、15/20/15、469px、313dip、auto";
        let wide = to_wide(text);
        unsafe {
            let _ = MessageBoxW(
                None,
                PCWSTR(wide.as_ptr()),
                w!("ZoneDock 帮助"),
                MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
            );
        }
        HELP_OPEN.store(false, Ordering::Release);
    });
}

#[cfg(test)]
mod tests {
    use super::is_fatal_tray_error;

    #[test]
    fn fatal_tray_error_only_flags_access_denied() {
        assert!(is_fatal_tray_error(5));
        assert!(!is_fatal_tray_error(0x8000_4005));
        assert!(!is_fatal_tray_error(1460));
        assert!(!is_fatal_tray_error(0));
        assert!(!is_fatal_tray_error(2));
    }
}
