//! Formal-release custom cascading Explorer context menu.
//!
//! Windows 11's SendTo menu is folder-based and no longer expands SendTo
//! subfolders as cascading menus. The formal release therefore registers its
//! own classic cascading verb under `HKCU\Software\Classes` for
//! `AllFilesystemObjects` (files, folders and drives). The root verb
//! `多轨快传` contains one child verb per currently Connected lifecycle
//! session; each child command launches `exe --send-to <exact key> "%1"`.
//!
//! The root key is always present while the feature is enabled (and is the
//! enabled marker probed by settings). With no connected devices its
//! `LegacyDisable` value hides the root so no stale or empty menu is shown.
//! Only this module's own HKCU key tree is ever created or deleted.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use hfx_receiver::adb::Adb;
use hfx_receiver::discovery::{Discovery, DISCOVERY_PORT};
use hfx_receiver::engine::EngineState;
use hfx_receiver::log;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
};

use super::lifecycle::LifecycleSnapshot;
use super::pilot_system::{quote_windows_argument, validate_exe_path};

const MAX_NAME_CHARS: usize = 60;
/// Owned per-user verb key. The class name is spelled the same for every
/// file, folder and drive so a mixed selection also gets the menu.
const MENU_REG_PATH: &str = r"Software\Classes\AllFilesystemObjects\shell\多轨快传";
const MENU_LABEL: &str = "多轨快传";
/// Experimental/legacy locations from earlier builds; removed on sync/clear.
const LEGACY_REG_PATHS: [&str; 2] = [
    r"Software\Classes\*\shell\多轨快传",
    r"Software\Classes\Directory\shell\多轨快传",
];

/// One connected device as shown in the cascading menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MenuDevice {
    /// Exact lifecycle session key passed to `--send-to`.
    pub(super) key: String,
    /// Human name shown as the child verb label.
    pub(super) name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MenuEntry {
    /// Stable child key name under the root verb's `shell` subkey (`d0`, ...).
    pub(super) child_key: String,
    /// Visible child menu label (unique, sanitized).
    pub(super) label: String,
    /// Command template passed to the shell; `%1` is expanded by Explorer.
    pub(super) command: String,
}

/// Turn a device name into a safe, readable menu label.
pub(super) fn sanitize_menu_name(raw: &str) -> String {
    let mut cleaned = String::new();
    for ch in raw.trim().chars() {
        let invalid =
            ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*');
        if invalid {
            if !cleaned.ends_with(' ') {
                cleaned.push(' ');
            }
        } else {
            cleaned.push(ch);
        }
    }
    let mut text: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    text = text.trim_matches(|ch| ch == ' ' || ch == '.').to_string();
    let mut chars: Vec<char> = text.chars().collect();
    if chars.len() > MAX_NAME_CHARS {
        chars.truncate(MAX_NAME_CHARS);
        text = chars.into_iter().collect::<String>();
        text = text
            .trim_end_matches(|ch| ch == ' ' || ch == '.')
            .to_string();
    }
    if text.is_empty() {
        text = "已连接设备".to_string();
    }
    text
}

/// Build one child entry per connected device. Duplicate/blank names get a
/// deterministic ` (2)`, ` (3)` suffix. Zero devices yields no children (the
/// registry root is then hidden via `LegacyDisable`).
pub(super) fn build_menu_entries(exe: &Path, devices: &[MenuDevice]) -> Vec<MenuEntry> {
    let quoted_exe = quote_windows_argument(&exe.to_string_lossy());
    let mut used: HashSet<String> = HashSet::new();
    let mut entries = Vec::with_capacity(devices.len());
    for (index, device) in devices.iter().enumerate() {
        let base = sanitize_menu_name(&device.name);
        let mut label = base.clone();
        let mut count = 2usize;
        while !used.insert(label.to_lowercase()) {
            label = format!("{base} ({count})");
            count += 1;
        }
        entries.push(MenuEntry {
            child_key: format!("d{index}"),
            label,
            command: format!(
                "{} --send-to {} \"%1\"",
                quoted_exe,
                quote_windows_argument(&device.key)
            ),
        });
    }
    entries
}

