# ZoneDock（贴格）

极轻量的纯 Rust + Win32 Windows 窗口管理工具：左右贴边停靠、公式分区网格、黄金居中与可视化布局编辑器。

- **纯净实现**：仅使用 `windows`、`serde`、`serde_json` 三个直接依赖，直接调用 Win32 API，**不使用 AppBar**（不抢占/修改系统工作区）。
- **单文件便携**：只有一个 `ZoneDock.exe`，配置保存在同目录 `layouts.json`，**退出无残留**（临时屏蔽的 Windows 原生贴靠会在退出时恢复，托盘图标与热键自动清理）。

## 下载使用

直接从 GitHub Releases 下载单文件便携版 `ZoneDock.exe`（约 0.73 MB）。
放入任意可写文件夹双击即可运行（已静态链接 CRT，无需安装 VC++ 运行库）。

## 核心功能

- **左右双缘贴边停靠**：拖到屏幕左/右缘上半部松手保持当前宽度停靠（超上限自动压缩），下半部松手压到最窄停靠（适合小程序等窄窗口）；中间窗口自动补位；拖出停靠带松手即还原停靠前的位置与宽高。
- **自由公式分区网格**：分区宽度/高度支持百分比与算式（如 `50`、`100/2`、`50/3`）、固定像素 `469px`、逻辑像素 `313dip`（随 DPI 缩放）以及剩余空间自适应 `auto`。
- **黄金矩形居中**：以约 `1.618:1` 比例居中窗口，默认宽度占比 `61.8%`，支持配置多档循环切换。
- **可视化布局编辑器**：内置「当前分区」「全局选项」双标签页，点按钮添加横/竖分隔线、拖拽分隔线调整比例、修改公式实时预览，界面 DPI 自适应。
- **双通道便携开机自启**：标准模式写入当前用户注册表 `HKCU\...\Run`；可选计划任务通道（任务名 `ZoneDockAutoStart`）实现管理员权限开机自启且免 UAC 弹窗。

## 操作速查

### 鼠标手势

| 操作 | 效果 |
| --- | --- |
| 拖窗口到屏幕左/右缘上半部松手 | 保持当前宽度贴左/右停靠 |
| 拖窗口到屏幕左/右缘下半部松手 | 最窄宽度贴左/右停靠 |
| 拖动已停靠窗口离开停靠带 | 出列并在松手处还原停靠前宽高 |
| 拖拽窗口时单击鼠标右键 | 在光标处弹出「✦ 黄金居中」卡片并显示分区网格 |
| 卡片弹出后立即松手 | 执行黄金矩形居中 |
| 光标移到下方分区后松手 | 将窗口放入高亮的公式分区 |
| 网格显示期间滚动滚轮 | 循环切换布局预设（悬停在黄金卡片上时切换黄金档位） |
| 双击托盘图标 / 右键托盘菜单 | 打开可视化布局编辑器（含自启开关） / 切换预设、热键开关、管理员重启与帮助 |

### 全局快捷键（⚠️ 默认关闭，防止与其他软件冲突）

需在托盘菜单或编辑器「全局选项 → 启用全局快捷键」中手动开启；关闭后立即注销全部热键。

| 快捷键 | 功能 |
| --- | --- |
| `Ctrl + Alt + ←` / `→` | 向左 / 向右停靠（最窄宽度）；若已贴在对面则出列还原 |
| `Ctrl + Alt + Shift + ←` / `→` | 向左 / 向右保持当前宽度停靠 |
| `Ctrl + Alt + 0` | 释放全部停靠窗口并还原 |
| `Ctrl + Alt + Tab` | 循环切换布局预设 |
| `Ctrl + Alt + C` | 黄金矩形居中 |

## 运行环境与权限

- **系统**：Windows 10 (1703+) / Windows 11（x64）。已在 Win11 实机验证，API 兼容 Win10 1703+（如在 Win10 遇到问题欢迎反馈）。
- **免运行库**：通过 `.cargo/config.toml` 配置 `+crt-static` 静态链接 CRT，编译产物开箱即用，无需安装 VC++ 运行库。
- **UIPI（用户界面权限隔离）**：普通权限运行时无法拖动或缩放以管理员身份运行的窗口（如任务管理器、部分 Everything 实例）。如需管理这类窗口，请右键托盘图标选择「以管理员身份重启」。

## 配置说明

配置文件为 `ZoneDock.exe` 同目录下的 `layouts.json`（首次启动自动生成；修改后可在托盘菜单点击「重新加载配置」生效）。精简示例：

```json
{
  "suppress_windows_snap": false,
  "enable_hotkeys": false,
  "golden_center_percents": [61.8, 70],
  "undock_drag_threshold_px": 80,
  "presets": [
    {
      "name": "左右对半",
      "root": {
        "type": "split",
        "direction": "horizontal",
        "children": [
          { "size": "50", "node": { "type": "zone" } },
          { "size": "50", "node": { "type": "zone" } }
        ]
      }
    }
  ]
}
```

关键字段：

- `suppress_windows_snap`（默认 `false`）：运行时临时屏蔽 Windows 原生贴靠（Aero Snap），退出时自动恢复。
- `enable_hotkeys`（默认 `false`）：是否注册全局快捷键。
- `golden_center_percents`（默认 `[61.8]`）：黄金居中宽度百分比档位列表（范围 10–95）。
- `undock_drag_threshold_px`（默认 `80`）：触发「拖出停靠带还原」所需的拖拽位移阈值（像素）。
- 其余常用项：`zone_gap_px`（分区间距，默认 `0`）、`right_edge_trigger_px`（屏幕边缘触发宽度，默认 `44`）、`max_dock_ratio`（左+右两侧合计停靠总宽上限比例，默认 `0.70`）、`active_preset_index`（当前预设索引）。缺省字段会自动填充默认值。

## 从源码构建

环境要求：

1. Rust `1.82+`，工具链使用 `stable-x86_64-pc-windows-msvc`。
2. Visual Studio Build Tools（或完整 VS），安装「使用 C++ 的桌面开发」工作负载（含 MSVC 链接器与 Windows 10/11 SDK）。

构建与测试：

```powershell
cargo build --release --target x86_64-pc-windows-msvc
cargo test
```

编译产物位于 `target\x86_64-pc-windows-msvc\release\ZoneDock.exe`。仓库也提供便携环境辅助脚本 `scripts/cargo-env.ps1`（若仓库旁存在 `_toolchain\rust` 则自动使用，否则使用 `PATH` 中的 `cargo.exe`，并通过 `vswhere.exe` 自动定位 MSVC 环境）。

## 许可证

本项目基于 [MIT License](LICENSE) 开源。
