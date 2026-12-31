//! Open the local source location of one CPUI send-history record.
//!
//! Source paths come only from the real send round plan captured by the
//! CPUI-only progress observer. This module never sends or mutates any file:
//! it validates the recorded absolute path, then asks Windows Explorer to open
//! the folder itself or reveal the file in its containing folder.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RevealTarget {
    Directory(PathBuf),
    File(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LocationError {
    pub summary: &'static str,
    pub details: Vec<String>,
}

fn no_recorded_path() -> LocationError {
    LocationError {
        summary: "无法打开文件位置",
        details: vec![
            "这条发送记录没有可用的源文件路径（发送请求尚未读取源文件清单就结束了）。".to_owned(),
        ],
    }
}

/// Pick the first existing source root recorded for the round. A directory
/// source opens that directory; a file source is selected in its parent folder.
pub(super) fn resolve_target(paths: &[String]) -> Result<RevealTarget, LocationError> {
    let candidates: Vec<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|raw| !raw.trim().is_empty())
        .collect();
    if candidates.is_empty() {
        return Err(no_recorded_path());
    }
    let mut absolute = Vec::new();
    for raw in &candidates {
        let path = Path::new(raw);
        if !path.is_absolute() {
            continue;
        }
        absolute.push(*raw);
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_dir() => {
                return Ok(RevealTarget::Directory(path.to_path_buf()));
            }
            Ok(meta) if meta.is_file() => {
                return Ok(RevealTarget::File(path.to_path_buf()));
            }
            _ => {}
        }
    }
    if absolute.is_empty() {
        return Err(LocationError {
            summary: "无法打开文件位置",
            details: vec![format!(
                "发送记录中的源路径不是有效的本机绝对路径：{}",
                candidates.join("；")
            )],
        });
    }
    let mut details = Vec::with_capacity(absolute.len() + 1);
    for raw in absolute {
        details.push(format!("记录的源路径: {raw}"));
    }
    details.push("源文件可能已被移动、重命名或删除。".to_owned());
    Err(LocationError {
        summary: "找不到发送的源文件",
        details,
    })
}

/// Ask Explorer to reveal the validated source. Returns a short neutral error
/// only when launching Explorer itself fails.
#[cfg(windows)]
pub(super) fn reveal(target: &RevealTarget) -> Result<(), &'static str> {
    match target {
        RevealTarget::Directory(directory) => open_directory(directory),
        RevealTarget::File(file) => {
            use std::os::windows::process::CommandExt;
            let mut command = std::process::Command::new("explorer.exe");
            // Windows filenames cannot contain a double quote. Pass the exact
            // path as raw Explorer syntax so /select receives one quoted argument
            // even when the path contains spaces, commas or non-ASCII text.
            let text = file.to_string_lossy();
            if text.contains('"') {
                return Err("源文件路径包含无法用于资源管理器的字符");
            }
            command.raw_arg(format!("/select,\"{text}\""));
            command
                .spawn()
                .map(|_| ())
                .map_err(|_| "无法启动文件资源管理器")
        }
    }
}

#[cfg(windows)]
fn open_directory(path: &Path) -> Result<(), &'static str> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let verb: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
    let directory: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            directory.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize > 32 {
        Ok(())
    } else {
        Err("无法打开文件夹")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "hfx-cpui-location-{}-{tag}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn resolves_existing_file_after_missing_and_relative_entries() {
        let root = temp_root("file");
        let file = root.join("sent report.txt");
        fs::write(&file, b"synthetic").unwrap();
        let paths = vec![
            String::new(),
            "relative\\ignored.txt".to_owned(),
            root.join("moved-away.bin").to_string_lossy().into_owned(),
            file.to_string_lossy().into_owned(),
        ];
        assert_eq!(
            resolve_target(&paths).unwrap(),
            RevealTarget::File(file.clone())
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolves_existing_directory_source_to_the_directory_itself() {
        let root = temp_root("dir");
        let folder = root.join("album");
        fs::create_dir(&folder).unwrap();
        assert_eq!(
            resolve_target(&[folder.to_string_lossy().into_owned()]).unwrap(),
            RevealTarget::Directory(folder.clone())
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_empty_and_relative_sources_never_fabricate_a_location() {
        let root = temp_root("missing");
        let gone = root.join("gone.bin");
        let error = resolve_target(&[gone.to_string_lossy().into_owned()]).unwrap_err();
        assert_eq!(error.summary, "找不到发送的源文件");
        assert!(error.details.iter().any(|line| line.contains("gone.bin")));
        assert!(error.details.iter().any(|line| line.contains("移动")));
        assert_eq!(resolve_target(&[]).unwrap_err().summary, "无法打开文件位置");
        assert_eq!(
            resolve_target(&["relative.bin".to_owned()])
                .unwrap_err()
                .summary,
            "无法打开文件位置"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
