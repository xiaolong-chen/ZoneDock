//! 便携配置：始终读写可执行文件旁的 `layouts.json`，不触碰注册表或 `%APPDATA%`。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::layout::tree::{compute_zones, LayoutNode};
use crate::layout::Rect;

pub const CONFIG_FILE_NAME: &str = "layouts.json";
pub const HARD_MAX_DOCK_RATIO: f64 = 0.70;
pub const DEFAULT_GOLDEN_CENTER_PERCENT: f64 = 61.8;

fn normalize_golden_percent(value: f64) -> f64 {
    let scaled = if value <= 1.0 { value * 100.0 } else { value };
    let clamped = scaled.clamp(10.0, 95.0);
    (clamped * 100.0).round() / 100.0
}

/// 解析黄金居中档位文本（如 `"61.8"` 或 `"61.8, 70, 80"`），支持中英文逗号、可选 `%` 及 `0.618` 小数写法。
pub fn parse_golden_percents(text: &str) -> Result<Vec<f64>, String> {
    let mut values = Vec::new();
    for raw in text.split([',', '，']) {
        let token = raw.trim().trim_end_matches('%').trim();
        if token.is_empty() {
            continue;
        }
        let parsed = token
            .parse::<f64>()
            .map_err(|_| format!("「{token}」不是有效数字（示例：61.8 或 61.8, 70）"))?;
        if !parsed.is_finite() || parsed <= 0.0 {
            return Err(format!("档位必须为正数，当前为「{token}」"));
        }
        values.push(normalize_golden_percent(parsed));
    }
    if values.is_empty() {
        return Err("请至少填写 1 个档位（示例：61.8）".to_string());
    }
    Ok(values)
}

