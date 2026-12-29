//! 便携版开机自启：注册表 Run（标准）与任务计划程序（管理员免 UAC）双通道。
//!
//! 设计约束：
//! - 只写入当前用户的 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，不碰 HKLM。
//! - 任务计划通道通过 `schtasks.exe` 操作名为 `ZoneDockAutoStart` 的任务，临时 XML 由 RAII 守卫清理。
//! - 所有 `Command::new("schtasks.exe")` 都带 `CREATE_NO_WINDOW`，避免控制台窗口闪现。
//! - 需要管理员权限时通过 `ShellExecuteExW` 的 `runas` 动词发起 UAC，并等待命令退出码。
//! - 纯逻辑函数（路径规范化、XML 生成/解析、输出解码）不访问真实注册表或任务计划程序，便于单测。

use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE, HWND,
    HINSTANCE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows::Win32::UI::Shell::SEE_MASK_NOCLOSEPROCESS;
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

/// 当前用户的标准自启注册表项。
pub const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
/// 注册表值名（也是任务计划里的任务名语义）。
pub const RUN_VALUE_NAME: &str = "ZoneDock";
/// 管理员免 UAC 通道使用的计划任务名。
pub const TASK_NAME: &str = "ZoneDockAutoStart";

/// 传给 `std::process::Command::creation_flags`，禁止创建控制台窗口。
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `HKEY_CURRENT_USER` 在 32 位下是 `0x80000001`；64 位 HKEY 为指针宽度，
/// 必须符号扩展为 `0xFFFF_FFFF_8000_0001`（即 `-2147483647_isize`），否则 FFI 传入的是错误的键句柄。
const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;

const KEY_QUERY_VALUE: u32 = 0x0001;
const KEY_SET_VALUE: u32 = 0x0002;
const REG_SZ: u32 = 1;

const CP_ACP: u32 = 0;
const CP_OEMCP: u32 = 1;

const WAIT_TIMEOUT_MS: u32 = 15_000;
const SCHTASKS_TIMEOUT_MS: u64 = 3_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartMode {
    Disabled,
    Standard,
    Elevated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartStatus {
    pub mode: AutostartMode,
    pub registered_path: Option<String>,
    pub path_matches_current: bool,
    pub has_registry_entry: bool,
    pub has_task_entry: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutostartError {
    UserCancelled,
    Failed(String),
}

// ---------------------------------------------------------------------------
// advapi32：注册表 Run 通道（原生 FFI，避免启用额外 windows feature）
// ---------------------------------------------------------------------------

#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(
        hkey: isize,
        lp_sub_key: *const u16,
        ul_options: u32,
        sam_desired: u32,
        phk_result: *mut isize,
    ) -> i32;
    fn RegQueryValueExW(
        hkey: isize,
        lp_value_name: *const u16,
        lp_reserved: *mut u32,
        lp_type: *mut u32,
        lp_data: *mut u8,
        lpcb_data: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        hkey: isize,
        lp_value_name: *const u16,
        reserved: u32,
        dw_type: u32,
        lp_data: *const u8,
        cb_data: u32,
    ) -> i32;
    fn RegDeleteValueW(hkey: isize, lp_value_name: *const u16) -> i32;
    fn RegCloseKey(hkey: isize) -> i32;
}

/// 已打开注册表键的 RAII 守卫，任何提前返回都会关闭句柄。
struct RegKey(isize);

