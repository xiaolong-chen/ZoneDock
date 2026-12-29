//! Build-time asset generation for ZoneDock.
//!
//! Renders a multi-resolution application icon using only `std` and embeds it
//! into the Windows executable with `rc.exe`.  All arguments passed to the
//! resource compiler are ASCII relative names, and it runs inside `OUT_DIR`,
//! so non-ASCII workspace paths never reach `rc.exe` on its command line.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const ICON_SIZES: [usize; 6] = [16, 24, 32, 48, 64, 128];
const SUPERSAMPLE: usize = 4;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is not set"));
    let ico_path = out_dir.join("zonedock.ico");
    let manifest_path = out_dir.join("zonedock.manifest");
    let rc_path = out_dir.join("zonedock.rc");
    let res_path = out_dir.join("zonedock.res");

    fs::write(&ico_path, render_ico(&ICON_SIZES))
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", ico_path.display()));
    fs::write(
        &manifest_path,
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n",
            "<assembly xmlns=\"urn:schemas-microsoft-com:asm.v1\" manifestVersion=\"1.0\">\r\n",
            "  <application xmlns=\"urn:schemas-microsoft-com:asm.v3\">\r\n",
            "    <windowsSettings>\r\n",
            "      <dpiAware xmlns=\"http://schemas.microsoft.com/SMI/2005/WindowsSettings\">true/pm</dpiAware>\r\n",
            "      <dpiAwareness xmlns=\"http://schemas.microsoft.com/SMI/2016/WindowsSettings\">PerMonitorV2</dpiAwareness>\r\n",
            "    </windowsSettings>\r\n",
            "  </application>\r\n",
            "  <compatibility xmlns=\"urn:schemas-microsoft-com:compatibility.v1\">\r\n",
            "    <application>\r\n",
            "      <supportedOS Id=\"{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}\"/>\r\n",
            "    </application>\r\n",
            "  </compatibility>\r\n",
            "</assembly>\r\n",
        ),
    )
    .unwrap_or_else(|err| panic!("failed to write {}: {err}", manifest_path.display()));
    fs::write(
        &rc_path,
        b"1 ICON \"zonedock.ico\"\r\n1 24 \"zonedock.manifest\"\r\n",
    )
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", rc_path.display()));

    let rc_exe = find_rc().expect(
        "rc.exe was not found on PATH or under \
         C:\\Program Files (x86)\\Windows Kits\\10\\bin\\*\\x64\\rc.exe",
    );
    let status = Command::new(&rc_exe)
        .current_dir(&out_dir)
        .args(["/nologo", "/fo", "zonedock.res", "zonedock.rc"])
        .status()
        .unwrap_or_else(|err| panic!("failed to run {}: {err}", rc_exe.display()));
    assert!(status.success(), "rc.exe failed with {status}");
    assert!(
        res_path.is_file(),
        "rc.exe did not create {}",
        res_path.display()
    );

    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

