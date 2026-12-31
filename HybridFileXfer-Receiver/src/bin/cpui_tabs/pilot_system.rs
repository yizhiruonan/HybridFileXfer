//! 当前用户级自启动（HKCU Run）与「发送到」快捷方式的 CPUI 试用专用实现。
//!
//! 与正式版彻底隔离：只读写本试用独占的 Run 值
//! `HybridFileXfer-CPUI-Pilot` 与 `SendTo\发送到手机（CPUI 试用）.lnk`，绝不
//! 打开、覆盖或删除正式版的 `HybridFileXfer-Receiver` 值或 `发送到手机.lnk`。
//!
//! `probe()` 只读；只有 `set_autostart` / `set_sendto` 会改动当前用户自己的项。
//! 快捷方式用原生 COM（`CLSID_ShellLink` + `IShellLinkW` + `IPersistFile`）
//! 写出，不启动任何子进程、不显示任何窗口。

#![cfg(windows)]

use std::ffi::{c_void, OsStr};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
};

type Hresult = windows_sys::core::HRESULT;

/// CPUI 试用独占的 HKCU Run 值名（正式版是 `HybridFileXfer-Receiver`）。
#[cfg(feature = "formal-release")]
pub(super) const RUN_VALUE_NAME: &str = "HybridFileXfer-Receiver";
#[cfg(not(feature = "formal-release"))]
pub(super) const RUN_VALUE_NAME: &str = "HybridFileXfer-CPUI-Pilot";
/// SendTo shortcut name; formal release uses the official name, trial stays isolated.
#[cfg(feature = "formal-release")]
pub(super) const SENDTO_SHORTCUT_NAME: &str = "发送到手机.lnk";
#[cfg(not(feature = "formal-release"))]
pub(super) const SENDTO_SHORTCUT_NAME: &str = "发送到手机（CPUI 试用）.lnk";

/// 试用版在注册表中的自启动命令行使用的启动标记。
const PILOT_FLAG: &str = "--cpui-receiver-pilot";
/// 当前用户 Run 键（只写其中自己的值，绝不删除键本身）。
const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// 正式版快捷方式名；正式版启动迁移时只删除目标属于本程序的旧静态入口。
const PRODUCTION_SENDTO_NAME: &str = "发送到手机.lnk";
/// 旧试用静态入口名，正式版迁移时清理（仅目标为本程序时）。
const TRIAL_SENDTO_NAME: &str = "发送到手机（CPUI 试用）.lnk";
/// 正式版动态设备菜单目录（SendTo 下的子文件夹会被资源管理器展开为二级菜单）。
pub(super) const SENDTO_MENU_DIR_NAME: &str = "多轨快传";
/// 没有已连接设备时的占位快捷方式名。
pub(super) const SENDTO_PLACEHOLDER_STEM: &str = "未发现已连接的设备";
/// 占位入口的伪路由键：只唤醒主窗并提示，不触发任何发送。
pub(super) const SENDTO_NO_DEVICE_TARGET: &str = "__no_device__";
/// 记录本程序在菜单目录中拥有哪些 .lnk，清理时绝不碰用户自己放进去的文件。
pub(super) const SENDTO_MANIFEST_NAME: &str = ".hfx-sendto-menu";
/// 试用版快捷方式的描述文字。
#[cfg(feature = "formal-release")]
const SENDTO_DESCRIPTION: &str = "发送到手机";
#[cfg(not(feature = "formal-release"))]
const SENDTO_DESCRIPTION: &str = "发送到手机（CPUI 试用）";

/// 自启动与「发送到」集成的探测结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct IntegrationState {
    pub autostart: bool,
    pub sendto: bool,
}

/// 写入 HKCU Run 的完整命令行：`"<exe>" --cpui-receiver-pilot --autostart`。
///
/// 路径按 Windows 命令行规则加引号（路径中的空格不会拆开参数）。
pub(super) fn autostart_command(exe: &Path) -> String {
    #[cfg(feature = "formal-release")]
    {
        format!(
            "{} --autostart",
            quote_windows_argument(&exe.to_string_lossy())
        )
    }
    #[cfg(not(feature = "formal-release"))]
    {
        format!(
            "{} --cpui-receiver-pilot --autostart",
            quote_windows_argument(&exe.to_string_lossy())
        )
    }
}

/// 写入 SendTo 快捷方式的参数；Explorer 拖入/选中的文件路径由系统追加在后面。
pub(super) fn sendto_arguments() -> &'static str {
    #[cfg(feature = "formal-release")]
    {
        "--send"
    }
    #[cfg(not(feature = "formal-release"))]
    {
        "--cpui-receiver-pilot --send"
    }
}

/// `<appdata>/Microsoft/Windows/SendTo/发送到手机（CPUI 试用）.lnk`。
pub(super) fn sendto_shortcut_path(appdata: &Path) -> PathBuf {
    appdata
        .join("Microsoft")
        .join("Windows")
        .join("SendTo")
        .join(SENDTO_SHORTCUT_NAME)
}

/// `<appdata>/Microsoft/Windows/SendTo/多轨快传`（正式版动态设备菜单目录）。
pub(super) fn sendto_menu_dir(appdata: &Path) -> PathBuf {
    appdata
        .join("Microsoft")
        .join("Windows")
        .join("SendTo")
        .join(SENDTO_MENU_DIR_NAME)
}

/// `<appdata>/Microsoft/Windows/SendTo/发送到手机.lnk`（正式版旧静态入口）。
pub(super) fn production_sendto_path(appdata: &Path) -> PathBuf {
    appdata
        .join("Microsoft")
        .join("Windows")
        .join("SendTo")
        .join(PRODUCTION_SENDTO_NAME)
}