/// 格式化黄金居中档位为不带 `%` 的简洁字符串（如 `"61.8"`、`"61.8, 70, 80"`）。
pub fn format_golden_percents(values: &[f64]) -> String {
    values
        .iter()
        .map(|&v| {
            let rounded = (v * 100.0).round() / 100.0;
            if (rounded - rounded.round()).abs() < 1e-6 {
                format!("{}", rounded.round() as i64)
            } else {
                let mut s = format!("{rounded:.2}");
                while s.ends_with('0') {
                    s.pop();
                }
                if s.ends_with('.') {
                    s.pop();
                }
                s
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn default_golden_center_percents() -> Vec<f64> {
    vec![DEFAULT_GOLDEN_CENTER_PERCENT]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutPreset {
    pub name: String,
    pub root: LayoutNode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub zone_gap_px: i32,
    pub right_edge_trigger_px: i32,
    pub undock_drag_threshold_px: i32,
    pub dock_fill_height: bool,
    pub max_dock_ratio: f64,
    pub golden_center_adapt_dock: bool,
    pub golden_center_percents: Vec<f64>,
    pub enable_hotkeys: bool,
    pub suppress_windows_snap: bool,
    pub active_preset_index: usize,
    pub presets: Vec<LayoutPreset>,
}

impl Default for Config {
    fn default() -> Self {
        let presets = vec![LayoutPreset {
            name: "整屏单区".to_string(),
            root: LayoutNode::zone(None),
        }];
        Self {
            zone_gap_px: 0,
            right_edge_trigger_px: 44,
            undock_drag_threshold_px: 80,
            dock_fill_height: true,
            max_dock_ratio: 0.70,
            golden_center_adapt_dock: false,
            golden_center_percents: default_golden_center_percents(),
            enable_hotkeys: false,
            suppress_windows_snap: false,
            active_preset_index: 0,
            presets,
        }
    }
}

impl Config {
    /// `current_exe` 同目录；极端情况下退回当前工作目录。
    pub fn config_path() -> PathBuf {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let exe = std::env::current_exe().ok();
        Self::config_path_for(exe.as_deref(), &cwd)
    }

    pub fn config_path_for(exe: Option<&Path>, cwd: &Path) -> PathBuf {
        exe.and_then(Path::parent)
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(cwd)
            .join(CONFIG_FILE_NAME)
    }

    /// 缺失时生成并落盘默认配置；存在时只读取而不覆盖用户文件。
    pub fn load_or_init() -> Result<Self, String> {
        let path = Self::config_path();
        if path.exists() {
            Self::load_from(&path)
        } else {
            let config = Self::default();
            config.save_to(&path)?;
            Ok(config)
        }
    }

    pub fn load() -> Result<Self, String> {
        Self::load_from(&Self::config_path())
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|error| format!("无法读取 {}：{error}", path.display()))?;
        Self::from_json(&text)
            .map_err(|error| format!("{} 不是合法的 ZoneDock 配置：{error}", path.display()))
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&Self::config_path())
    }

    /// 写入同目录临时文件、落盘后原子替换，避免半截 JSON。
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        self.clone()
            .sanitized()?
            .save_to_unchecked(path)
    }

    fn save_to_unchecked(&self, path: &Path) -> Result<(), String> {
        let json = self.to_json()?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(CONFIG_FILE_NAME);
        let temp_path = path.with_file_name(format!("{file_name}.tmp"));
        let write_result = (|| -> Result<(), String> {
            let mut file = fs::File::create(&temp_path)
                .map_err(|error| format!("无法创建 {}：{error}", temp_path.display()))?;
            file.write_all(json.as_bytes())
                .and_then(|_| file.write_all(b"\n"))
                .and_then(|_| file.sync_all())
                .map_err(|error| format!("无法写入 {}：{error}", temp_path.display()))?;
            fs::rename(&temp_path, path)
                .map_err(|error| format!("无法替换 {}：{error}", path.display()))
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        write_result
    }

    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self)
            .map_err(|error| format!("无法序列化配置：{error}"))
    }

    pub fn from_json(text: &str) -> Result<Self, String> {
        let config: Self = serde_json::from_str(text)
            .map_err(|error| format!("不是合法的 ZoneDock 配置：{error}"))?;
        config.sanitized()
    }

    /// 修正可安全归一化的值；空预设列表等结构错误会明确报错。
    pub fn sanitized(mut self) -> Result<Self, String> {
        if self.presets.is_empty() {
            return Err("配置错误：presets 至少需要一个布局预设".to_string());
        }
        if !self.max_dock_ratio.is_finite() {
            return Err("配置错误：max_dock_ratio 必须是有限数".to_string());
        }
        self.zone_gap_px = self.zone_gap_px.max(0);
        self.right_edge_trigger_px = self.right_edge_trigger_px.max(1);
        self.undock_drag_threshold_px = self.undock_drag_threshold_px.max(0);
        self.max_dock_ratio = self.max_dock_ratio.clamp(0.0, HARD_MAX_DOCK_RATIO);
        self.golden_center_percents = self
            .golden_center_percents
            .into_iter()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(normalize_golden_percent)
            .collect();
        if self.golden_center_percents.is_empty() {
            self.golden_center_percents = default_golden_center_percents();
        }
        self.active_preset_index %= self.presets.len();
        // 在加载/保存时提前验证每个预设的表达式与分区结构，避免拖拽时才静默失败。
        let probe = Rect::new(0, 0, 1920, 1080);
        for preset in &self.presets {
            compute_zones(&preset.root, probe, 96, self.zone_gap_px).map_err(|error| {
                format!("配置错误：预设「{}」无效：{error}", preset.name)
            })?;
        }
        Ok(self)
    }

    pub fn active_preset(&self) -> Option<&LayoutPreset> {
        self.presets.get(self.active_preset_index)
    }

    pub fn effective_dock_ratio(&self) -> f64 {
        self.max_dock_ratio.clamp(0.0, HARD_MAX_DOCK_RATIO)
    }
}

#[cfg(test)]
mod tests {
    use super::Config;
    use crate::layout::tree::{compute_zones, Direction, LayoutNode};
    use crate::layout::Rect;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn default_config_matches_specified_values_and_presets() {
        let config = Config::default();
        assert_eq!(config.zone_gap_px, 0);
        assert_eq!(config.right_edge_trigger_px, 44);
        assert_eq!(config.undock_drag_threshold_px, 80);
        assert!(config.dock_fill_height);
        assert_eq!(config.max_dock_ratio, 0.70);
        assert!(!config.golden_center_adapt_dock);
        assert_eq!(config.golden_center_percents, vec![61.8]);
        assert!(!config.enable_hotkeys);
        assert!(!config.suppress_windows_snap);
        assert_eq!(config.active_preset_index, 0);
        assert_eq!(config.presets.len(), 1);
        assert_eq!(config.presets[0].name, "整屏单区");
        assert_eq!(config.presets[0].root, LayoutNode::zone(None));
    }

    #[test]
    fn all_default_presets_compute_clean_work_area_partitions() {
        let area = Rect::new(0, 0, 1920, 1040);
        let zones = compute_zones(&Config::default().presets[0].root, area, 96, 0).unwrap();
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].rect, area);
    }

    #[test]
    fn multi_zone_formula_presets_roundtrip_and_compute_cleanly() {
        let area = Rect::new(0, 0, 1920, 1040);
        let zone = || LayoutNode::zone(None);
        let config = Config {
            presets: vec![
                super::LayoutPreset {
                    name: "左半 + 右三等分".to_string(),
                    root: LayoutNode::split(
                        Direction::Horizontal,
                        vec![
                            ("100/2", zone()),
                            ("50/3", zone()),
                            ("50/3", zone()),
                            ("50/3", zone()),
                        ],
                    ),
                },
                super::LayoutPreset {
                    name: "左半 + 15/20/15".to_string(),
                    root: LayoutNode::split(
                        Direction::Horizontal,
                        vec![
                            ("50", zone()),
                            ("15", zone()),
                            ("20", zone()),
                            ("15", zone()),
                        ],
                    ),
                },
                super::LayoutPreset {
                    name: "左右对半".to_string(),
                    root: LayoutNode::split(
                        Direction::Horizontal,
                        vec![("50", zone()), ("50", zone())],
                    ),
                },
                super::LayoutPreset {
                    name: "左主60 + 右上下".to_string(),
                    root: LayoutNode::split(
                        Direction::Horizontal,
                        vec![
                            ("60", zone()),
                            (
                                "40",
                                LayoutNode::split(
                                    Direction::Vertical,
                                    vec![("50", zone()), ("50", zone())],
                                ),
                            ),
                        ],
                    ),
                },
            ],
            ..Config::default()
        };
        let widths0: Vec<i32> = compute_zones(&config.presets[0].root, area, 96, 0)
            .unwrap()
            .iter()
            .map(|z| z.rect.width())
            .collect();
        assert_eq!(widths0, vec![960, 320, 320, 320]);

        let widths1: Vec<i32> = compute_zones(&config.presets[1].root, area, 96, 0)
            .unwrap()
            .iter()
            .map(|z| z.rect.width())
            .collect();
        assert_eq!(widths1, vec![960, 288, 384, 288]);

        let widths2: Vec<i32> = compute_zones(&config.presets[2].root, area, 96, 0)
            .unwrap()
            .iter()
            .map(|z| z.rect.width())
            .collect();
        assert_eq!(widths2, vec![960, 960]);

        let zones3 = compute_zones(&config.presets[3].root, area, 96, 0).unwrap();
        assert_eq!(zones3.len(), 3);
        assert_eq!(zones3[0].rect, Rect::new(0, 0, 1152, 1040));
        assert_eq!(zones3[1].rect, Rect::new(1152, 0, 1920, 520));
        assert_eq!(zones3[2].rect, Rect::new(1152, 520, 1920, 1040));
        assert_eq!(Config::from_json(&config.to_json().unwrap()).unwrap(), config);
    }

    #[test]
    fn json_roundtrip_is_stable_and_utf8_names_survive() {
        let config = Config::default();
        let json = config.to_json().unwrap();
        assert!(json.contains("整屏单区"));
        assert!(json.contains("\"type\": \"zone\""));
        let parsed = Config::from_json(&json).unwrap();
        assert_eq!(parsed, config);

        let mut toggled = Config::default();
        toggled.enable_hotkeys = true;
        toggled.suppress_windows_snap = true;
        let toggled_json = toggled.to_json().unwrap();
        let reloaded = Config::from_json(&toggled_json).unwrap();
        assert!(reloaded.enable_hotkeys);
        assert!(reloaded.suppress_windows_snap);
        assert_eq!(reloaded, toggled);
    }

    #[test]
    fn missing_fields_get_defaults_and_out_of_range_values_are_sanitized() {
        let config = Config::from_json("{}").unwrap();
        assert_eq!(config, Config::default());

        let config = Config::from_json(
            r#"{
                "zone_gap_px": -12,
                "right_edge_trigger_px": 0,
                "undock_drag_threshold_px": -3,
                "max_dock_ratio": 4.0,
                "active_preset_index": 99
            }"#,
        )
        .unwrap();
        assert_eq!(config.zone_gap_px, 0);
        assert_eq!(config.right_edge_trigger_px, 1);
        assert_eq!(config.undock_drag_threshold_px, 0);
        assert_eq!(config.max_dock_ratio, 0.70);
        assert!(!config.enable_hotkeys);
        assert_eq!(config.active_preset_index, 0);
    }

    #[test]
    fn invalid_configs_return_errors_instead_of_panicking() {
        assert!(Config::from_json("not json").is_err());
        assert!(Config::from_json(r#"{"presets":[]}"#).is_err());
        assert!(Config::from_json(r#"{"max_dock_ratio":"NaN"}"#).is_err());
        let mut config = Config::default();
        config.max_dock_ratio = f64::INFINITY;
        assert!(config.sanitized().is_err());
    }

    #[test]
    fn config_path_prefers_executable_directory_then_cwd_fallback() {
        let cwd = std::path::Path::new(r"C:\fallback");
        assert_eq!(
            Config::config_path_for(Some(std::path::Path::new(r"D:\Apps\ZoneDock\ZoneDock.exe")), cwd),
            std::path::PathBuf::from(r"D:\Apps\ZoneDock\layouts.json")
        );
        assert_eq!(
            Config::config_path_for(Some(std::path::Path::new("ZoneDock.exe")), cwd),
            cwd.join("layouts.json")
        );
        assert_eq!(Config::config_path_for(None, cwd), cwd.join("layouts.json"));
    }

    #[test]
    fn save_and_reload_atomically_replaces_existing_file() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "zonedock-config-test-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("layouts.json");

        let mut config = Config::default();
        config.presets.push(super::LayoutPreset {
            name: "第二套".to_string(),
            root: LayoutNode::zone(None),
        });
        config.zone_gap_px = 6;
        config.active_preset_index = 1;
        config.save_to(&path).unwrap();
        let first = Config::load_from(&path).unwrap();
        assert_eq!(first.zone_gap_px, 6);
        assert_eq!(first.active_preset_index, 1);

        config.zone_gap_px = 9;
        config.active_preset_index = 0;
        config.save_to(&path).unwrap();
        let second = Config::load_from(&path).unwrap();
        assert_eq!(second.zone_gap_px, 9);
        assert_eq!(second.active_preset_index, 0);
        assert!(!dir.join("layouts.json.tmp").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn golden_percents_parse_format_and_sanitize() {
        assert_eq!(super::parse_golden_percents("61.8").unwrap(), vec![61.8]);
        assert_eq!(
            super::parse_golden_percents("61.8, 70，80").unwrap(),
            vec![61.8, 70.0, 80.0]
        );
        assert_eq!(super::parse_golden_percents("0.618, 75%").unwrap(), vec![61.8, 75.0]);
        assert_eq!(super::format_golden_percents(&[61.8]), "61.8");
        assert_eq!(super::format_golden_percents(&[61.8, 70.0, 80.0]), "61.8, 70, 80");
        assert!(super::parse_golden_percents("").is_err());
        assert!(super::parse_golden_percents("abc").is_err());
        assert!(super::parse_golden_percents("0").is_err());
        assert!(super::parse_golden_percents("-50").is_err());

        let sanitized = Config::from_json(r#"{"golden_center_percents": []}"#).unwrap();
        assert_eq!(sanitized.golden_center_percents, vec![61.8]);
        assert!(!sanitized.golden_center_adapt_dock);
    }
}
