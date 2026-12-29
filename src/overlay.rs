//! 无激活、鼠标穿透的分层 Overlay：左右缘停靠预览与公式分区网格。
//! 画面完全由 CPU 写入预乘 ARGB DIBSection，再经 `UpdateLayeredWindow` 提交；不依赖外部资源。

use std::mem::size_of;
use std::ptr::null_mut;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, GetLastError, HINSTANCE, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW, SelectObject,
    SetBkMode, SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO,
    BITMAPINFOHEADER, BLENDFUNCTION, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
    FF_DONTCARE, FW_SEMIBOLD, HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, RegisterClassExW, SetWindowPos, ShowWindow, UpdateLayeredWindow,
    HWND_TOPMOST, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA, WNDCLASSEXW,
    WNDCLASS_STYLES, WNDPROC, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::dock::DockSide;
use crate::layout::tree::ComputedZone;
use crate::layout::Rect;
use crate::win32::MonitorInfo;

const OVERLAY_CLASS: PCWSTR = w!("ZoneDockOverlay");
const OVERLAY_TITLE: PCWSTR = w!("ZoneDock Overlay");
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoldenCardOverlay {
    pub card_rect: Rect,
    pub hovered: bool,
    pub preview_rect: Option<Rect>,
    pub label: String,
}

/// 纯几何：判定光标是否落在工作区的下半 50%（上半=保持宽贴边，下半=压到最窄贴边）。
pub fn is_dock_shrink_half(cursor_y: i32, work: Rect) -> bool {
    cursor_y >= work.top + work.height() / 2
}