/// `<appdata>/Microsoft/Windows/SendTo/发送到手机（CPUI 试用）.lnk`。
pub(super) fn trial_sendto_path(appdata: &Path) -> PathBuf {
    appdata
        .join("Microsoft")
        .join("Windows")
        .join("SendTo")
        .join(TRIAL_SENDTO_NAME)
}

/// 只读探测真实环境：自己的 Run 值是否为非空 `REG_SZ` 且带试用启动标记，
/// 以及自己的 SendTo 快捷方式文件是否存在。不写注册表、不创建任何目录或文件。
pub(super) fn probe() -> IntegrationState {
    IntegrationState {
        autostart: autostart_present(),
        sendto: sendto_present(),
    }
}

/// 启用或停用当前用户的开机自启动，返回操作后的真实 `probe()` 状态。
///
/// `enabled == true` 时只写 `RUN_VALUE_NAME` 一个 `REG_SZ` 值并回读校验；
/// `enabled == false` 时只删除 `RUN_VALUE_NAME`（值或键不存在视为成功），
/// 绝不删除或改动 Run 键中的其他值。
pub(super) fn set_autostart(exe: &Path, enabled: bool) -> Result<IntegrationState, String> {
    if enabled {
        validate_exe_path(exe)?;
        let command = autostart_command(exe);
        write_own_run_value(&command)
            .map_err(|code| format!("设置开机自启动失败：{}", win32_error_text(code)))?;
        let state = probe();
        if !state.autostart {
            return Err(
                "设置开机自启动后校验失败：未在 HKCU Run 中检测到本试用版的启动项".to_string(),
            );
        }
        let stored = match query_own_run_value() {
            Ok(Some((value_type, bytes))) if value_type == REG_SZ => decode_reg_sz(&bytes),
            _ => None,
        };
        if stored.as_deref() != Some(command.as_str()) {
            return Err("设置开机自启动后校验失败：读回的启动命令与写入内容不一致".to_string());
        }
        Ok(state)
    } else {
        delete_own_run_value()
            .map_err(|code| format!("取消开机自启动失败：{}", win32_error_text(code)))?;
        let state = probe();
        if state.autostart {
            return Err(
                "取消开机自启动后校验失败：HKCU Run 中仍检测到本试用版的启动项".to_string(),
            );
        }
        Ok(state)
    }
}

/// 创建或删除本试用独占的「发送到」快捷方式，返回操作后的真实 `probe()` 状态。
///
/// 只操作 `%APPDATA%\Microsoft\Windows\SendTo\发送到手机（CPUI 试用）.lnk`；
/// 正式版 `发送到手机.lnk` 不会被读取、覆盖或删除。删除时文件不存在视为成功。
pub(super) fn set_sendto(exe: &Path, enabled: bool) -> Result<IntegrationState, String> {
    let appdata = appdata_dir()
        .ok_or_else(|| "找不到 %APPDATA% 环境变量，无法定位“发送到”文件夹".to_string())?;
    #[cfg(feature = "formal-release")]
    {
        // 正式版：自定义二级右键菜单（HKCU 静态级联动词）。启用先创建根项
        // 并隐藏空设备菜单，运行中的主循环随后按真实 Connected 会话写入设备
        // 子项；停用删除本模块自己的注册表键并清理旧 SendTo 静态入口。
        if enabled {
            super::pilot_sendto_menu::sync_menu(exe, &[])?;
        } else {
            super::pilot_sendto_menu::clear_menu()?;
        }
        cleanup_legacy_sendto(&appdata)?;
        let state = probe();
        if state.sendto != enabled {
            return Err(if enabled {
                "创建“多轨快传”右键菜单后校验失败：注册表根项不存在".to_string()
            } else {
                "关闭多轨快传右键菜单后校验失败：注册表项或旧入口仍然存在".to_string()
            });
        }
        return Ok(state);
    }
    #[cfg(not(feature = "formal-release"))]
    {
        let present = apply_sendto(&appdata, exe, enabled)?;
        if present != enabled {
            return Err(if enabled {
                "创建“发送到手机（CPUI 试用）”快捷方式后校验失败：快捷方式文件不存在或为空"
                    .to_string()
            } else {
                "取消发送到快捷方式后校验失败：本试用版的快捷方式文件仍然存在".to_string()
            });
        }
        let state = probe();
        if state.sendto != enabled {
            return Err(if enabled {
                "创建“发送到手机（CPUI 试用）”快捷方式后校验失败：探测不到本试用版的快捷方式"
                    .to_string()
            } else {
                "取消发送到快捷方式后校验失败：仍然探测到本试用版的快捷方式".to_string()
            });
        }
        Ok(state)
    }
}

// ---------------------------------------------------------------------------
// 纯函数：命令行、路径、注册表值解释
// ---------------------------------------------------------------------------

/// 按 Windows 命令行规则给单个参数加双引号：反斜杠仅在双引号前或结尾时加倍。
pub(super) fn quote_windows_argument(argument: &str) -> String {
    let mut quoted = String::with_capacity(argument.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for ch in argument.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                quoted.push('\\');
            }
            quoted.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                quoted.push('\\');
            }
            quoted.push(ch);
            backslashes = 0;
        }
    }
    for _ in 0..(backslashes * 2) {
        quoted.push('\\');
    }
    quoted.push('"');
    quoted
}

pub(super) fn validate_exe_path(exe: &Path) -> Result<(), String> {
    let units: Vec<u16> = exe.as_os_str().encode_wide().collect();
    if units.is_empty() {
        return Err("程序路径为空，无法设置系统集成".to_string());
    }
    if units.contains(&(b'"' as u16)) {
        return Err("程序路径包含非法字符（双引号），无法设置系统集成".to_string());
    }
    if units.contains(&0) {
        return Err("程序路径包含非法字符（空字符），无法设置系统集成".to_string());
    }
    Ok(())
}