impl Drop for RegKey {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 读取 `HKCU\...\Run\ZoneDock` 的原始命令行；值不存在或读取失败返回 `None`。
pub fn read_run_entry() -> Option<String> {
    let subkey = wide(RUN_SUBKEY);
    let value_name = wide(RUN_VALUE_NAME);
    let mut raw_key: isize = 0;
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut raw_key,
        )
    };
    if status != ERROR_SUCCESS.0 as i32 {
        return None;
    }
    let key = RegKey(raw_key);

    let mut value_type: u32 = 0;
    let mut size_bytes: u32 = 0;
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            value_name.as_ptr(),
            null_mut(),
            &mut value_type,
            null_mut(),
            &mut size_bytes,
        )
    };
    if status != ERROR_SUCCESS.0 as i32 || value_type != REG_SZ {
        return None;
    }

    // 预留 +1 个 u16 防止数据长度不是偶数或缺少终止符。
    let mut buf = vec![0_u16; (size_bytes as usize + 1) / 2 + 1];
    let mut cb_data = (buf.len() * size_of::<u16>()) as u32;
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            value_name.as_ptr(),
            null_mut(),
            &mut value_type,
            buf.as_mut_ptr() as *mut u8,
            &mut cb_data,
        )
    };
    if status != ERROR_SUCCESS.0 as i32 || value_type != REG_SZ {
        return None;
    }
    let units = (cb_data as usize / size_of::<u16>()).min(buf.len());
    let text = String::from_utf16_lossy(&buf[..units]);
    Some(text.trim_end_matches('\0').to_string())
}

/// 写入 `"<exe_path>"`（带引号的 UTF-16 NUL 结尾 `REG_SZ`）到 Run 项。
pub fn write_run_entry(exe_path: &Path) -> Result<(), String> {
    let subkey = wide(RUN_SUBKEY);
    let value_name = wide(RUN_VALUE_NAME);
    let mut raw_key: isize = 0;
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut raw_key,
        )
    };
    if status != ERROR_SUCCESS.0 as i32 {
        return Err(format!("打开注册表 Run 项失败（Win32 错误 {status}）"));
    }
    let key = RegKey(raw_key);

    let value = format!("\"{}\"", exe_path.display());
    let data: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    let cb_data = (data.len() * size_of::<u16>()) as u32;
    let status = unsafe {
        RegSetValueExW(
            key.0,
            value_name.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr() as *const u8,
            cb_data,
        )
    };
    if status != ERROR_SUCCESS.0 as i32 {
        return Err(format!("写入注册表 Run 项失败（Win32 错误 {status}）"));
    }
    Ok(())
}

/// 删除 Run 项；值或键不存在视为已清理成功。
pub fn delete_run_entry() -> Result<(), String> {
    let subkey = wide(RUN_SUBKEY);
    let value_name = wide(RUN_VALUE_NAME);
    let mut raw_key: isize = 0;
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut raw_key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND.0 as i32 {
        return Ok(());
    }
    if status != ERROR_SUCCESS.0 as i32 {
        return Err(format!("打开注册表 Run 项失败（Win32 错误 {status}）"));
    }
    let key = RegKey(raw_key);

    let status = unsafe { RegDeleteValueW(key.0, value_name.as_ptr()) };
    if status == ERROR_SUCCESS.0 as i32 || status == ERROR_FILE_NOT_FOUND.0 as i32 {
        Ok(())
    } else {
        Err(format!("删除注册表 Run 项失败（Win32 错误 {status}）"))
    }
}

// ---------------------------------------------------------------------------
// kernel32：OEM / ACP 输出解码回退
// ---------------------------------------------------------------------------

#[link(name = "kernel32")]
extern "system" {
    fn MultiByteToWideChar(
        code_page: u32,
        dw_flags: u32,
        lp_multi_byte_str: *const u8,
        cb_multi_byte: i32,
        lp_wide_char_str: *mut u16,
        wide_char_count: i32,
    ) -> i32;
}

fn decode_multibyte(bytes: &[u8], code_page: u32) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let len = bytes.len().min(i32::MAX as usize) as i32;
    let needed = unsafe { MultiByteToWideChar(code_page, 0, bytes.as_ptr(), len, null_mut(), 0) };
    if needed <= 0 {
        return String::new();
    }
    let mut wide_buf = vec![0_u16; needed as usize];
    let written = unsafe {
        MultiByteToWideChar(
            code_page,
            0,
            bytes.as_ptr(),
            len,
            wide_buf.as_mut_ptr(),
            needed,
        )
    };
    if written <= 0 {
        return String::new();
    }
    wide_buf.truncate(written as usize);
    String::from_utf16_lossy(&wide_buf)
}