/// 纯几何：以 `anchor` 为中心放置「✦ 黄金居中」卡片，并钳制在 `grid_area` 内防越界。
pub fn golden_card_rect_at(anchor: (i32, i32), grid_area: Rect, dpi: i32) -> Rect {
    let scale = (dpi.max(48) as f32) / 96.0;
    let pad = ((8.0 * scale).round() as i32).max(1);
    let max_w = grid_area.width().saturating_sub(pad.saturating_mul(2)).max(1);
    let max_h = grid_area.height().saturating_sub(pad.saturating_mul(2)).max(1);
    let width = ((256.0 * scale).round() as i32).min(max_w).max(1);
    let height = ((44.0 * scale).round() as i32).min(max_h).max(1);
    let clamp_range = |start: i32, end: i32, size: i32| {
        let padded_min = start.saturating_add(pad);
        let padded_max = end.saturating_sub(pad).saturating_sub(size);
        if padded_max >= padded_min {
            (padded_min, padded_max)
        } else {
            // 极小的 grid_area 连两侧边距都放不下时，优先保证卡片仍落在区域内。
            let min = start.min(end.saturating_sub(size));
            let max = end.saturating_sub(size).max(min);
            (min, max)
        }
    };
    let (min_left, max_left) = clamp_range(grid_area.left, grid_area.right, width);
    let (min_top, max_top) = clamp_range(grid_area.top, grid_area.bottom, height);
    let left = anchor.0.saturating_sub(width / 2).clamp(min_left, max_left);
    let top = anchor.1.saturating_sub(height / 2).clamp(min_top, max_top);
    Rect::new(left, top, left.saturating_add(width), top.saturating_add(height))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OverlayKey {
    Hidden,
    Dock {
        rect: Rect,
        dpi: i32,
        side: DockSide,
        shrink_selected: bool,
    },
    Grid {
        area: Rect,
        dpi: i32,
        hovered: Option<usize>,
        zones: Vec<ComputedZone>,
        preset_hint: String,
        golden: GoldenCardOverlay,
    },
}

pub struct Overlay {
    hwnd: HWND,
    key: OverlayKey,
    shown: bool,
}

impl Overlay {
    pub fn new(hinstance: HINSTANCE, wndproc: WNDPROC) -> Result<Self, String> {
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
            lpszClassName: OVERLAY_CLASS,
            hIconSm: Default::default(),
        };
        let atom = unsafe { RegisterClassExW(&class) };
        if atom == 0 {
            return Err(format!(
                "注册 Overlay 窗口类失败（Win32 错误 {}）",
                unsafe { GetLastError() }.0
            ));
        }
        let ex_style = WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE
            | WS_EX_TOPMOST;
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                OVERLAY_CLASS,
                OVERLAY_TITLE,
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .map_err(|error| format!("创建 Overlay 窗口失败：{error}"))?;
        Ok(Self {
            hwnd,
            key: OverlayKey::Hidden,
            shown: false,
        })
    }

    pub fn hide(&mut self) {
        if self.shown || self.key != OverlayKey::Hidden {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        self.key = OverlayKey::Hidden;
        self.shown = false;
    }

    /// 在停靠边界内侧显示上下对半的预览条：右缘向左展开、左缘向右展开；
    /// 上半保持当前宽，下半压到最窄。
    pub fn show_dock_preview(
        &mut self,
        monitor: &MonitorInfo,
        side: DockSide,
        boundary: i32,
        shrink_selected: bool,
    ) -> bool {
        let work = monitor.rc_work;
        if work.height() <= 0 || monitor.rc_monitor.width() <= 0 {
            self.hide();
            return false;
        }
        let scale = (monitor.dpi.max(48) as f32) / 96.0;
        let desired = (196.0 * scale).round() as i32;
        let available = match side {
            DockSide::Right => boundary.saturating_sub(monitor.rc_monitor.left).max(1),
            DockSide::Left => monitor.rc_monitor.right.saturating_sub(boundary).max(1),
        };
        let width = desired.max(1).min(available).min(work.width().max(1));
        let (left, right) = match side {
            DockSide::Right => (boundary.saturating_sub(width), boundary),
            DockSide::Left => (boundary, boundary.saturating_add(width)),
        };
        let rect = Rect::new(left, work.top, right, work.bottom);
        let key = OverlayKey::Dock {
            rect,
            dpi: monitor.dpi,
            side,
            shrink_selected,
        };
        if self.shown && self.key == key {
            return true;
        }
        if rect.width() <= 0 || rect.height() <= 0 {
            self.hide();
            return false;
        }
        let ok = render_dock_preview(self.hwnd, rect, monitor.dpi, side, shrink_selected);
        self.key = key;
        self.shown = ok;
        ok
    }

    /// 在 `overlay_area` 上画出公式分区网格、顶部「✦ 黄金居中」卡片与底部预设提示。
    pub fn show_grid(
        &mut self,
        overlay_area: Rect,
        zones: &[ComputedZone],
        hovered: Option<usize>,
        dpi: i32,
        preset_hint: &str,
        golden: &GoldenCardOverlay,
    ) -> bool {
        if zones.is_empty() || overlay_area.width() <= 0 || overlay_area.height() <= 0 {
            self.hide();
            return false;
        }
        let key = OverlayKey::Grid {
            area: overlay_area,
            dpi,
            hovered,
            zones: zones.to_vec(),
            preset_hint: preset_hint.to_string(),
            golden: golden.clone(),
        };
        if self.shown && self.key == key {
            return true;
        }
        let ok = render_grid(self.hwnd, overlay_area, zones, hovered, dpi, preset_hint, golden);
        self.key = key;
        self.shown = ok;
        ok
    }
}

#[derive(Clone, Copy)]
struct CanvasColor {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

impl CanvasColor {
    const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    fn premultiplied(self) -> u32 {
        let a = u32::from(self.a);
        let r = (u32::from(self.r) * a + 127) / 255;
        let g = (u32::from(self.g) * a + 127) / 255;
        let b = (u32::from(self.b) * a + 127) / 255;
        (a << 24) | (r << 16) | (g << 8) | b
    }
}

const GRID_FILL: CanvasColor = CanvasColor::new(15, 23, 42, 142);
const GRID_BORDER: CanvasColor = CanvasColor::new(148, 163, 184, 125);
const GRID_HOVER_FILL: CanvasColor = CanvasColor::new(14, 165, 233, 165);
const GRID_HOVER_BORDER: CanvasColor = CanvasColor::new(103, 232, 249, 255);
const DOCK_FILL: CanvasColor = CanvasColor::new(13, 148, 136, 195);
const DOCK_BORDER: CanvasColor = CanvasColor::new(94, 234, 212, 255);
const DOCK_SHRINK_FILL: CanvasColor = CanvasColor::new(217, 119, 6, 200);
const DOCK_SHRINK_BORDER: CanvasColor = CanvasColor::new(253, 224, 71, 255);
const DOCK_DIM_FILL: CanvasColor = CanvasColor::new(15, 23, 42, 130);
const DOCK_DIM_BORDER: CanvasColor = CanvasColor::new(100, 116, 139, 140);
const GOLDEN_PREVIEW_FILL: CanvasColor = CanvasColor::new(245, 158, 11, 100);
const GOLDEN_PREVIEW_BORDER: CanvasColor = CanvasColor::new(253, 224, 71, 245);
const GOLDEN_CARD_FILL: CanvasColor = CanvasColor::new(30, 41, 59, 232);
const GOLDEN_CARD_HOVER_FILL: CanvasColor = CanvasColor::new(217, 119, 6, 235);
const GOLDEN_CARD_BORDER: CanvasColor = CanvasColor::new(251, 191, 36, 255);
const PILL_BG_FILL: CanvasColor = CanvasColor::new(15, 23, 42, 215);
const TEXT_PRIMARY: CanvasColor = CanvasColor::new(248, 250, 252, 252);
const TEXT_SECONDARY: CanvasColor = CanvasColor::new(226, 232, 240, 228);

fn bitmap_info(width: i32, height: i32) -> BITMAPINFO {
    let mut info = BITMAPINFO::default();
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width,
        biHeight: -height,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: (width.max(0) as u32).saturating_mul(height.max(0) as u32).saturating_mul(4),
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    info
}

/// 32bpp top-down DIBSection + 内存 DC。像素为预乘 ARGB（小端 0xAARRGGBB）。
struct DibCanvas {
    dc: HDC,
    bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    old_bitmap: HGDIOBJ,
    pixels: *mut u32,
    len: usize,
    width: i32,
    height: i32,
}

impl DibCanvas {
    fn new(width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let info = bitmap_info(width, height);
        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.0.is_null() {
            return None;
        }
        let mut bits: *mut core::ffi::c_void = null_mut();
        let bitmap = match unsafe {
            CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        } {
            Ok(bitmap) if !bits.is_null() => bitmap,
            Ok(bitmap) => {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(bitmap.0));
                    let _ = DeleteDC(dc);
                }
                return None;
            }
            Err(_) => {
                unsafe {
                    let _ = DeleteDC(dc);
                }
                return None;
            }
        };
        let old_bitmap = unsafe { SelectObject(dc, HGDIOBJ(bitmap.0)) };
        let len = (width as usize).checked_mul(height as usize)?;
        Some(Self {
            dc,
            bitmap,
            old_bitmap,
            pixels: bits as *mut u32,
            len,
            width,
            height,
        })
    }

    fn pixels_mut(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.pixels, self.len) }
    }
}