/// 把 `REG_SZ` 的 UTF-16LE 字节解到第一个 NUL 为止；字节数为奇数时返回 `None`。
fn decode_reg_sz(bytes: &[u8]) -> Option<String> {
    if bytes.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units.len());
    Some(String::from_utf16_lossy(&units[..end]))
}

/// 自己的 Run 值必须是非空 `REG_SZ` 且包含 `--cpui-receiver-pilot`。
fn run_value_is_pilot(value_type: u32, bytes: &[u8]) -> bool {
    if value_type != REG_SZ {
        return false;
    }
    let Some(text) = decode_reg_sz(bytes) else {
        return false;
    };
    !text.trim().is_empty() && text.contains(PILOT_FLAG)
}

// ---------------------------------------------------------------------------
// HKCU Run（只操作自己的值）
// ---------------------------------------------------------------------------

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
}

fn wide_str(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_os(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

fn win32_error_text(code: u32) -> String {
    format!("Windows 错误码 {}（0x{:08X}）", code, code)
}

pub(super) fn appdata_dir() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    if appdata.is_empty() {
        None
    } else {
        Some(PathBuf::from(appdata))
    }
}

/// 只读查询自己的 Run 值；值不存在返回 `Ok(None)`，其他失败返回 Win32 错误码。
fn query_own_run_value() -> Result<Option<(u32, Vec<u8>)>, u32> {
    let subkey = wide_str(RUN_KEY_PATH);
    let mut raw_key: HKEY = ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut raw_key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    let key = RegKeyGuard(raw_key);
    let name = wide_str(RUN_VALUE_NAME);
    let mut value_type: u32 = 0;
    let mut size: u32 = 0;
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            name.as_ptr(),
            ptr::null(),
            &mut value_type,
            ptr::null_mut(),
            &mut size,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    let mut bytes = vec![0u8; size as usize];
    loop {
        let mut written = bytes.len() as u32;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                ptr::null(),
                &mut value_type,
                if bytes.is_empty() {
                    ptr::null_mut()
                } else {
                    bytes.as_mut_ptr()
                },
                &mut written,
            )
        };
        if status == ERROR_MORE_DATA {
            bytes.resize(written as usize, 0);
            continue;
        }
        if status != ERROR_SUCCESS {
            return Err(status);
        }
        bytes.truncate(written as usize);
        return Ok(Some((value_type, bytes)));
    }
}

fn autostart_present() -> bool {
    match query_own_run_value() {
        Ok(Some((value_type, bytes))) => run_value_is_pilot(value_type, &bytes),
        _ => false,
    }
}

/// 在 HKCU\...\Run（不存在则创建该键）中只写自己的 `REG_SZ` 值。
fn write_own_run_value(command: &str) -> Result<(), u32> {
    let subkey = wide_str(RUN_KEY_PATH);
    let name = wide_str(RUN_VALUE_NAME);
    let data: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
    if data.len() * 2 > u32::MAX as usize {
        return Err(534); // ERROR_ARITHMETIC_OVERFLOW
    }
    let byte_len = (data.len() * 2) as u32;
    let mut raw_key: HKEY = ptr::null_mut();
    let mut disposition: u32 = 0;
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            ptr::null(),
            &mut raw_key,
            &mut disposition,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    let key = RegKeyGuard(raw_key);
    let status = unsafe {
        RegSetValueExW(
            key.0,
            name.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr() as *const u8,
            byte_len,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    Ok(())
}

/// 只删除自己的 Run 值；键或值不存在都视为成功。绝不删除键本身。
fn delete_own_run_value() -> Result<(), u32> {
    let subkey = wide_str(RUN_KEY_PATH);
    let mut raw_key: HKEY = ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut raw_key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    let key = RegKeyGuard(raw_key);
    let name = wide_str(RUN_VALUE_NAME);
    let status = unsafe { RegDeleteValueW(key.0, name.as_ptr()) };
    match status {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        other => Err(other),
    }
}

// ---------------------------------------------------------------------------
// SendTo 快捷方式（原生 COM，手写最小 vtable）
// ---------------------------------------------------------------------------

const CLSID_SHELL_LINK: GUID = GUID {
    data1: 0x0002_1401,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_ISHELL_LINK_W: GUID = GUID {
    data1: 0x0002_14F9,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_IPERSIST_FILE: GUID = GUID {
    data1: 0x0000_010B,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

#[repr(C)]
#[allow(dead_code)]
struct IUnknownVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

/// `IShellLinkW` 的 vtable（Unicode 版本，方法顺序与 shobjidl_core.h 一致）。
#[repr(C)]
#[allow(dead_code)]
struct IShellLinkWVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_path: unsafe extern "system" fn(*mut c_void, *mut u16, i32, *mut c_void, u32) -> Hresult,
    get_id_list: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hresult,
    set_id_list: unsafe extern "system" fn(*mut c_void, *const c_void) -> Hresult,
    get_description: unsafe extern "system" fn(*mut c_void, *mut u16, i32) -> Hresult,
    set_description: unsafe extern "system" fn(*mut c_void, *const u16) -> Hresult,
    get_working_directory: unsafe extern "system" fn(*mut c_void, *mut u16, i32) -> Hresult,
    set_working_directory: unsafe extern "system" fn(*mut c_void, *const u16) -> Hresult,
    get_arguments: unsafe extern "system" fn(*mut c_void, *mut u16, i32) -> Hresult,
    set_arguments: unsafe extern "system" fn(*mut c_void, *const u16) -> Hresult,
    get_hotkey: unsafe extern "system" fn(*mut c_void, *mut u16) -> Hresult,
    set_hotkey: unsafe extern "system" fn(*mut c_void, u16) -> Hresult,
    get_show_cmd: unsafe extern "system" fn(*mut c_void, *mut i32) -> Hresult,
    set_show_cmd: unsafe extern "system" fn(*mut c_void, i32) -> Hresult,
    get_icon_location: unsafe extern "system" fn(*mut c_void, *mut u16, i32, *mut i32) -> Hresult,
    set_icon_location: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> Hresult,
    set_relative_path: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> Hresult,
    resolve: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> Hresult,
    set_path: unsafe extern "system" fn(*mut c_void, *const u16) -> Hresult,
}

/// `IPersistFile` 的 vtable（继承 `IPersist`，`Save` 位于第 7 个槽位）。
#[repr(C)]
#[allow(dead_code)]
struct IPersistFileVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_class_id: unsafe extern "system" fn(*mut c_void, *mut GUID) -> Hresult,
    is_dirty: unsafe extern "system" fn(*mut c_void) -> Hresult,
    load: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> Hresult,
    save: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> Hresult,
    save_completed: unsafe extern "system" fn(*mut c_void, *const u16) -> Hresult,
    get_cur_file: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> Hresult,
}

/// 拥有一个 COM 接口引用计数，离开作用域时调用 `Release`。
struct ComPtr {
    ptr: *mut c_void,
}

impl Drop for ComPtr {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                let vtbl = &**(self.ptr as *const *const IUnknownVtbl);
                (vtbl.release)(self.ptr);
            }
        }
    }
}