// ---------------------------------------------------------------------------
// Minimal HKCU registry helpers (this module's own key tree only)
// ---------------------------------------------------------------------------

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

struct RegKey(HKEY);

impl Drop for RegKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
}

fn create_key(path: &str) -> Result<RegKey, u32> {
    let subkey = wide(path);
    let mut raw: HKEY = ptr::null_mut();
    let mut disposition: u32 = 0;
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_QUERY_VALUE,
            ptr::null(),
            &mut raw,
            &mut disposition,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(RegKey(raw))
    } else {
        Err(status)
    }
}

fn open_key(path: &str) -> Result<RegKey, u32> {
    let subkey = wide(path);
    let mut raw: HKEY = ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut raw,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(RegKey(raw))
    } else {
        Err(status)
    }
}

fn set_sz(key: HKEY, name: &str, value: &str) -> Result<(), u32> {
    let name_w = wide(name);
    let value_w = wide(value);
    let bytes = value_w.len() * std::mem::size_of::<u16>();
    let status = unsafe {
        RegSetValueExW(
            key,
            name_w.as_ptr(),
            0,
            REG_SZ,
            value_w.as_ptr() as *const u8,
            bytes as u32,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(status)
    }
}

fn delete_value(key: HKEY, name: &str) -> Result<(), u32> {
    let name_w = wide(name);
    let status = unsafe { RegDeleteValueW(key, name_w.as_ptr()) };
    match status {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        other => Err(other),
    }
}

fn delete_tree_path(path: &str) -> Result<(), u32> {
    let path_w = wide(path);
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path_w.as_ptr()) };
    match status {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        other => Err(other),
    }
}

fn reg_error_text(code: u32) -> String {
    format!("Windows 错误码 {}（0x{:08X}）", code, code)
}

/// True when the feature is enabled: the owned root verb key exists. With no
/// connected devices the same root is merely hidden via `LegacyDisable`.
pub(super) fn menu_present() -> bool {
    match open_key(MENU_REG_PATH) {
        Ok(_) => true,
        Err(code) if code == ERROR_FILE_NOT_FOUND => false,
        Err(_) => false,
    }
}

fn create_path(path: &str) -> Result<(), u32> {
    let mut current = String::new();
    for part in path.split('\\') {
        if !current.is_empty() {
            current.push('\\');
        }
        current.push_str(part);
        let key = create_key(&current)?;
        drop(key);
    }
    Ok(())
}