fn replacement_count(text: &str) -> usize {
    text.chars().filter(|&ch| ch == '\u{FFFD}').count()
}

/// 解码 `schtasks.exe` 的输出：UTF-16LE BOM → 合法 UTF-8 → OEM/ACP 代码页回退。
pub fn decode_schtasks_output(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    // 控制台重定向输出通常是 OEM 代码页；ANSI 作为回退，取替换字符更少者。
    let oem = decode_multibyte(bytes, CP_OEMCP);
    let acp = decode_multibyte(bytes, CP_ACP);
    if replacement_count(&oem) <= replacement_count(&acp) {
        oem
    } else {
        acp
    }
}

// ---------------------------------------------------------------------------
// 计划任务 XML 与 schtasks.exe 通道
// ---------------------------------------------------------------------------

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let entity = after.find(';').filter(|&end| end <= 10).map(|end| &after[1..end]);
        let replacement = match entity {
            Some("amp") => Some('&'),
            Some("lt") => Some('<'),
            Some("gt") => Some('>'),
            Some("quot") => Some('"'),
            Some("apos") => Some('\''),
            _ => None,
        };
        if let (Some(ch), Some(end)) = (replacement, after.find(';')) {
            out.push(ch);
            rest = &after[end + 1..];
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

/// 生成任务计划程序 1.2 XML：登录时以最高可用权限运行当前可执行文件。
pub fn build_task_xml(exe_path: &Path) -> String {
    let exe = exe_path.to_string_lossy();
    let command = if exe.chars().any(char::is_whitespace) {
        format!("\"{exe}\"")
    } else {
        exe.to_string()
    };
    let working_dir = exe_path
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default();

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n\
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\r\n\
  <RegistrationInfo>\r\n\
    <Description>ZoneDock 开机自动启动（管理员免 UAC）</Description>\r\n\
  </RegistrationInfo>\r\n\
  <Triggers>\r\n\
    <LogonTrigger>\r\n\
      <Enabled>true</Enabled>\r\n\
    </LogonTrigger>\r\n\
  </Triggers>\r\n\
  <Settings>\r\n\
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\r\n\
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\r\n\
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\r\n\
    <AllowHardTerminate>true</AllowHardTerminate>\r\n\
    <StartWhenAvailable>false</StartWhenAvailable>\r\n\
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\r\n\
    <IdleSettings>\r\n\
      <StopOnIdleEnd>false</StopOnIdleEnd>\r\n\
      <RestartOnIdle>false</RestartOnIdle>\r\n\
    </IdleSettings>\r\n\
    <AllowStartOnDemand>true</AllowStartOnDemand>\r\n\
    <Enabled>true</Enabled>\r\n\
    <Hidden>false</Hidden>\r\n\
    <RunOnlyIfIdle>false</RunOnlyIfIdle>\r\n\
    <WakeToRun>false</WakeToRun>\r\n\
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\r\n\
    <Priority>7</Priority>\r\n\
  </Settings>\r\n\
  <Principals>\r\n\
    <Principal id=\"Author\">\r\n\
      <LogonType>InteractiveToken</LogonType>\r\n\
      <RunLevel>HighestAvailable</RunLevel>\r\n\
    </Principal>\r\n\
  </Principals>\r\n\
  <Actions Context=\"Author\">\r\n\
    <Exec>\r\n\
      <Command>{}</Command>\r\n\
      <WorkingDirectory>{}</WorkingDirectory>\r\n\
    </Exec>\r\n\
  </Actions>\r\n\
</Task>\r\n",
        escape_xml(&command),
        escape_xml(&working_dir)
    )
}