/// 记录本线程这次 `CoInitializeEx` 是否成功（含 `S_FALSE`），只有成功才配对
/// `CoUninitialize`；`RPC_E_CHANGED_MODE` 表示调用方已用其他套间模型初始化 COM，
/// 此时不增加也不减少 COM 初始化计数。
struct ComApartment {
    uninitialize: bool,
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.uninitialize {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn enter_com_apartment() -> Result<ComApartment, String> {
    let flags = (COINIT_APARTMENTTHREADED as u32) | (COINIT_DISABLE_OLE1DDE as u32);
    let hr = unsafe { CoInitializeEx(ptr::null(), flags) };
    if hr == S_OK || hr == S_FALSE {
        Ok(ComApartment { uninitialize: true })
    } else if hr == RPC_E_CHANGED_MODE {
        Ok(ComApartment {
            uninitialize: false,
        })
    } else {
        Err(format!("初始化 COM 失败（{}）", hresult_text(hr)))
    }
}

fn hresult_text(hr: Hresult) -> String {
    format!("COM 错误 0x{:08X}", hr as u32)
}

fn check_hr(action: &str, hr: Hresult) -> Result<(), String> {
    if hr >= 0 {
        Ok(())
    } else {
        Err(format!("{action}失败（{}）", hresult_text(hr)))
    }
}

fn shortcut_file_exists(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}

#[cfg(not(feature = "formal-release"))]
fn sendto_present() -> bool {
    match appdata_dir() {
        Some(appdata) => shortcut_file_exists(&sendto_shortcut_path(&appdata)),
        None => false,
    }
}

#[cfg(feature = "formal-release")]
fn sendto_present() -> bool {
    // The owned HKCU cascading-verb root is the enabled marker; it exists and
    // is hidden via LegacyDisable while no device is connected.
    if super::pilot_sendto_menu::menu_present() {
        return true;
    }
    // Upgrade migration: old static SendTo shortcuts or our previous dynamic
    // SendTo folder with its manifest also mean the user had enabled it.
    let Some(appdata) = appdata_dir() else {
        return false;
    };
    shortcut_file_exists(&production_sendto_path(&appdata))
        || shortcut_file_exists(&trial_sendto_path(&appdata))
        || sendto_menu_dir(&appdata)
            .join(SENDTO_MANIFEST_NAME)
            .is_file()
}

/// 写入（覆盖）快捷方式文件：目标 exe、参数、工作目录、图标 `exe,0`、描述。
pub(super) fn write_shortcut_file(
    lnk: &Path,
    exe: &Path,
    arguments: &str,
    description: &str,
) -> Result<(), String> {
    validate_exe_path(exe)?;
    let working_dir = exe
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let Some(parent) = lnk.parent() else {
        return Err("快捷方式路径缺少所在目录".to_string());
    };
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建“发送到”文件夹失败：{error}"))?;
    }
    let lnk_w = wide_os(lnk.as_os_str());
    let exe_w = wide_os(exe.as_os_str());
    let working_w = wide_os(working_dir.as_os_str());
    let arguments_w = wide_str(arguments);
    let description_w = wide_str(description);

    let _apartment = enter_com_apartment()?;
    unsafe {
        let mut link: *mut c_void = ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_SHELL_LINK,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_ISHELL_LINK_W,
            &mut link,
        );
        if hr < 0 || link.is_null() {
            return Err(format!("创建快捷方式 COM 对象失败（{}）", hresult_text(hr)));
        }
        let link = ComPtr { ptr: link };
        let link_vtbl = &**(link.ptr as *const *const IShellLinkWVtbl);
        check_hr(
            "设置快捷方式目标",
            (link_vtbl.set_path)(link.ptr, exe_w.as_ptr()),
        )?;
        check_hr(
            "设置快捷方式参数",
            (link_vtbl.set_arguments)(link.ptr, arguments_w.as_ptr()),
        )?;
        check_hr(
            "设置快捷方式工作目录",
            (link_vtbl.set_working_directory)(link.ptr, working_w.as_ptr()),
        )?;
        check_hr(
            "设置快捷方式描述",
            (link_vtbl.set_description)(link.ptr, description_w.as_ptr()),
        )?;
        check_hr(
            "设置快捷方式图标",
            (link_vtbl.set_icon_location)(link.ptr, exe_w.as_ptr(), 0),
        )?;
        let persist = {
            let mut persist: *mut c_void = ptr::null_mut();
            let hr = (link_vtbl.query_interface)(link.ptr, &IID_IPERSIST_FILE, &mut persist);
            check_hr("获取快捷方式保存接口", hr)?;
            if persist.is_null() {
                return Err("获取快捷方式保存接口失败：返回空指针".to_string());
            }
            ComPtr { ptr: persist }
        };
        let persist_vtbl = &**(persist.ptr as *const *const IPersistFileVtbl);
        check_hr(
            "保存快捷方式",
            (persist_vtbl.save)(persist.ptr, lnk_w.as_ptr(), 1),
        )?;
    }