/// Create/update the custom cascading right-click menu. Only this module's
/// own HKCU key tree is modified. `devices` empty keeps the root key as the
/// enabled marker and hides it with `LegacyDisable`; any non-empty list
/// replaces all child verbs with exactly one per connected device.
pub(super) fn sync_menu(exe: &Path, devices: &[MenuDevice]) -> Result<(), String> {
    validate_exe_path(exe)?;
    for legacy in LEGACY_REG_PATHS {
        if let Err(code) = delete_tree_path(legacy) {
            return Err(format!("清理旧右键菜单键失败：{}", reg_error_text(code)));
        }
    }
    create_path(MENU_REG_PATH)
        .map_err(|code| format!("创建多轨快传右键菜单注册表项失败：{}", reg_error_text(code)))?;
    let root = create_key(MENU_REG_PATH)
        .map_err(|code| format!("打开多轨快传右键菜单注册表项失败：{}", reg_error_text(code)))?;
    let icon = format!("{},0", exe.to_string_lossy());
    for (name, value) in [
        ("MUIVerb", MENU_LABEL),
        ("SubCommands", ""),
        ("MultiSelectModel", "Player"),
        ("Icon", icon.as_str()),
    ] {
        set_sz(root.0, name, value)
            .map_err(|code| format!("写入右键菜单项 {name} 失败：{}", reg_error_text(code)))?;
    }
    let shell_path = format!("{MENU_REG_PATH}\\shell");
    delete_tree_path(&shell_path)
        .map_err(|code| format!("清理旧设备菜单失败：{}", reg_error_text(code)))?;
    let entries = build_menu_entries(exe, devices);
    if entries.is_empty() {
        set_sz(root.0, "LegacyDisable", "")
            .map_err(|code| format!("隐藏空设备菜单失败：{}", reg_error_text(code)))?;
        return Ok(());
    }
    delete_value(root.0, "LegacyDisable")
        .map_err(|code| format!("恢复设备菜单显示失败：{}", reg_error_text(code)))?;
    create_key(&shell_path)
        .map_err(|code| format!("创建设备菜单失败：{}", reg_error_text(code)))?;
    for entry in &entries {
        let item_path = format!("{shell_path}\\{}", entry.child_key);
        let item = create_key(&item_path)
            .map_err(|code| format!("创建设备菜单项失败：{}", reg_error_text(code)))?;
        set_sz(item.0, "MUIVerb", &entry.label)
            .map_err(|code| format!("写入设备菜单名称失败：{}", reg_error_text(code)))?;
        set_sz(item.0, "MultiSelectModel", "Player")
            .map_err(|code| format!("写入设备菜单参数失败：{}", reg_error_text(code)))?;
        let command_path = format!("{item_path}\\command");
        let command = create_key(&command_path)
            .map_err(|code| format!("创建设备菜单命令失败：{}", reg_error_text(code)))?;
        set_sz(command.0, "", &entry.command)
            .map_err(|code| format!("写入设备菜单命令失败：{}", reg_error_text(code)))?;
    }
    Ok(())
}

/// Remove the entire owned custom-menu key tree (used when the user turns the
/// integration off). Missing keys count as success.
pub(super) fn clear_menu() -> Result<(), String> {
    for path in std::iter::once(MENU_REG_PATH).chain(LEGACY_REG_PATHS) {
        delete_tree_path(path)
            .map_err(|code| format!("移除多轨快传右键菜单失败：{}", reg_error_text(code)))?;
    }
    Ok(())
}