/// XML 文本编码为带 UTF-16LE BOM 的字节流（任务计划程序 `/XML` 要求）。
pub fn encode_utf16le_bom(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// 从任务 XML 中提取 `<Command>` 文本：去实体、去首尾空白与最外层引号。
pub fn extract_task_command_from_xml(xml: &str) -> Option<String> {
    const START_TAG: &str = "<Command>";
    const END_TAG: &str = "</Command>";
    let content_start = xml.find(START_TAG)? + START_TAG.len();
    let content_len = xml[content_start..].find(END_TAG)?;
    let raw = xml[content_start..content_start + content_len].trim();
    let unescaped = unescape_xml(raw);
    let trimmed = unescaped.trim();
    let unquoted = if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    Some(unquoted.trim().to_string())
}

fn run_command_with_timeout(mut cmd: Command, timeout_ms: u64) -> Result<Output, String> {
    let mut child = cmd
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("启动命令失败：{err}"))?;
    let mut stdout_pipe = child.stdout.take().expect("stdout was piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr was piped");
    let stdout_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::copy(&mut stdout_pipe, &mut buf);
        buf
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::copy(&mut stderr_pipe, &mut buf);
        buf
    });

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(format!("命令执行超时（{timeout_ms}ms）"));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(format!("读取命令状态失败：{err}"));
            }
        }
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// 读取计划任务是否存在及其 `<Command>`。任务存在但未解析出命令时返回 `Some("")`。
pub fn read_task_entry() -> Option<String> {
    let mut cmd = Command::new("schtasks.exe");
    cmd.args(["/Query", "/TN", TASK_NAME, "/XML"])
        .creation_flags(CREATE_NO_WINDOW);
    let output = run_command_with_timeout(cmd, SCHTASKS_TIMEOUT_MS).ok()?;
    if !output.status.success() {
        return None;
    }
    let xml = decode_schtasks_output(&output.stdout);
    Some(extract_task_command_from_xml(&xml).unwrap_or_default())
}

/// `SHELLEXECUTEINFOW` 的 x64/x86 原生布局（windows crate 中该函数受未启用的 feature 门控）。
#[cfg_attr(target_arch = "x86", repr(C, packed(1)))]
#[cfg_attr(not(target_arch = "x86"), repr(C))]
struct ShellExecuteInfoW {
    cb_size: u32,
    f_mask: u32,
    hwnd: HWND,
    lp_verb: PCWSTR,
    lp_file: PCWSTR,
    lp_parameters: PCWSTR,
    lp_directory: PCWSTR,
    n_show: i32,
    h_inst_app: HINSTANCE,
    lp_id_list: *mut c_void,
    lp_class: PCWSTR,
    hkey_class: isize,
    dw_hot_key: u32,
    h_icon_or_monitor: HANDLE,
    h_process: HANDLE,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<ShellExecuteInfoW>() == 112);

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteExW(exec_info: *mut ShellExecuteInfoW) -> i32;
}