impl Drop for DibCanvas {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.dc, self.old_bitmap);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

fn in_rounded_rect(
    x: i32,
    y: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    radii: [i32; 4],
) -> bool {
    if x < left || x >= right || y < top || y >= bottom {
        return false;
    }
    // 像素中心；半径 0 时角落按直角处理。
    let px = x as f32 + 0.5;
    let py = y as f32 + 0.5;
    let corners = [
        (left as f32 + radii[0] as f32, top as f32 + radii[0] as f32, radii[0]),
        (right as f32 - radii[1] as f32, top as f32 + radii[1] as f32, radii[1]),
        (right as f32 - radii[2] as f32, bottom as f32 - radii[2] as f32, radii[2]),
        (left as f32 + radii[3] as f32, bottom as f32 - radii[3] as f32, radii[3]),
    ];
    for (index, (cx, cy, radius)) in corners.into_iter().enumerate() {
        if radius <= 0 {
            continue;
        }
        let r_f = radius as f32;
        let in_corner_region = match index {
            0 => px < cx && py < cy,
            1 => px >= cx && py < cy,
            2 => px >= cx && py >= cy,
            _ => px < cx && py >= cy,
        };
        if in_corner_region {
            let dx = px - cx;
            let dy = py - cy;
            if dx * dx + dy * dy > r_f * r_f {
                return false;
            }
        }
    }
    true
}

fn fill_round_rect(
    buffer: &mut [u32],
    width: i32,
    height: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    radii: [i32; 4],
    color: CanvasColor,
) {
    let premul = color.premultiplied();
    let left = left.max(0);
    let top = top.max(0);
    let right = right.min(width);
    let bottom = bottom.min(height);
    for y in top..bottom {
        let row = (y * width) as usize;
        for x in left..right {
            if in_rounded_rect(x, y, left, top, right, bottom, radii) {
                buffer[row + x as usize] = premul;
            }
        }
    }
}

fn fill_round_bordered(
    buffer: &mut [u32],
    width: i32,
    height: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    radii: [i32; 4],
    border_px: i32,
    fill: CanvasColor,
    border: CanvasColor,
) {
    fill_round_rect(
        buffer, width, height, left, top, right, bottom, radii, border,
    );
    let inset = border_px.max(0);
    if inset == 0 || right - left <= inset * 2 || bottom - top <= inset * 2 {
        return;
    }
    let inner_radii = [
        (radii[0] - inset).max(0),
        (radii[1] - inset).max(0),
        (radii[2] - inset).max(0),
        (radii[3] - inset).max(0),
    ];
    fill_round_rect(
        buffer,
        width,
        height,
        left + inset,
        top + inset,
        right - inset,
        bottom - inset,
        inner_radii,
        fill,
    );
}