    verify_shortcut_file(lnk)
}

/// 读取已有 .lnk 的目标与参数（只读）。正式版迁移只会删除目标确属本程序的旧入口。
pub(super) fn read_shortcut_details(lnk: &Path) -> Result<(String, String), String> {
    if !shortcut_file_exists(lnk) {
        return Err("快捷方式文件不存在".to_string());
    }
    let lnk_w = wide_os(lnk.as_os_str());
    let _apartment = enter_com_apartment()?;
    unsafe {
        let mut link: *mut c_void = ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_SHELL_LINK,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_ISHELL_LINK_W,
            &mut link,
        );
        if hr < 0 || link.is_null() {
            return Err(format!("创建快捷方式 COM 对象失败（{}）", hresult_text(hr)));
        }
        let link = ComPtr { ptr: link };
        let link_vtbl = &**(link.ptr as *const *const IShellLinkWVtbl);
        let persist = {
            let mut persist: *mut c_void = ptr::null_mut();
            let hr = (link_vtbl.query_interface)(link.ptr, &IID_IPERSIST_FILE, &mut persist);
            check_hr("获取快捷方式读取接口", hr)?;
            if persist.is_null() {
                return Err("获取快捷方式读取接口失败：返回空指针".to_string());
            }
            ComPtr { ptr: persist }
        };
        let persist_vtbl = &**(persist.ptr as *const *const IPersistFileVtbl);
        check_hr(
            "加载快捷方式",
            (persist_vtbl.load)(persist.ptr, lnk_w.as_ptr(), 0),
        )?;
        let mut path_buf = vec![0u16; 32_768];
        check_hr(
            "读取快捷方式目标",
            (link_vtbl.get_path)(
                link.ptr,
                path_buf.as_mut_ptr(),
                path_buf.len() as i32,
                ptr::null_mut(),
                0,
            ),
        )?;
        let mut args_buf = vec![0u16; 32_768];
        check_hr(
            "读取快捷方式参数",
            (link_vtbl.get_arguments)(link.ptr, args_buf.as_mut_ptr(), args_buf.len() as i32),
        )?;
        Ok((wide_buf_to_string(&path_buf), wide_buf_to_string(&args_buf)))
    }
}

fn wide_buf_to_string(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// 清理本程序旧版的静态 SendTo 入口（正式版与试用版各一个）。只删除目标
/// 可执行文件名以 `HybridFileXfer-Receiver` 开头且参数含 `--send` 的快捷方式；
/// 用户自己的同名快捷方式或其他程序的文件绝不会被删除。
#[cfg(feature = "formal-release")]
pub(super) fn cleanup_legacy_sendto(appdata: &Path) -> Result<(), String> {
    for path in [production_sendto_path(appdata), trial_sendto_path(appdata)] {
        if !shortcut_file_exists(&path) {
            continue;
        }
        let Ok((target, arguments)) = read_shortcut_details(&path) else {
            continue;
        };
        let exe_name = Path::new(&target)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if exe_name.starts_with("HybridFileXfer-Receiver") && arguments.contains("--send") {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "删除旧版发送到快捷方式 {} 失败：{error}",
                        path.display()
                    ));
                }
            }
        }
    }
    // Remove only files listed in the previous dynamic SendTo folder manifest
    // and the manifest itself. The folder is removed only when it is empty;
    // anything the user put there is preserved.
    let dir = sendto_menu_dir(appdata);
    if dir.is_dir() {
        let manifest = dir.join(SENDTO_MANIFEST_NAME);
        if let Ok(text) = std::fs::read_to_string(&manifest) {
            for line in text.lines() {
                let name = line.trim_end_matches('\r').trim();
                if !name.is_empty()
                    && name.ends_with(".lnk")
                    && !name.contains(['/', '\\'])
                    && name != "."
                    && name != ".."
                {
                    let target = dir.join(name);
                    if target.is_file() {
                        std::fs::remove_file(&target).map_err(|error| {
                            format!(
                                "删除旧版动态发送到菜单项 {} 失败：{error}",
                                target.display()
                            )
                        })?;
                    }
                }
            }
            let _ = std::fs::remove_file(&manifest);
        }
        let empty = std::fs::read_dir(&dir)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if empty {
            let _ = std::fs::remove_dir(&dir);
        }
    }
    Ok(())
}

fn verify_shortcut_file(lnk: &Path) -> Result<(), String> {
    match std::fs::metadata(lnk) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => Ok(()),
        Ok(meta) if meta.is_file() => Err("保存快捷方式后文件为空".to_string()),
        Ok(_) => Err("保存快捷方式后目标路径不是普通文件".to_string()),
        Err(error) => Err(format!("保存快捷方式后无法读取文件：{error}")),
    }
}