fn run_schtasks_direct(args: &str) -> Result<(), AutostartError> {
    let mut cmd = Command::new("schtasks.exe");
    cmd.raw_arg(args).creation_flags(CREATE_NO_WINDOW);
    let output = run_command_with_timeout(cmd, SCHTASKS_TIMEOUT_MS)
        .map_err(|err| AutostartError::Failed(format!("启动 schtasks.exe 失败：{err}")))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = decode_schtasks_output(&output.stderr);
    let stdout = decode_schtasks_output(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    Err(AutostartError::Failed(format!(
        "schtasks.exe 失败（退出码 {}）：{detail}",
        output.status.code().unwrap_or(-1)
    )))
}

/// 执行一条 `schtasks.exe` 命令：已提权时直接无窗口运行；否则通过 `runas` 发起 UAC 并等待结果。
pub fn run_schtasks_elevated(owner: HWND, args: &str) -> Result<(), AutostartError> {
    if crate::win32::is_process_elevated() {
        return run_schtasks_direct(args);
    }

    let wide_args = wide(args);
    let mut info: ShellExecuteInfoW = unsafe { std::mem::zeroed() };
    info.cb_size = size_of::<ShellExecuteInfoW>() as u32;
    info.f_mask = SEE_MASK_NOCLOSEPROCESS;
    info.hwnd = owner;
    info.lp_verb = w!("runas");
    info.lp_file = w!("schtasks.exe");
    info.lp_parameters = PCWSTR(wide_args.as_ptr());
    info.lp_directory = PCWSTR::null();
    info.n_show = SW_HIDE.0;

    let launched = unsafe { ShellExecuteExW(&mut info) };
    if launched == 0 {
        let err = unsafe { GetLastError() };
        if err == ERROR_CANCELLED {
            return Err(AutostartError::UserCancelled);
        }
        return Err(AutostartError::Failed(format!(
            "请求管理员权限失败（Win32 错误 {}）",
            err.0
        )));
    }

    let process = info.h_process;
    if process.0.is_null() {
        return Err(AutostartError::Failed(
            "无法获取 schtasks.exe 进程句柄".to_string(),
        ));
    }

    let wait = unsafe { WaitForSingleObject(process, WAIT_TIMEOUT_MS) };
    if wait != WAIT_OBJECT_0 {
        let _ = unsafe { CloseHandle(process) };
        return if wait == WAIT_TIMEOUT {
            Err(AutostartError::Failed(
                "等待 schtasks.exe 完成超时（15 秒）".to_string(),
            ))
        } else {
            Err(AutostartError::Failed(format!(
                "等待 schtasks.exe 失败（等待结果 {}）",
                wait.0
            )))
        };
    }

    let mut exit_code: u32 = 1;
    let got_exit_code = unsafe { GetExitCodeProcess(process, &mut exit_code) }.is_ok();
    let read_error = if got_exit_code {
        0
    } else {
        unsafe { GetLastError() }.0
    };
    let _ = unsafe { CloseHandle(process) };

    if !got_exit_code {
        return Err(AutostartError::Failed(format!(
            "读取 schtasks.exe 退出码失败（Win32 错误 {read_error}）"
        )));
    }
    if exit_code == 0 {
        Ok(())
    } else {
        Err(AutostartError::Failed(format!(
            "schtasks.exe 退出码 {exit_code}"
        )))
    }
}

/// `%TEMP%\zonedock_autostart_<pid>.xml` 的 RAII 清理守卫。
struct TempXmlGuard {
    path: PathBuf,
}

impl TempXmlGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempXmlGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

// ---------------------------------------------------------------------------
// 路径规范化、状态查询与模式应用
// ---------------------------------------------------------------------------

/// 规范化可执行文件路径：去空白与最外层引号、去 `\\?\` 前缀、统一反斜杠、转小写。
pub fn normalize_exe_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let unquoted = if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    let trimmed = unquoted.trim();
    let without_prefix = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    without_prefix.replace('/', "\\").to_lowercase()
}

/// 注册的命令行（可带引号、`\\?\` 前缀、正斜杠、不同大小写）是否指向当前可执行文件。
pub fn paths_match(registered: &str, current_exe: &Path) -> bool {
    let registered = normalize_exe_path(registered);
    if registered.is_empty() {
        return false;
    }
    let current = normalize_exe_path(&current_exe.to_string_lossy());
    registered == current
}

/// 实时查询两个通道；任务通道优先作为生效模式与路径来源。
pub fn query_status() -> AutostartStatus {
    let registry = read_run_entry();
    let task = read_task_entry();
    let has_registry_entry = registry.is_some();
    let has_task_entry = task.is_some();
    let current_exe = std::env::current_exe().ok();

    let (mode, registered_path) = if has_task_entry {
        (AutostartMode::Elevated, task)
    } else if has_registry_entry {
        (AutostartMode::Standard, registry)
    } else {
        (AutostartMode::Disabled, None)
    };
    let path_matches_current = match (registered_path.as_deref(), current_exe.as_deref()) {
        (Some(registered), Some(current)) => paths_match(registered, current),
        _ => false,
    };

    AutostartStatus {
        mode,
        registered_path,
        path_matches_current,
        has_registry_entry,
        has_task_entry,
    }
}

fn delete_task_args() -> String {
    format!("/Delete /TN \"{TASK_NAME}\" /F")
}