/// GDI 文字只负责生成灰度覆盖蒙版，再手动把 alpha 混入预乘 ARGB 画布。
struct TextPainter {
    dc: HDC,
    bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    old_bitmap: HGDIOBJ,
    pixels: *mut u32,
    width: i32,
    height: i32,
    regular: HFONT,
    semibold: HFONT,
}

impl TextPainter {
    fn new(width: i32, dpi: i32) -> Option<Self> {
        let width = width.max(1);
        let scale = (dpi.max(48) as f32) / 96.0;
        let title_px = (18.0 * scale).round().max(12.0) as i32;
        let scratch_height = (title_px * 2 + 32).max(40);
        let info = bitmap_info(width, scratch_height);
        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.0.is_null() {
            return None;
        }
        let mut bits: *mut core::ffi::c_void = null_mut();
        let bitmap = match unsafe {
            CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        } {
            Ok(bitmap) if !bits.is_null() => bitmap,
            _ => {
                unsafe {
                    let _ = DeleteDC(dc);
                }
                return None;
            }
        };
        let old_bitmap = unsafe { SelectObject(dc, HGDIOBJ(bitmap.0)) };
        unsafe {
            let _ = SetBkMode(dc, TRANSPARENT);
            let _ = SetTextColor(dc, COLORREF(0x00FF_FFFF));
        }
        let face = w!("Microsoft YaHei UI");
        let make_font = |height_px: i32, weight: i32| -> HFONT {
            unsafe {
                CreateFontW(
                    -height_px,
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
                    face,
                )
            }
        };
        let regular = make_font((14.0 * scale).round().max(11.0) as i32, 400);
        let semibold = make_font(title_px, FW_SEMIBOLD.0 as i32);
        if regular.0.is_null() || semibold.0.is_null() {
            unsafe {
                if !regular.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(regular.0));
                }
                if !semibold.0.is_null() {
                    let _ = DeleteObject(HGDIOBJ(semibold.0));
                }
                let _ = SelectObject(dc, old_bitmap);
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                let _ = DeleteDC(dc);
            }
            return None;
        }
        Some(Self {
            dc,
            bitmap,
            old_bitmap,
            pixels: bits as *mut u32,
            width,
            height: scratch_height,
            regular,
            semibold,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_into(
        &mut self,
        buffer: &mut [u32],
        overlay_w: i32,
        overlay_h: i32,
        text: &str,
        dest_x: i32,
        dest_y: i32,
        box_w: i32,
        box_h: i32,
        color: CanvasColor,
        semibold: bool,
        centered: bool,
    ) {
        let used_w = box_w.min(self.width).max(1);
        let used_h = box_h.min(self.height).max(1);
        if dest_x >= overlay_w || dest_y >= overlay_h || dest_x + used_w <= 0 || dest_y + used_h <= 0 {
            return;
        }
        let mask = unsafe { std::slice::from_raw_parts_mut(self.pixels, self.width as usize * self.height as usize) };
        // 清除本次会读取的区域（步幅是蒙版整行宽度）。
        for row in 0..used_h as usize {
            let start = row * self.width as usize;
            mask[start..start + used_w as usize].fill(0);
        }
        let mut utf16: Vec<u16> = text.encode_utf16().collect();
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: used_w,
            bottom: used_h,
        };
        let format = (if centered { DT_CENTER } else { DT_LEFT })
            | DT_VCENTER
            | DT_SINGLELINE
            | DT_END_ELLIPSIS
            | DT_NOPREFIX;
        let font = if semibold {
            self.semibold
        } else {
            self.regular
        };
        unsafe {
            let old_font = SelectObject(self.dc, HGDIOBJ(font.0));
            let _ = DrawTextW(self.dc, &mut utf16, &mut rect, format);
            let _ = SelectObject(self.dc, old_font);
        }
        for row in 0..used_h {
            let target_y = dest_y + row;
            if target_y < 0 || target_y >= overlay_h {
                continue;
            }
            let mask_row = row as usize * self.width as usize;
            let buffer_row = target_y as usize * overlay_w as usize;
            for col in 0..used_w {
                let target_x = dest_x + col;
                if target_x < 0 || target_x >= overlay_w {
                    continue;
                }
                let pixel = mask[mask_row + col as usize];
                let r = (pixel >> 16) & 0xff;
                let g = (pixel >> 8) & 0xff;
                let b = pixel & 0xff;
                let coverage = r.max(g).max(b) as u8;
                if coverage == 0 {
                    continue;
                }
                let index = buffer_row + target_x as usize;
                let destination = buffer[index];
                let alpha = (u32::from(color.a) * u32::from(coverage) + 127) / 255;
                let inverse = 255 - alpha;
                let src_r = (u32::from(color.r) * alpha + 127) / 255;
                let src_g = (u32::from(color.g) * alpha + 127) / 255;
                let src_b = (u32::from(color.b) * alpha + 127) / 255;
                let dst_b = destination & 0xff;
                let dst_g = (destination >> 8) & 0xff;
                let dst_r = (destination >> 16) & 0xff;
                let dst_a = (destination >> 24) & 0xff;
                let out_b = (src_b + (dst_b * inverse + 127) / 255).min(255);
                let out_g = (src_g + (dst_g * inverse + 127) / 255).min(255);
                let out_r = (src_r + (dst_r * inverse + 127) / 255).min(255);
                let out_a = (alpha + (dst_a * inverse + 127) / 255).min(255);
                buffer[index] = (out_a << 24) | (out_r << 16) | (out_g << 8) | out_b;
            }
        }
    }
}