fn remove_shortcut_file(lnk: &Path) -> Result<(), String> {
    match std::fs::remove_file(lnk) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "删除“发送到手机（CPUI 试用）”快捷方式失败：{error}"
        )),
    }
}

/// 在给定 appdata 根下启用/停用自己的 SendTo 快捷方式；返回操作后文件是否存在。
/// 与真实环境解耦，测试时传入 `std::env::temp_dir()` 下的唯一目录。
fn apply_sendto(appdata: &Path, exe: &Path, enabled: bool) -> Result<bool, String> {
    let lnk = sendto_shortcut_path(appdata);
    if enabled {
        write_shortcut_file(&lnk, exe, sendto_arguments(), SENDTO_DESCRIPTION)?;
    } else {
        remove_shortcut_file(&lnk)?;
    }
    Ok(shortcut_file_exists(&lnk))
}

// ---------------------------------------------------------------------------
// 离线单测：纯函数 + 临时目录里的真实 .lnk 创建/读取/覆盖/删除。
// 自动化测试绝不调用 set_autostart / set_sendto，也不读写真实 HKCU Run、
// 真实 SendTo 或正式版快捷方式（probe 只读探测测试除外）。
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    use windows_sys::Win32::System::Registry::{REG_BINARY, REG_EXPAND_SZ};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!(
                "hfx-cpui-pilot-system-{}-{}-{}",
                std::process::id(),
                tag,
                unique
            );
            let path = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&path).expect("创建临时测试目录失败");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn encode_base64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
        for chunk in bytes.chunks(3) {
            let first = chunk[0] as u32;
            let second = chunk.get(1).copied().unwrap_or(0) as u32;
            let third = chunk.get(2).copied().unwrap_or(0) as u32;
            let combined = (first << 16) | (second << 8) | third;
            out.push(TABLE[((combined >> 18) & 63) as usize] as char);
            out.push(TABLE[((combined >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((combined >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(combined & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    fn decode_base64(text: &str) -> Vec<u8> {
        fn value(byte: u8) -> Option<u32> {
            match byte {
                b'A'..=b'Z' => Some((byte - b'A') as u32),
                b'a'..=b'z' => Some((byte - b'a' + 26) as u32),
                b'0'..=b'9' => Some((byte - b'0' + 52) as u32),
                b'+' => Some(62),
                b'/' => Some(63),
                _ => None,
            }
        }
        let bytes: Vec<u8> = text
            .bytes()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
        for chunk in bytes.chunks(4) {
            let mut combined = 0u32;
            let mut padding = 0u32;
            for (index, byte) in chunk.iter().enumerate() {
                let six_bits = if *byte == b'=' {
                    padding += 1;
                    0
                } else {
                    value(*byte).expect("无效的 Base64 输出")
                };
                combined |= six_bits << (18 - 6 * index);
            }
            out.push(((combined >> 16) & 0xFF) as u8);
            if padding < 2 {
                out.push(((combined >> 8) & 0xFF) as u8);
            }
            if padding < 1 {
                out.push((combined & 0xFF) as u8);
            }
        }
        out
    }

    fn encode_utf16le_base64(text: &str) -> String {
        let bytes: Vec<u8> = text
            .encode_utf16()
            .flat_map(|unit| unit.to_le_bytes())
            .collect();
        encode_base64(&bytes)
    }

    fn reg_sz_bytes(text: &str) -> Vec<u8> {
        text.encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(|unit| unit.to_le_bytes())
            .collect()
    }

    #[derive(Debug)]
    struct ShortcutFields {
        target_path: String,
        arguments: String,
        working_directory: String,
        description: String,
        icon_location: String,
    }

    /// 用隐藏的 PowerShell + WScript.Shell 独立读取 .lnk 属性（测试专用）。
    /// 各属性以 UTF-8 再 Base64 输出，避免控制台代码页影响中文校验。
    fn read_shortcut_via_wscript(lnk: &Path) -> ShortcutFields {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let escaped = lnk.to_string_lossy().replace('\'', "''");
        let script = [
            "$ErrorActionPreference = 'Stop'".to_string(),
            "function ConvertTo-HfxB64([string]$text) { if ($null -eq $text) { $text = '' }; [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($text)) }".to_string(),
            format!("$shortcut = (New-Object -ComObject WScript.Shell).CreateShortcut('{escaped}')"),
            "Write-Output ('TARGET=' + (ConvertTo-HfxB64 $shortcut.TargetPath))".to_string(),
            "Write-Output ('ARGS=' + (ConvertTo-HfxB64 $shortcut.Arguments))".to_string(),
            "Write-Output ('WORKDIR=' + (ConvertTo-HfxB64 $shortcut.WorkingDirectory))".to_string(),
            "Write-Output ('DESC=' + (ConvertTo-HfxB64 $shortcut.Description))".to_string(),
            "Write-Output ('ICON=' + (ConvertTo-HfxB64 $shortcut.IconLocation))".to_string(),
        ]
        .join("\n");
        let encoded = encode_utf16le_base64(&script);
        let output = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-EncodedCommand",
                &encoded,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("启动隐藏的 PowerShell 读取快捷方式失败");
        assert!(
            output.status.success(),
            "PowerShell 读取快捷方式失败：status={:?}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut fields: HashMap<String, String> = HashMap::new();
        for line in stdout.lines() {
            let line = line.trim().trim_start_matches('\u{feff}');
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let decoded = String::from_utf8(decode_base64(value.trim()))
                .expect("WScript 输出不是 UTF-8 Base64");
            fields.insert(key.trim().to_string(), decoded);
        }
        ShortcutFields {
            target_path: fields
                .get("TARGET")
                .cloned()
                .expect("WScript 输出缺少 TARGET"),
            arguments: fields.get("ARGS").cloned().expect("WScript 输出缺少 ARGS"),
            working_directory: fields
                .get("WORKDIR")
                .cloned()
                .expect("WScript 输出缺少 WORKDIR"),
            description: fields.get("DESC").cloned().expect("WScript 输出缺少 DESC"),
            icon_location: fields.get("ICON").cloned().expect("WScript 输出缺少 ICON"),
        }
    }

    #[test]
    fn trial_names_are_distinct_from_production_names() {
        assert_eq!(RUN_VALUE_NAME, "HybridFileXfer-CPUI-Pilot");
        assert_eq!(SENDTO_SHORTCUT_NAME, "发送到手机（CPUI 试用）.lnk");
        assert_ne!(RUN_VALUE_NAME, "HybridFileXfer-Receiver");
        assert_ne!(SENDTO_SHORTCUT_NAME, PRODUCTION_SENDTO_NAME);
        assert!(RUN_VALUE_NAME.contains("CPUI"));
        assert!(SENDTO_SHORTCUT_NAME.contains("CPUI 试用"));
        assert!(SENDTO_SHORTCUT_NAME.ends_with(".lnk"));
        assert_eq!(
            IntegrationState::default(),
            IntegrationState {
                autostart: false,
                sendto: false,
            }
        );
    }

    #[test]
    fn autostart_command_quotes_exe_and_uses_trial_flags() {
        let exe =
            Path::new(r"C:\Program Files\Hybrid FileXfer\HybridFileXfer-Receiver-cpui-pilot.exe");
        assert_eq!(
            autostart_command(exe),
            r#""C:\Program Files\Hybrid FileXfer\HybridFileXfer-Receiver-cpui-pilot.exe" --cpui-receiver-pilot --autostart"#
        );
        let chinese = Path::new(r"C:\Tools\多轨 快传\receiver.exe");
        assert_eq!(
            autostart_command(chinese),
            "\"C:\\Tools\\多轨 快传\\receiver.exe\" --cpui-receiver-pilot --autostart"
        );
        let command = autostart_command(exe);
        assert!(command.starts_with('"'));
        assert!(command.ends_with("--cpui-receiver-pilot --autostart"));
        assert!(!command.contains("--send"));
    }

    #[test]
    fn quote_windows_argument_handles_backslashes_and_quotes() {
        assert_eq!(quote_windows_argument("plain"), "\"plain\"");
        assert_eq!(
            quote_windows_argument(r"C:\dir with space\"),
            r#""C:\dir with space\\""#
        );
        assert_eq!(quote_windows_argument(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_windows_argument(""), "\"\"");
    }

    #[test]
    fn sendto_arguments_select_trial_send_mode() {
        assert_eq!(sendto_arguments(), "--cpui-receiver-pilot --send");
        assert!(sendto_arguments().starts_with(PILOT_FLAG));
        assert_ne!(sendto_arguments(), "--autostart");
        assert_eq!(sendto_arguments().split_whitespace().count(), 2);
    }

    #[test]
    fn sendto_shortcut_path_is_under_own_appdata_sendto_name() {
        let appdata = Path::new(r"C:\Users\测试 用户\AppData\Roaming");
        let path = sendto_shortcut_path(appdata);
        assert_eq!(
            path,
            appdata
                .join("Microsoft")
                .join("Windows")
                .join("SendTo")
                .join(SENDTO_SHORTCUT_NAME)
        );
        assert_eq!(
            path.file_name(),
            Some(OsStr::new("发送到手机（CPUI 试用）.lnk"))
        );
        assert_eq!(
            path.parent().and_then(Path::file_name),
            Some(OsStr::new("SendTo"))
        );
        assert!(path.starts_with(appdata));
        assert_ne!(path.file_name(), Some(OsStr::new(PRODUCTION_SENDTO_NAME)));
        let other = sendto_shortcut_path(Path::new(r"D:\Other AppData"));
        assert_ne!(path, other);
        assert!(other.starts_with(r"D:\Other AppData"));
    }

    #[test]
    fn run_value_detection_requires_non_empty_reg_sz_with_pilot_flag() {
        let good = r#""C:\Apps\Receiver.exe" --cpui-receiver-pilot --autostart"#;
        assert!(run_value_is_pilot(REG_SZ, &reg_sz_bytes(good)));
        assert!(run_value_is_pilot(
            REG_SZ,
            &reg_sz_bytes("--cpui-receiver-pilot")
        ));
        assert!(run_value_is_pilot(
            REG_SZ,
            &reg_sz_bytes("  --cpui-receiver-pilot  ")
        ));
        assert!(!run_value_is_pilot(REG_SZ, &reg_sz_bytes("")));
        assert!(!run_value_is_pilot(REG_SZ, &reg_sz_bytes("   ")));
        assert!(!run_value_is_pilot(REG_SZ, &[0, 0]));
        assert!(!run_value_is_pilot(REG_SZ, &[]));
        assert!(!run_value_is_pilot(REG_EXPAND_SZ, &reg_sz_bytes(good)));
        assert!(!run_value_is_pilot(REG_BINARY, &reg_sz_bytes(good)));
        assert!(!run_value_is_pilot(
            REG_SZ,
            &reg_sz_bytes(r#""C:\Apps\Receiver.exe" --autostart"#)
        ));
        assert!(!run_value_is_pilot(REG_SZ, &[1, 0, 2]));
        assert!(!run_value_is_pilot(REG_SZ, &[0]));
        let mut leading_nul = vec![0u8, 0u8];
        leading_nul.extend(reg_sz_bytes("--cpui-receiver-pilot"));
        assert!(!run_value_is_pilot(REG_SZ, &leading_nul));
        let mut with_garbage = reg_sz_bytes("--cpui-receiver-pilot");
        with_garbage.extend(reg_sz_bytes(" trailing"));
        assert!(run_value_is_pilot(REG_SZ, &with_garbage));
        assert_eq!(
            decode_reg_sz(&reg_sz_bytes("多轨快传")),
            Some("多轨快传".to_string())
        );
    }

    #[test]
    fn invalid_exe_paths_are_rejected_before_touching_the_system() {
        assert!(validate_exe_path(Path::new("")).is_err());
        assert!(validate_exe_path(Path::new("C:\\bad\"quote\\app.exe")).is_err());
        assert!(validate_exe_path(Path::new("C:\\bad\0nul\\app.exe")).is_err());
        assert!(validate_exe_path(Path::new(r"C:\Tools\receiver.exe")).is_ok());

        // 空 exe 路径在创建目录/写 COM 之前就被拒绝，不产生任何文件。
        let temp = TempDir::new("invalid-exe");
        let error = apply_sendto(temp.path(), Path::new(""), true).unwrap_err();
        assert!(error.contains("程序路径"), "错误应为可显示中文：{error}");
        assert!(!sendto_shortcut_path(temp.path()).exists());
        assert!(!temp.path().join("Microsoft").exists());
    }

    #[test]
    fn sendto_shortcut_roundtrip_in_temp_appdata_is_readable_by_wscript() {
        let temp = TempDir::new("roundtrip");
        let exe_dir = temp.path().join("程序 目录（含空格）");
        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");
        let lnk = sendto_shortcut_path(temp.path());

        // 文件不存在时停用也算成功，且不会创建任何东西。
        assert!(!apply_sendto(temp.path(), &exe, false).unwrap());
        assert!(!lnk.exists());

        // 启用：在临时 appdata 下创建自己的 .lnk。
        assert!(apply_sendto(temp.path(), &exe, true).unwrap());
        assert_eq!(
            lnk,
            temp.path()
                .join("Microsoft")
                .join("Windows")
                .join("SendTo")
                .join("发送到手机（CPUI 试用）.lnk")
        );
        assert!(lnk.is_file());
        let bytes = std::fs::read(&lnk).unwrap();
        assert!(
            bytes.len() > 0x4C,
            "快捷方式应有完整 Shell Link 文件头，实际 {} 字节",
            bytes.len()
        );
        assert_eq!(&bytes[..4], &[0x4C, 0x00, 0x00, 0x00]);
        assert_eq!(
            std::fs::read_dir(lnk.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .count(),
            1,
            "SendTo 目录里只应创建本试用版的一个快捷方式"
        );

        let fields = read_shortcut_via_wscript(&lnk);
        assert_eq!(fields.target_path, exe.to_string_lossy().into_owned());
        assert_eq!(fields.arguments, "--cpui-receiver-pilot --send");
        assert_eq!(
            fields.working_directory,
            exe_dir.to_string_lossy().into_owned()
        );
        assert_eq!(fields.description, "发送到手机（CPUI 试用）");
        assert_eq!(fields.icon_location, format!("{},0", exe.to_string_lossy()));

        // 覆盖：同一路径换成另一个目标（含空格与中文）后仍由 WScript 读到新值。
        let exe_dir2 = temp.path().join("第二个 目录");
        let exe2 = exe_dir2.join("新版 Receiver.exe");
        assert!(apply_sendto(temp.path(), &exe2, true).unwrap());
        let fields2 = read_shortcut_via_wscript(&lnk);
        assert_eq!(fields2.target_path, exe2.to_string_lossy().into_owned());
        assert_eq!(fields2.arguments, "--cpui-receiver-pilot --send");
        assert_eq!(
            fields2.working_directory,
            exe_dir2.to_string_lossy().into_owned()
        );
        assert_eq!(fields2.description, "发送到手机（CPUI 试用）");
        assert_eq!(
            fields2.icon_location,
            format!("{},0", exe2.to_string_lossy())
        );

        // 删除：只删自己的 .lnk；再次停用（已不存在）同样成功。
        assert!(!apply_sendto(temp.path(), &exe2, false).unwrap());
        assert!(!lnk.exists());
        assert!(lnk.parent().unwrap().is_dir());
        assert!(!apply_sendto(temp.path(), &exe2, false).unwrap());
        assert!(!lnk.exists());
    }

    #[test]
    fn sendto_play_never_touches_production_shortcut_in_same_temp_sendto() {
        let temp = TempDir::new("isolation");
        let lnk = sendto_shortcut_path(temp.path());
        let sendto_dir = lnk.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&sendto_dir).unwrap();
        let production = sendto_dir.join(PRODUCTION_SENDTO_NAME);
        let production_bytes: &[u8] =
            b"production shortcut sentinel - must never be overwritten or deleted";
        std::fs::write(&production, production_bytes).unwrap();
        let exe = temp.path().join("bin").join("pilot.exe");

        assert!(apply_sendto(temp.path(), &exe, true).unwrap());
        assert_eq!(
            std::fs::read(&production).unwrap().as_slice(),
            production_bytes
        );
        assert!(lnk.is_file());
        assert_ne!(lnk.file_name(), production.file_name());

        assert!(!apply_sendto(temp.path(), &exe, false).unwrap());
        assert!(!lnk.exists());
        assert_eq!(
            std::fs::read(&production).unwrap().as_slice(),
            production_bytes
        );
    }

    #[test]
    fn probe_is_read_only_repeatable_without_environment_assumptions() {
        // 只读探测真实环境，不假设当前是否已启用，也不做任何写入。
        let before = probe();
        let after = probe();
        assert_eq!(before, after);
    }
}