/// Fallback label while an ADB name is unresolved or unavailable.
fn fallback_device_label(key: &str) -> String {
    if let Some(rest) = key.strip_prefix("adb-") {
        let id = rest.split('-').next().unwrap_or(rest);
        let short: String = id.chars().take(8).collect();
        if !short.is_empty() {
            return short;
        }
    }
    key.to_string()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MenuSignature {
    enabled: bool,
    exe: PathBuf,
    devices: Vec<MenuDevice>,
}

/// Host-side state for the custom cascading menu. Device names for ADB
/// sessions are resolved on short-lived background threads and cached until
/// that session disappears; the UI thread only writes the tiny HKCU key tree
/// when the connected-device set or a resolved name actually changes.
pub(super) struct SendToMenuHost {
    last_signature: Option<MenuSignature>,
    adb_names: HashMap<String, Option<String>>,
    adb_inflight: HashSet<String>,
    adb_tx: Sender<(String, Option<String>)>,
    adb_rx: Receiver<(String, Option<String>)>,
    last_error: Option<String>,
    last_attempt: Option<Instant>,
}

impl SendToMenuHost {
    pub(super) fn new() -> Self {
        let (adb_tx, adb_rx) = mpsc::channel();
        Self {
            last_signature: None,
            adb_names: HashMap::new(),
            adb_inflight: HashSet::new(),
            adb_tx,
            adb_rx,
            last_error: None,
            last_attempt: None,
        }
    }

    fn note_error(&mut self, message: &str) {
        if self.last_error.as_deref() != Some(message) {
            log::warn(&format!("CPUI 右键菜单：{message}"));
            self.last_error = Some(message.to_string());
        }
    }

    /// Reconcile the registry menu with the current lifecycle snapshot. Safe
    /// to call every frame; work happens only when something changed.
    pub(super) fn sync(
        &mut self,
        enabled: bool,
        snapshot: &LifecycleSnapshot,
        adb_search_dir: &Path,
        adb_configured: Option<&Path>,
    ) {
        let connected: Vec<&String> = snapshot
            .sessions
            .iter()
            .filter(|(_, state)| matches!(state, EngineState::Connected(_)))
            .map(|(key, _)| key)
            .collect();

        if !enabled {
            let sig = MenuSignature {
                enabled: false,
                exe: PathBuf::new(),
                devices: Vec::new(),
            };
            if self.last_signature.as_ref() == Some(&sig) {
                return;
            }
            match clear_menu() {
                Ok(()) => {
                    self.last_signature = Some(sig);
                    self.last_error = None;
                }
                Err(error) => self.note_error(&error),
            }
            return;
        }

        let adb_keys: HashSet<String> = connected
            .iter()
            .filter(|key| key.parse::<SocketAddr>().is_err())
            .map(|key| (*key).clone())
            .collect();
        self.adb_names.retain(|key, _| adb_keys.contains(key));
        self.adb_inflight.retain(|key| adb_keys.contains(key));
        for key in &adb_keys {
            if self.adb_names.contains_key(key) || self.adb_inflight.contains(key) {
                continue;
            }
            let Some(adb) = Adb::detect(adb_search_dir, adb_configured) else {
                self.adb_names.insert(key.clone(), None);
                continue;
            };
            let tx = self.adb_tx.clone();
            let serial = key.clone();
            self.adb_inflight.insert(key.clone());
            let spawned = std::thread::Builder::new()
                .name("hfx-sendto-device-name".to_string())
                .spawn(move || {
                    let name = adb.device_name(&serial);
                    let _ = tx.send((serial, name));
                });
            if spawned.is_err() {
                self.adb_inflight.remove(key);
                self.adb_names.insert(key.clone(), None);
            }
        }
        while let Ok((key, name)) = self.adb_rx.try_recv() {
            self.adb_inflight.remove(&key);
            if adb_keys.contains(&key) {
                self.adb_names.insert(key, name);
            }
        }

        let has_lan = connected
            .iter()
            .any(|key| key.parse::<SocketAddr>().is_ok());
        let discovery = has_lan.then(|| Discovery::shared(DISCOVERY_PORT));
        let mut devices = Vec::new();
        for key in connected {
            if let Ok(addr) = key.parse::<SocketAddr>() {
                let name = discovery
                    .as_ref()
                    .and_then(|discovery| discovery.name_for(addr.ip(), addr.port()))
                    .unwrap_or_else(|| addr.ip().to_string());
                devices.push(MenuDevice {
                    key: key.clone(),
                    name,
                });
            } else {
                match self.adb_names.get(key) {
                    Some(Some(name)) if !name.trim().is_empty() => {
                        devices.push(MenuDevice {
                            key: key.clone(),
                            name: name.clone(),
                        });
                    }
                    Some(None) => devices.push(MenuDevice {
                        key: key.clone(),
                        name: fallback_device_label(key),
                    }),
                    // Name resolution is still running: wait for it instead of
                    // flashing a long mdns service name in the menu.
                    _ => {}
                }
            }
        }

        let exe = std::env::current_exe().unwrap_or_default();
        let sig = MenuSignature {
            enabled: true,
            exe: exe.clone(),
            devices: devices.clone(),
        };
        if self.last_signature.as_ref() == Some(&sig) {
            return;
        }
        if self.last_error.is_some()
            && self
                .last_attempt
                .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
        {
            return;
        }
        self.last_attempt = Some(Instant::now());
        let result = sync_menu(&exe, &devices).and_then(|_| {
            #[cfg(feature = "formal-release")]
            {
                let appdata = super::pilot_system::appdata_dir().ok_or_else(|| {
                    "找不到 %APPDATA% 环境变量，无法清理旧版发送到入口".to_string()
                })?;
                super::pilot_system::cleanup_legacy_sendto(&appdata)
            }
            #[cfg(not(feature = "formal-release"))]
            {
                Ok(())
            }
        });
        match result {
            Ok(()) => {
                self.last_signature = Some(sig);
                self.last_error = None;
                let names: Vec<String> = devices
                    .iter()
                    .map(|device| sanitize_menu_name(&device.name))
                    .collect();
                if names.is_empty() {
                    log::info("CPUI 右键菜单：当前未发现已连接的设备，已隐藏设备子菜单");
                } else {
                    log::info(&format!(
                        "CPUI 右键菜单：设备子菜单已更新（{}）",
                        names.join("、")
                    ));
                }
            }
            Err(error) => self.note_error(&error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(key: &str, name: &str) -> MenuDevice {
        MenuDevice {
            key: key.to_string(),
            name: name.to_string(),
        }
    }

    #[test]
    fn sanitize_menu_name_makes_safe_unique_labels() {
        assert_eq!(sanitize_menu_name("Redmi K70 Ultra"), "Redmi K70 Ultra");
        assert_eq!(
            sanitize_menu_name("  Xiao/Mi: Pad? 7 Pro.  "),
            "Xiao Mi Pad 7 Pro"
        );
        assert_eq!(sanitize_menu_name("A\\B\"C<D>E|F*G\0H"), "A B C D E F G H");
        assert_eq!(sanitize_menu_name("   ...   "), "已连接设备");
        let long = "设备".repeat(50);
        assert_eq!(sanitize_menu_name(&long).chars().count(), MAX_NAME_CHARS);
    }

    #[test]
    fn menu_entries_use_device_names_exact_keys_and_shell_expansion_placeholder() {
        let exe = Path::new(r"C:\Program Files\多轨 快传\HybridFileXfer-Receiver.exe");
        let entries = build_menu_entries(
            exe,
            &[
                device(
                    "adb-HUHES8F6TO5X69H6-B3IqnS._adb-tls-connect._tcp",
                    "Redmi K70 Ultra",
                ),
                device("192.168.3.123:5740", "Redmi K70 Ultra"),
                device("a6eb08a5", "Xiaomi/Pad: 7 Pro"),
            ],
        );
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].child_key, "d0");
        assert_eq!(entries[1].child_key, "d1");
        assert_eq!(entries[2].child_key, "d2");
        assert_eq!(entries[0].label, "Redmi K70 Ultra");
        assert_eq!(entries[1].label, "Redmi K70 Ultra (2)");
        assert_eq!(entries[2].label, "Xiaomi Pad 7 Pro");
        assert_eq!(
            entries[0].command,
            r#""C:\Program Files\多轨 快传\HybridFileXfer-Receiver.exe" --send-to "adb-HUHES8F6TO5X69H6-B3IqnS._adb-tls-connect._tcp" "%1""#
        );
        assert_eq!(
            entries[1].command,
            r#""C:\Program Files\多轨 快传\HybridFileXfer-Receiver.exe" --send-to "192.168.3.123:5740" "%1""#
        );
        assert!(entries[0].command.ends_with("\"%1\""));
        assert!(entries
            .iter()
            .all(|entry| entry.command.contains("--send-to")));
        // No devices -> no child verbs; the registry root is hidden separately.
        assert!(build_menu_entries(exe, &[]).is_empty());
    }

    #[test]
    fn fallback_adb_label_shortens_mdns_service_but_keeps_usb_serial() {
        assert_eq!(
            fallback_device_label("adb-HUHES8F6TO5X69H6-B3IqnS._adb-tls-connect._tcp"),
            "HUHES8F6"
        );
        assert_eq!(fallback_device_label("a6eb08a5"), "a6eb08a5");
    }

    #[test]
    fn registry_path_is_owned_per_user_cascading_verb_only() {
        assert_eq!(
            MENU_REG_PATH,
            r"Software\Classes\AllFilesystemObjects\shell\多轨快传"
        );
        assert_eq!(MENU_LABEL, "多轨快传");
        for legacy in LEGACY_REG_PATHS {
            assert!(legacy.ends_with("\\shell\\多轨快传"));
        }
        // Pure path check only: this test never reads or writes the real registry.
        assert!(MENU_REG_PATH.contains("AllFilesystemObjects"));
    }
}