/// 应用目标模式并返回重新查询后的真实状态。
///
/// 双通道互斥由调用顺序保证：切到标准模式前先删除计划任务（UAC 取消则立即中止，避免双启）；
/// 切到管理员模式并成功创建任务后再删除注册表项。
pub fn apply_mode(owner: HWND, target: AutostartMode) -> Result<AutostartStatus, AutostartError> {
    match target {
        AutostartMode::Disabled => {
            delete_run_entry().map_err(AutostartError::Failed)?;
            if read_task_entry().is_some() {
                run_schtasks_elevated(owner, &delete_task_args())?;
            }
            Ok(query_status())
        }
        AutostartMode::Standard => {
            if read_task_entry().is_some() {
                run_schtasks_elevated(owner, &delete_task_args())?;
            }
            let exe = std::env::current_exe().map_err(|err| {
                AutostartError::Failed(format!("无法获取当前程序路径：{err}"))
            })?;
            write_run_entry(&exe).map_err(AutostartError::Failed)?;
            Ok(query_status())
        }
        AutostartMode::Elevated => {
            let exe = std::env::current_exe().map_err(|err| {
                AutostartError::Failed(format!("无法获取当前程序路径：{err}"))
            })?;
            let xml = build_task_xml(&exe);
            let temp_path = std::env::temp_dir()
                .join(format!("zonedock_autostart_{}.xml", std::process::id()));
            let guard = TempXmlGuard::new(temp_path);
            std::fs::write(guard.path(), encode_utf16le_bom(&xml)).map_err(|err| {
                AutostartError::Failed(format!("写入计划任务临时 XML 失败：{err}"))
            })?;
            let args = format!(
                "/Create /TN \"{TASK_NAME}\" /XML \"{}\" /F",
                guard.path().display()
            );
            run_schtasks_elevated(owner, &args)?;
            delete_run_entry().map_err(AutostartError::Failed)?;
            Ok(query_status())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hkey_current_user_sign_extends_correctly_on_64bit() {
        assert_eq!(HKEY_CURRENT_USER, -2147483647_isize);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(HKEY_CURRENT_USER as usize, 0xFFFF_FFFF_8000_0001_usize);
    }

    #[test]
    fn paths_match_handles_quotes_verbatim_prefix_slashes_and_case() {
        let current = Path::new(r"D:\Apps\My Tools (x64)\ZoneDock\ZoneDock.exe");
        assert!(paths_match(
            r#""D:\Apps\My Tools (x64)\ZoneDock\ZoneDock.exe""#,
            current
        ));
        assert!(paths_match(
            r"\\?\d:\apps\my tools (x64)\zonedock\ZONEDOCK.EXE",
            current
        ));
        assert!(paths_match(
            "d:/APPS/MY TOOLS (X64)/zonedock/Zonedock.exe",
            current
        ));
        assert!(paths_match(
            r#"  "\\?\D:\Apps\My Tools (x64)\ZoneDock\ZoneDock.exe"  "#,
            current
        ));
        assert!(!paths_match(
            r"D:\Apps\My Tools (x64)\ZoneDock\old\ZoneDock.exe",
            current
        ));
        assert!(!paths_match("", current));
        assert!(!paths_match(r#""""#, current));

        assert_eq!(
            normalize_exe_path(r#"  "\\?\D:\Test\中文目录\ZoneDock.exe"  "#),
            r"d:\test\中文目录\zonedock.exe"
        );
        assert_eq!(normalize_exe_path("F:/temp//ZoneDock.EXE"), r"f:\temp\\zonedock.exe");
    }

    #[test]
    fn task_xml_roundtrips_spaces_parentheses_and_chinese_paths() {
        let spaced = Path::new(r"D:\Apps\My Tools (x64)\ZoneDock\ZoneDock.exe");
        let xml = build_task_xml(spaced);
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-16\"?>"));
        assert!(xml.contains(
            "xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\""
        ));
        assert!(xml.contains("<Triggers>"));
        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<AllowHardTerminate>true</AllowHardTerminate>"));
        assert!(xml.contains("<StartWhenAvailable>false</StartWhenAvailable>"));
        assert!(xml.contains("<RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>"));
        assert!(xml.contains("<AllowStartOnDemand>true</AllowStartOnDemand>"));
        assert!(xml.contains("<Enabled>true</Enabled>"));
        assert!(xml.contains("<Hidden>false</Hidden>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<Priority>7</Priority>"));
        assert!(xml.contains(
            "<Command>&quot;D:\\Apps\\My Tools (x64)\\ZoneDock\\ZoneDock.exe&quot;</Command>"
        ));
        assert!(xml.contains(
            "<WorkingDirectory>D:\\Apps\\My Tools (x64)\\ZoneDock</WorkingDirectory>"
        ));
        assert_eq!(
            extract_task_command_from_xml(&xml).as_deref(),
            Some(r"D:\Apps\My Tools (x64)\ZoneDock\ZoneDock.exe")
        );

        let encoded = encode_utf16le_bom(&xml);
        assert_eq!(&encoded[..2], &[0xFF, 0xFE]);
        assert_eq!(encoded.len(), 2 + xml.encode_utf16().count() * 2);
        let decoded_units: Vec<u16> = encoded[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(String::from_utf16(&decoded_units).unwrap(), xml);

        let chinese = Path::new(r"D:\Test\中文目录\ZoneDock.exe");
        let xml_cn = build_task_xml(chinese);
        assert!(xml_cn.contains("<Command>D:\\Test\\中文目录\\ZoneDock.exe</Command>"));
        assert!(xml_cn.contains("<WorkingDirectory>D:\\Test\\中文目录</WorkingDirectory>"));
        assert_eq!(
            extract_task_command_from_xml(&xml_cn).as_deref(),
            Some(r"D:\Test\中文目录\ZoneDock.exe")
        );
        let encoded_cn = encode_utf16le_bom(&xml_cn);
        assert_eq!(&encoded_cn[..2], &[0xFF, 0xFE]);
        assert_eq!(encoded_cn.len(), 2 + xml_cn.encode_utf16().count() * 2);

        // XML 转义/反转义与带空格命令的去引号。
        let tricky = Path::new(r#"D:\A&B <C> "D" 'E'\ZoneDock.exe"#);
        let xml_tricky = build_task_xml(tricky);
        assert!(xml_tricky.contains("&amp;"));
        assert!(xml_tricky.contains("&lt;C&gt;"));
        assert!(xml_tricky.contains("&quot;D&quot;"));
        assert!(xml_tricky.contains("&apos;E&apos;"));
        assert_eq!(
            extract_task_command_from_xml(&xml_tricky).as_deref(),
            Some(r#"D:\A&B <C> "D" 'E'\ZoneDock.exe"#)
        );
        assert_eq!(escape_xml(r#"A&B<C>D"E'F"#), "A&amp;B&lt;C&gt;D&quot;E&apos;F");
        assert_eq!(unescape_xml("A&amp;B&lt;C&gt;D&quot;E&apos;F"), r#"A&B<C>D"E'F"#);
    }

    #[test]
    fn decode_schtasks_output_handles_utf16le_bom_and_utf8() {
        let sample = "<Task><Actions><Exec><Command>D:\\Test\\中文目录\\ZoneDock.exe</Command></Exec></Actions></Task>";
        let utf16 = encode_utf16le_bom(sample);
        assert_eq!(decode_schtasks_output(&utf16), sample);
        assert_eq!(
            extract_task_command_from_xml(&decode_schtasks_output(&utf16)).as_deref(),
            Some(r"D:\Test\中文目录\ZoneDock.exe")
        );

        let utf8 = sample.as_bytes();
        assert_eq!(decode_schtasks_output(utf8), sample);
        assert_eq!(
            extract_task_command_from_xml(&decode_schtasks_output(utf8)).as_deref(),
            Some(r"D:\Test\中文目录\ZoneDock.exe")
        );

        assert_eq!(decode_schtasks_output(&[]), "");
        // 任务存在但 XML 里没有 Command：仍应能判定任务存在。
        let no_command = "<Task><Actions/></Task>";
        assert_eq!(decode_schtasks_output(&encode_utf16le_bom(no_command)), no_command);
        assert_eq!(extract_task_command_from_xml(no_command), None);
    }
}