fn find_rc() -> Option<PathBuf> {
    // Prefer rc.exe from PATH, matching the normal Visual Studio developer setup.
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let candidate = if dir.is_absolute() {
                dir.join("rc.exe")
            } else if let Ok(cwd) = env::current_dir() {
                cwd.join(dir).join("rc.exe")
            } else {
                continue;
            };
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // Fallback for shells where the Windows SDK is installed but not on PATH.
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut candidates: Vec<(Vec<u64>, String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(kits_bin).ok()?.flatten() {
        let version_dir = entry.path();
        if !version_dir.is_dir() {
            continue;
        }
        let rc_exe = version_dir.join("x64").join("rc.exe");
        if rc_exe.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            candidates.push((version_key(&name), name, rc_exe));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates.pop().map(|(_, _, path)| path)
}

fn version_key(name: &str) -> Vec<u64> {
    name.split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

fn render_ico(sizes: &[usize]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes.iter().map(|&size| render_dib(size)).collect();
    let mut out = Vec::new();
    out.extend_from_slice(&0_u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1_u16.to_le_bytes()); // type: icon
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());

    let mut offset = 6 + 16 * sizes.len();
    for (&size, image) in sizes.iter().zip(images.iter()) {
        let dimension = if size >= 256 { 0 } else { size as u8 };
        out.push(dimension);
        out.push(dimension);
        out.push(0); // color count
        out.push(0); // reserved
        out.extend_from_slice(&1_u16.to_le_bytes()); // planes
        out.extend_from_slice(&32_u16.to_le_bytes()); // bit count
        out.extend_from_slice(&(image.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += image.len();
    }
    for image in &images {
        out.extend_from_slice(image);
    }
    out
}

fn render_dib(size: usize) -> Vec<u8> {
    let and_stride = ((size + 31) / 32) * 4;
    let xor_len = size * size * 4;
    let mask_len = and_stride * size;
    let image_len = 40 + xor_len + mask_len;

    let mut out = Vec::with_capacity(image_len);
    // BITMAPINFOHEADER (40 bytes).  biHeight is doubled for ICO DIBs to
    // account for the XOR bitmap followed by the 1-bpp AND mask.
    out.extend_from_slice(&40_u32.to_le_bytes());
    out.extend_from_slice(&(size as i32).to_le_bytes());
    out.extend_from_slice(&((size * 2) as i32).to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&32_u16.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&((xor_len + mask_len) as u32).to_le_bytes());
    out.extend_from_slice(&0_i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0_i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0_u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0_u32.to_le_bytes()); // biClrImportant

    let pixels = render_pixels(size);

    // XOR bitmap: bottom-up rows, straight-alpha BGRA.
    for y in (0..size).rev() {
        for x in 0..size {
            let [r, g, b, a] = pixels[y * size + x];
            out.push(b);
            out.push(g);
            out.push(r);
            out.push(a);
        }
    }

    // AND mask: bottom-up rows, 1-bpp MSB-first, set where alpha == 0.
    for y in (0..size).rev() {
        let mut row = vec![0_u8; and_stride];
        for x in 0..size {
            if pixels[y * size + x][3] == 0 {
                row[x / 8] |= 0x80 >> (x % 8);
            }
        }
        out.extend_from_slice(&row);
    }

    debug_assert_eq!(out.len(), image_len);
    out
}

#[derive(Clone, Copy)]
struct RoundedRect {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    radius: f32,
}

impl RoundedRect {
    fn from_unit(size: f32, left: f32, top: f32, right: f32, bottom: f32, radius: f32) -> Self {
        Self {
            left: left * size,
            top: top * size,
            right: right * size,
            bottom: bottom * size,
            radius: radius * size,
        }
    }

    fn sdf(self, x: f32, y: f32) -> f32 {
        rounded_rect_sdf(
            x,
            y,
            self.left,
            self.top,
            self.right,
            self.bottom,
            self.radius,
        )
    }
}

fn rounded_rect_sdf(
    x: f32,
    y: f32,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    radius: f32,
) -> f32 {
    let center_x = (left + right) * 0.5;
    let center_y = (top + bottom) * 0.5;
    let half_w = ((right - left) * 0.5 - radius).max(0.0);
    let half_h = ((bottom - top) * 0.5 - radius).max(0.0);
    let qx = (x - center_x).abs() - half_w;
    let qy = (y - center_y).abs() - half_h;
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius
}

fn coverage(signed_distance: f32) -> f32 {
    (0.5 - signed_distance).clamp(0.0, 1.0)
}

fn lerp_rgb(from: [u8; 3], to: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    let channel = |a: u8, b: u8| -> u8 {
        (f32::from(a) + (f32::from(b) - f32::from(a)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    [
        channel(from[0], to[0]),
        channel(from[1], to[1]),
        channel(from[2], to[2]),
    ]
}

/// Source-over blend of an opaque color with coverage into a premultiplied
/// normalized RGBA accumulator.
fn blend(dst: &mut [f32; 4], color: [u8; 3], alpha: f32) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return;
    }
    let inv = 1.0 - alpha;
    dst[0] = dst[0] * inv + (f32::from(color[0]) / 255.0) * alpha;
    dst[1] = dst[1] * inv + (f32::from(color[1]) / 255.0) * alpha;
    dst[2] = dst[2] * inv + (f32::from(color[2]) / 255.0) * alpha;
    dst[3] = dst[3] * inv + alpha;
}

fn render_pixels(size: usize) -> Vec<[u8; 4]> {
    let size_f = size as f32;
    let card = RoundedRect::from_unit(size_f, 0.03, 0.03, 0.97, 0.97, 0.20);
    let blue_pane = RoundedRect::from_unit(size_f, 0.17, 0.23, 0.60, 0.77, 0.10);
    let blue_glint = RoundedRect::from_unit(size_f, 0.275, 0.31, 0.505, 0.69, 0.055);
    let teal_bar = RoundedRect::from_unit(size_f, 0.67, 0.17, 0.84, 0.83, 0.085);
    let teal_glint = RoundedRect::from_unit(size_f, 0.72, 0.25, 0.79, 0.75, 0.03);
    let border_px = (size_f / 56.0).clamp(1.0, 2.0);

    let blue_from = [0x0E, 0xA5, 0xE9]; // #0EA5E9
    let blue_to = [0x38, 0xBD, 0xF8]; // #38BDF8
    let teal_from = [0x14, 0xB8, 0xA6]; // #14B8A6
    let teal_to = [0x2D, 0xD4, 0xBF]; // #2DD4BF

    let mut pixels = vec![[0_u8; 4]; size * size];
    let sample_weight = 1.0 / (SUPERSAMPLE * SUPERSAMPLE) as f32;
    let sample_step = 1.0 / SUPERSAMPLE as f32;

    for y in 0..size {
        for x in 0..size {
            let mut accum = [0.0_f32; 4];
            for sy in 0..SUPERSAMPLE {
                for sx in 0..SUPERSAMPLE {
                    let px = x as f32 + (sx as f32 + 0.5) * sample_step;
                    let py = y as f32 + (sy as f32 + 0.5) * sample_step;
                    let mut sample = [0.0_f32; 4];

                    // Rounded dark-slate card with a subtle slate border.
                    let card_d = card.sdf(px, py);
                    if card_d < 0.5 {
                        blend(&mut sample, [0x33, 0x41, 0x55], coverage(card_d));
                        blend(
                            &mut sample,
                            [0x0F, 0x17, 0x2A],
                            coverage(card_d + border_px),
                        );
                    }

                    // Sky-blue left workspace pane, with a soft inner glint.
                    let blue_d = blue_pane.sdf(px, py);
                    if blue_d < 0.5 {
                        let tx = ((px - blue_pane.left) / (blue_pane.right - blue_pane.left))
                            .clamp(0.0, 1.0);
                        let ty = ((py - blue_pane.top) / (blue_pane.bottom - blue_pane.top))
                            .clamp(0.0, 1.0);
                        let gradient = lerp_rgb(blue_from, blue_to, tx * 0.55 + ty * 0.45);
                        blend(&mut sample, gradient, coverage(blue_d));
                        let glint_cov = coverage(blue_glint.sdf(px, py));
                        blend(&mut sample, [255, 255, 255], glint_cov * 0.16);
                    }

                    // Vibrant teal right docking bar, also with a soft glint.
                    let teal_d = teal_bar.sdf(px, py);
                    if teal_d < 0.5 {
                        let tx = ((px - teal_bar.left) / (teal_bar.right - teal_bar.left))
                            .clamp(0.0, 1.0);
                        let ty = ((py - teal_bar.top) / (teal_bar.bottom - teal_bar.top))
                            .clamp(0.0, 1.0);
                        let gradient = lerp_rgb(teal_from, teal_to, tx * 0.50 + ty * 0.50);
                        blend(&mut sample, gradient, coverage(teal_d));
                        let glint_cov = coverage(teal_glint.sdf(px, py));
                        blend(&mut sample, [255, 255, 255], glint_cov * 0.18);
                    }

                    for channel in 0..4 {
                        accum[channel] += sample[channel];
                    }
                }
            }

            let alpha = accum[3] * sample_weight;
            if alpha > 0.000_1 {
                let straight = |premultiplied: f32| -> u8 {
                    ((premultiplied * sample_weight / alpha) * 255.0)
                        .round()
                        .clamp(0.0, 255.0) as u8
                };
                pixels[y * size + x] = [
                    straight(accum[0]),
                    straight(accum[1]),
                    straight(accum[2]),
                    (alpha * 255.0).round().clamp(0.0, 255.0) as u8,
                ];
            }
        }
    }

    pixels
}