impl Drop for TextPainter {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.regular.0));
            let _ = DeleteObject(HGDIOBJ(self.semibold.0));
            let _ = SelectObject(self.dc, self.old_bitmap);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

fn present_layered(hwnd: HWND, canvas: &DibCanvas, rect: Rect) -> bool {
    let dst = POINT {
        x: rect.left,
        y: rect.top,
    };
    let size = SIZE {
        cx: canvas.width,
        cy: canvas.height,
    };
    let src = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let updated = unsafe {
        UpdateLayeredWindow(
            hwnd,
            None,
            Some(&dst),
            Some(&size),
            Some(canvas.dc),
            Some(&src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
    }
    .is_ok();
    if updated {
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                rect.left,
                rect.top,
                canvas.width,
                canvas.height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        };
    }
    updated
}

fn render_dock_preview(
    hwnd: HWND,
    rect: Rect,
    dpi: i32,
    side: DockSide,
    shrink_selected: bool,
) -> bool {
    let width = rect.width();
    let height = rect.height();
    let Some(mut canvas) = DibCanvas::new(width, height) else {
        return false;
    };
    let scale = (dpi.max(48) as f32) / 96.0;
    let radius = ((16.0 * scale).round() as i32).min(width / 2).max(0);
    let border_px = ((2.0 * scale).round() as i32).max(1);
    let seam_gap = ((6.0 * scale).round() as i32).max(2).min(height / 4);
    let mid_y = height / 2;
    let top_bottom = (mid_y - seam_gap / 2).max(1);
    let bot_top = (mid_y + (seam_gap - seam_gap / 2)).min(height.saturating_sub(1));

    let buffer = canvas.pixels_mut();
    buffer.fill(0);

    // 上半 50%：保持当前宽度贴边；下半 50%：压到最窄贴边。
    let (top_fill, top_border) = if !shrink_selected {
        (DOCK_FILL, DOCK_BORDER)
    } else {
        (DOCK_DIM_FILL, DOCK_DIM_BORDER)
    };
    let (bot_fill, bot_border) = if shrink_selected {
        (DOCK_SHRINK_FILL, DOCK_SHRINK_BORDER)
    } else {
        (DOCK_DIM_FILL, DOCK_DIM_BORDER)
    };
    let top_r = radius.min(top_bottom / 2).max(0);
    let bot_r = radius.min((height - bot_top) / 2).max(0);
    // 右缘预览向左展开（左侧圆角），左缘预览向右展开（右侧圆角）。
    let top_radii = match side {
        DockSide::Right => [top_r, 0, 0, top_r],
        DockSide::Left => [0, top_r, top_r, 0],
    };
    let bot_radii = match side {
        DockSide::Right => [bot_r, 0, 0, bot_r],
        DockSide::Left => [0, bot_r, bot_r, 0],
    };
    fill_round_bordered(
        buffer,
        width,
        height,
        0,
        0,
        width,
        top_bottom,
        top_radii,
        border_px,
        top_fill,
        top_border,
    );
    fill_round_bordered(
        buffer,
        width,
        height,
        0,
        bot_top,
        width,
        height,
        bot_radii,
        border_px,
        bot_fill,
        bot_border,
    );

    if let Some(mut text) = TextPainter::new(width, dpi) {
        let font_px = (17.0 * scale).round().max(12.0) as i32;
        let pad = ((12.0 * scale).round() as i32).max(6);
        let box_w = (width - pad * 2).max(1);
        let box_h = font_px + 8;

        let top_color = if !shrink_selected {
            TEXT_PRIMARY
        } else {
            TEXT_SECONDARY
        };
        text.draw_into(
            buffer,
            width,
            height,
            "松手贴边（保持宽）",
            pad,
            (top_bottom - box_h) / 2,
            box_w,
            box_h,
            top_color,
            !shrink_selected,
            true,
        );

        let bot_color = if shrink_selected {
            TEXT_PRIMARY
        } else {
            TEXT_SECONDARY
        };
        text.draw_into(
            buffer,
            width,
            height,
            "松手压到最窄贴边",
            pad,
            bot_top + ((height - bot_top) - box_h) / 2,
            box_w,
            box_h,
            bot_color,
            shrink_selected,
            true,
        );
    }
    present_layered(hwnd, &canvas, rect)
}

fn render_grid(
    hwnd: HWND,
    area: Rect,
    zones: &[ComputedZone],
    hovered: Option<usize>,
    dpi: i32,
    preset_hint: &str,
    golden: &GoldenCardOverlay,
) -> bool {
    let width = area.width();
    let height = area.height();
    let Some(mut canvas) = DibCanvas::new(width, height) else {
        return false;
    };
    let scale = (dpi.max(48) as f32) / 96.0;
    let radius = ((12.0 * scale).round() as i32).max(2);
    let border_px = ((2.0 * scale).round() as i32).max(1);
    let buffer = canvas.pixels_mut();
    buffer.fill(0);

    let mut labels = Vec::new();
    for (zero_index, zone) in zones.iter().enumerate() {
        let left = zone.rect.left - area.left;
        let top = zone.rect.top - area.top;
        let right = zone.rect.right - area.left;
        let bottom = zone.rect.bottom - area.top;
        let zone_w = right - left;
        let zone_h = bottom - top;
        if zone_w <= 0 || zone_h <= 0 {
            continue;
        }
        let is_hovered = !golden.hovered && hovered == Some(zero_index);
        let (fill, border) = if is_hovered {
            (GRID_HOVER_FILL, GRID_HOVER_BORDER)
        } else {
            (GRID_FILL, GRID_BORDER)
        };
        let r = radius.min(zone_w / 2).min(zone_h / 2);
        fill_round_bordered(
            buffer,
            width,
            height,
            left,
            top,
            right,
            bottom,
            [r, r, r, r],
            border_px,
            fill,
            border,
        );
        labels.push((zero_index, left, top, zone_w, zone_h, is_hovered));
    }

    // 悬停黄金居中卡片时，绘制 1.618:1 实时预览框。
    let mut golden_preview_local: Option<(i32, i32, i32, i32)> = None;
    if golden.hovered {
        if let Some(preview) = golden.preview_rect {
            let pl = (preview.left - area.left).clamp(0, width);
            let pt = (preview.top - area.top).clamp(0, height);
            let pr = (preview.right - area.left).clamp(0, width);
            let pb = (preview.bottom - area.top).clamp(0, height);
            if pr > pl && pb > pt {
                let pr_r = radius.min((pr - pl) / 2).min((pb - pt) / 2);
                let pb_px = ((3.0 * scale).round() as i32).max(2);
                fill_round_bordered(
                    buffer,
                    width,
                    height,
                    pl,
                    pt,
                    pr,
                    pb,
                    [pr_r, pr_r, pr_r, pr_r],
                    pb_px,
                    GOLDEN_PREVIEW_FILL,
                    GOLDEN_PREVIEW_BORDER,
                );
                golden_preview_local = Some((pl, pt, pr - pl, pb - pt));
            }
        }
    }

    // 顶部居中「✦ 黄金居中」卡片。
    let cl = (golden.card_rect.left - area.left).clamp(0, width);
    let ct = (golden.card_rect.top - area.top).clamp(0, height);
    let cr = (golden.card_rect.right - area.left).clamp(0, width);
    let cb = (golden.card_rect.bottom - area.top).clamp(0, height);
    let card_w = cr - cl;
    let card_h = cb - ct;
    if card_w > 0 && card_h > 0 {
        let cr_r = (card_h / 2).max(4);
        let cfill = if golden.hovered {
            GOLDEN_CARD_HOVER_FILL
        } else {
            GOLDEN_CARD_FILL
        };
        fill_round_bordered(
            buffer,
            width,
            height,
            cl,
            ct,
            cr,
            cb,
            [cr_r, cr_r, cr_r, cr_r],
            border_px,
            cfill,
            GOLDEN_CARD_BORDER,
        );
    }

    // 底部居中的预设提示胶囊。
    let show_hint = !preset_hint.is_empty();
    let hint_w = ((340.0 * scale).round() as i32).min((width - 24).max(1)).max(1);
    let hint_h = ((34.0 * scale).round() as i32).min((height / 5).max(1)).max(1);
    let hint_l = (width - hint_w) / 2;
    let hint_t = (height - hint_h - ((18.0 * scale).round() as i32)).max(0);
    if show_hint && hint_w > 40 && hint_h > 18 {
        let hr = hint_h / 2;
        fill_round_bordered(
            buffer,
            width,
            height,
            hint_l,
            hint_t,
            hint_l + hint_w,
            hint_t + hint_h,
            [hr, hr, hr, hr],
            1,
            PILL_BG_FILL,
            GRID_BORDER,
        );
    }

    if let Some(mut text) = TextPainter::new(width, dpi) {
        let title_px = (18.0 * scale).round().max(12.0) as i32;
        let secondary_px = (14.0 * scale).round().max(11.0) as i32;
        let pad = ((14.0 * scale).round() as i32).max(7);
        for (zero_index, left, top, zone_w, zone_h, is_hovered) in labels {
            if zone_w < pad * 2 + title_px || zone_h < title_px + 4 {
                continue;
            }
            let zone = &zones[zero_index];
            let text_x = left + pad;
            let max_w = (zone_w - pad * 2).max(1);
            let title_h = title_px + 10;
            let y = top + ((10.0 * scale).round() as i32).max(6);
            if y + title_h > top + zone_h {
                continue;
            }
            let title = format!("{} · {}", zone.index, zone.size_expr);
            let title_color = if is_hovered {
                CanvasColor::new(255, 255, 255, 255)
            } else {
                TEXT_PRIMARY
            };
            text.draw_into(
                buffer,
                width,
                height,
                &title,
                text_x,
                y,
                max_w,
                title_h,
                title_color,
                true,
                false,
            );
            if let Some(label) = zone.label.as_deref().filter(|label| !label.is_empty()) {
                let second_y = y + title_h - 2;
                let second_h = secondary_px + 8;
                if second_y + second_h <= top + zone_h - 2 {
                    let excerpt = format!("{label} · {}", zone.size_expr);
                    text.draw_into(
                        buffer,
                        width,
                        height,
                        &excerpt,
                        text_x,
                        second_y,
                        max_w,
                        second_h,
                        TEXT_SECONDARY,
                        false,
                        false,
                    );
                }
            }
        }

        if let Some((pl, pt, pw, ph)) = golden_preview_local {
            let line_h = title_px + 10;
            let dim_text = format!("{pw} × {ph} px");
            text.draw_into(
                buffer,
                width,
                height,
                &dim_text,
                pl + pad,
                pt + (ph - line_h) / 2,
                (pw - pad * 2).max(1),
                line_h,
                CanvasColor::new(255, 255, 255, 255),
                true,
                true,
            );
        }

        if card_w > 40 && card_h > 18 {
            let ch_box = secondary_px + 10;
            let ccolor = if golden.hovered {
                CanvasColor::new(255, 255, 255, 255)
            } else {
                GOLDEN_CARD_BORDER
            };
            text.draw_into(
                buffer,
                width,
                height,
                &golden.label,
                cl + ((10.0 * scale).round() as i32),
                ct + (card_h - ch_box) / 2,
                (card_w - ((20.0 * scale).round() as i32)).max(1),
                ch_box,
                ccolor,
                true,
                true,
            );
        }

        if show_hint && hint_w > 40 && hint_h > 18 {
            let hh_box = secondary_px + 8;
            text.draw_into(
                buffer,
                width,
                height,
                preset_hint,
                hint_l + ((12.0 * scale).round() as i32),
                hint_t + (hint_h - hh_box) / 2,
                (hint_w - ((24.0 * scale).round() as i32)).max(1),
                hh_box,
                TEXT_PRIMARY,
                false,
                true,
            );
        }
    }
    present_layered(hwnd, &canvas, area)
}

#[cfg(test)]
mod tests {
    use super::{
        fill_round_bordered, DibCanvas, TextPainter, GRID_HOVER_BORDER, GRID_HOVER_FILL,
        TEXT_PRIMARY,
    };

    #[test]
    fn offscreen_rasterizer_premultiplies_shape_and_blends_gdi_text_alpha() {
        let width = 200;
        let height = 120;
        let mut canvas = DibCanvas::new(width, height).expect("DIB canvas");
        let buffer = canvas.pixels_mut();
        buffer.fill(0);
        fill_round_bordered(
            buffer,
            width,
            height,
            10,
            10,
            190,
            110,
            [12, 12, 12, 12],
            2,
            GRID_HOVER_FILL,
            GRID_HOVER_BORDER,
        );
        // 圆角外透明，内部是预乘高亮填充，边缘像素是边框色。
        assert_eq!(buffer[0], 0);
        assert_eq!(buffer[(10 * width + 10) as usize], 0);
        assert_eq!(
            buffer[(60 * width + 100) as usize],
            GRID_HOVER_FILL.premultiplied()
        );
        assert_eq!(
            buffer[(60 * width + 10) as usize],
            GRID_HOVER_BORDER.premultiplied()
        );
        // 半透明填充的 RGB 已按 alpha 预乘，而不是直通颜色。
        let center = buffer[(60 * width + 100) as usize];
        assert_eq!((center >> 24) & 0xff, u32::from(GRID_HOVER_FILL.a));
        assert!(u32::from(GRID_HOVER_FILL.b) > (center & 0xff));

        let before = buffer.to_vec();
        let mut painter = TextPainter::new(width, 96).expect("GDI text mask");
        painter.draw_into(
            buffer,
            width,
            height,
            "1 · 测试",
            20,
            52,
            160,
            42,
            TEXT_PRIMARY,
            true,
            false,
        );
        let changed = buffer
            .iter()
            .zip(before.iter())
            .filter(|(after, before)| after != before)
            .count();
        assert!(changed > 20, "expected antialiased glyph coverage, changed={changed}");
        // 合成后仍为预乘格式：任何非零像素的 R/G/B 都不超过 A。
        for pixel in buffer.iter().copied().filter(|pixel| *pixel != 0) {
            let a = (pixel >> 24) & 0xff;
            assert!((pixel >> 16) & 0xff <= a);
            assert!((pixel >> 8) & 0xff <= a);
            assert!(pixel & 0xff <= a);
        }
    }

    #[test]
    fn dock_split_half_and_cursor_anchored_golden_card_behave_cleanly() {
        let work = crate::layout::Rect::new(0, 0, 2560, 1528);
        assert!(!super::is_dock_shrink_half(0, work));
        assert!(!super::is_dock_shrink_half(763, work));
        assert!(super::is_dock_shrink_half(764, work));
        assert!(super::is_dock_shrink_half(1527, work));

        let area = crate::layout::Rect::new(0, 0, 1920, 1040);
        // 96 DPI：256×44 DIP，严格以光标为中心。
        let centered = super::golden_card_rect_at((960, 520), area, 96);
        assert_eq!(centered, crate::layout::Rect::new(832, 498, 1088, 542));

        // 靠近左上/右下时钳制在 grid_area 内，四周保留 8px 边距。
        let top_left = super::golden_card_rect_at((0, 0), area, 96);
        assert_eq!(top_left, crate::layout::Rect::new(8, 8, 264, 52));
        let bottom_right = super::golden_card_rect_at((1920, 1040), area, 96);
        assert_eq!(bottom_right, crate::layout::Rect::new(1656, 988, 1912, 1032));
        assert!(bottom_right.right <= area.right - 8);
        assert!(bottom_right.bottom <= area.bottom - 8);

        // 高 DPI 随 DPI 缩放，且不越出很小的 grid_area。
        let scaled = super::golden_card_rect_at((1280, 764), work, 144);
        assert_eq!(scaled.width(), 384);
        assert_eq!(scaled.height(), 66);
        assert_eq!(scaled.left + scaled.width() / 2, 1280);
        assert_eq!(scaled.top + scaled.height() / 2, 764);
        let tiny = crate::layout::Rect::new(10, 20, 30, 40);
        let clamped = super::golden_card_rect_at((25, 35), tiny, 96);
        assert!(clamped.left >= tiny.left);
        assert!(clamped.top >= tiny.top);
        assert!(clamped.right <= tiny.right);
        assert!(clamped.bottom <= tiny.bottom);
    }
}
