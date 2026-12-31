//! The receiver's existing pairing backend takes storage paths from the EXE directory.
//! Never point it at a normal installation. This is solely a GUI staging guard.

use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use hfx_receiver::pairing::wire;
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
};

pub(super) const MARKER_NAME: &str = ".hfx-cpui-pairing-sample";
pub(super) const MARKER_CONTENT: &[u8] = b"HFX CPUI isolated pairing sample v1";
const SAMPLE_PREFIX: &str = "cpui-native-trial-";

fn unsafe_scope(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

fn present(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The engine can consult executable-side config even when the trial's GUI
/// uses a separate profile. Reject co-location, including in Auto mode.
#[cfg(not(feature = "formal-release"))]
pub(super) fn check_receive_directory(exe_dir: &Path) -> io::Result<()> {
    for name in [
        "config.ini",
        "HybridFileXfer-Receiver.exe",
        "HybridFileXfer-Receiver-cli.exe",
    ] {
        if present(&exe_dir.join(name))?.is_some() {
            return Err(unsafe_scope(
                "试用程序旁有正式接收器或配置，请改用独立试用样品",
            ));
        }
    }
    Ok(())
}

fn unlinked_file(path: &Path, meta: Metadata) -> io::Result<File> {
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(unsafe_scope("试用配对资料不能指向重解析位置"));
    }
    let file = File::open(path)?;
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // The borrowed handle is valid for this query; no file contents are read.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    if info.nNumberOfLinks != 1 || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(unsafe_scope("试用配对资料不能是硬链接或重解析文件"));
    }
    Ok(file)
}

/// Formal release: the portable exe directory is the normal data location
/// (config.ini/receiver.log/pairing beside the exe), so co-location is expected.
#[cfg(feature = "formal-release")]
pub(super) fn check_receive_directory(_exe_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Formal release pairing directory: normal `<exe_dir>/pairing`, no sample
/// prefix or marker. Still reject reparse-point pairing paths and linked files
/// so the trust table cannot escape the release directory.
#[cfg(feature = "formal-release")]
pub(super) fn check_pairing_directory(exe_dir: &Path) -> io::Result<PathBuf> {
    let root = fs::canonicalize(exe_dir)?;
    let pairing = root.join(wire::PAIRING_DIR);
    if let Some(meta) = present(&pairing)? {
        if !meta.is_dir()
            || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || fs::canonicalize(&pairing)?.parent() != Some(root.as_path())
        {
            return Err(unsafe_scope("正式版配对目录必须是程序目录下的普通子目录"));
        }
        // Only metadata: do not ingest or expose identities or trust records.
        for entry in fs::read_dir(&pairing)? {
            let path = entry?.path();
            let _ = unlinked_file(&path, fs::symlink_metadata(&path)?)?;
        }
    }
    Ok(pairing)
}

/// Check the layout immediately before activating the GUI pairing flow. The
/// user-owned staging directory must not be concurrently replaced by another writer.
#[cfg(not(feature = "formal-release"))]
pub(super) fn check_pairing_directory(exe_dir: &Path) -> io::Result<PathBuf> {
    let root = fs::canonicalize(exe_dir)?;
    check_receive_directory(&root)?;
    if !root
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(SAMPLE_PREFIX))
    {
        return Err(unsafe_scope("请先在专用试用样品目录启动，再打开配对"));
    }
    let marker = root.join(MARKER_NAME);
    let Some(meta) = present(&marker)? else {
        return Err(unsafe_scope(
            "这个样品未开启隔离配对，请使用新的配对试用样品",
        ));
    };
    let mut bytes = Vec::new();
    unlinked_file(&marker, meta)?
        .take(MARKER_CONTENT.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes != MARKER_CONTENT {
        return Err(unsafe_scope("试用样品的配对标记无效"));
    }

    let pairing = root.join(wire::PAIRING_DIR);
    if let Some(meta) = present(&pairing)? {
        if !meta.is_dir()
            || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || fs::canonicalize(&pairing)?.parent() != Some(root.as_path())
        {
            return Err(unsafe_scope("试用配对目录必须是独立样品的普通子目录"));
        }
        // Only metadata: do not ingest or expose identities or trust records.
        for entry in fs::read_dir(&pairing)? {
            let path = entry?.path();
            let _ = unlinked_file(&path, fs::symlink_metadata(&path)?)?;
        }
    }
    Ok(pairing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let base = std::env::temp_dir();
            loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!(
                    "{SAMPLE_PREFIX}scope-test-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => panic!("could not prepare isolated path fixture: {e}"),
                }
            }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn marker_is_required_and_the_check_creates_no_identity_files() {
        let tmp = TestDir::new();
        assert!(check_pairing_directory(&tmp.0).is_err());
        fs::write(tmp.0.join(MARKER_NAME), b"unrecognized marker").unwrap();
        assert!(check_pairing_directory(&tmp.0).is_err());
        fs::write(tmp.0.join(MARKER_NAME), MARKER_CONTENT).unwrap();
        let pairing = check_pairing_directory(&tmp.0).unwrap();
        assert_eq!(pairing.file_name().unwrap(), wire::PAIRING_DIR);
        assert!(!pairing.exists());
    }

    #[test]
    fn normal_installation_files_block_real_reception_and_pairing() {
        let tmp = TestDir::new();
        fs::write(tmp.0.join(MARKER_NAME), MARKER_CONTENT).unwrap();
        for name in [
            "config.ini",
            "HybridFileXfer-Receiver.exe",
            "HybridFileXfer-Receiver-cli.exe",
        ] {
            let path = tmp.0.join(name);
            fs::write(&path, b"dummy").unwrap();
            assert!(check_receive_directory(&tmp.0).is_err());
            assert!(check_pairing_directory(&tmp.0).is_err());
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn hard_linked_pairing_file_is_rejected_without_reading_its_payload() {
        let tmp = TestDir::new();
        fs::write(tmp.0.join(MARKER_NAME), MARKER_CONTENT).unwrap();
        let pair = tmp.0.join(wire::PAIRING_DIR);
        fs::create_dir(&pair).unwrap();
        let other = tmp.0.join("other-owned-fixture");
        fs::write(&other, b"not a real identity").unwrap();
        fs::hard_link(&other, pair.join(wire::IDENTITY_FILE)).unwrap();
        assert!(check_pairing_directory(&tmp.0).is_err());
    }

    impl TestDir {
        /// Disposable directory whose own basename does not use the trial prefix.
        fn with_name(name: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let base = std::env::temp_dir();
            loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("{name}-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => panic!("could not prepare isolated path fixture: {e}"),
                }
            }
        }
    }

    const PILOT_EXE_NAME: &str = "HybridFileXfer-Receiver-cpui-pilot.exe";
    const MISSING_MARKER: &str = "这个样品未开启隔离配对，请使用新的配对试用样品";
    const INVALID_MARKER: &str = "试用样品的配对标记无效";
    const FOREIGN_DIRECTORY: &str = "请先在专用试用样品目录启动，再打开配对";
    const COLOCATED_RECEIVER: &str = "试用程序旁有正式接收器或配置，请改用独立试用样品";
    const LINKED_MATERIAL: &str = "试用配对资料不能是硬链接或重解析文件";

    /// The guard reports every refusal as PermissionDenied with the exact host
    /// sentence; these helpers lock the wording shown in model.shell.message.
    fn refusal(dir: &Path) -> String {
        let error = check_pairing_directory(dir)
            .expect_err("synthetic directory must not pass the pairing scope guard");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        error.to_string()
    }

    #[test]
    fn unmarked_trial_sample_reports_the_missing_marker_reason_and_creates_nothing() {
        // Mirrors an ordinary r6/r7 run directory: pilot exe plus its private
        // cpui-pilot-data, but no pairing marker. Only dummy bytes and names.
        let tmp = TestDir::new();
        fs::write(tmp.0.join(PILOT_EXE_NAME), b"synthetic placeholder").unwrap();
        let data = tmp.0.join("cpui-pilot-data");
        fs::create_dir(&data).unwrap();
        fs::write(data.join("config.ini"), b"# synthetic isolated fixture").unwrap();
        assert!(check_receive_directory(&tmp.0).is_ok());
        assert_eq!(refusal(&tmp.0), MISSING_MARKER);
        assert!(
            !tmp.0.join(wire::PAIRING_DIR).exists(),
            "a refused pairing check must not create pairing state"
        );
        assert!(
            !tmp.0.join(MARKER_NAME).exists(),
            "the guard must never write its own marker"
        );
    }

    #[test]
    fn fresh_marked_trial_sample_passes_without_creating_identity_files() {
        // A new approved r7-style sample is only the pilot exe (dummy here)
        // plus a newly written single-link marker. No real key material.
        let tmp = TestDir::new();
        fs::write(tmp.0.join(PILOT_EXE_NAME), b"synthetic placeholder").unwrap();
        fs::write(tmp.0.join(MARKER_NAME), MARKER_CONTENT).unwrap();
        let pairing = check_pairing_directory(&tmp.0)
            .expect("fresh marked trial sample must pass the unchanged guard");
        assert_eq!(pairing.file_name().unwrap(), wire::PAIRING_DIR);
        assert!(!pairing.exists(), "the guard is read-only, not an issuer");
        for name in [wire::IDENTITY_FILE, wire::TRUST_FILE] {
            assert!(!pairing.join(name).exists());
            assert!(!tmp.0.join(name).exists());
        }
    }

    #[test]
    fn marker_must_have_exact_bytes_without_a_trailing_newline() {
        let tmp = TestDir::new();
        let marker = tmp.0.join(MARKER_NAME);
        for near_miss in [
            &b"HFX CPUI isolated pairing sample v1\n"[..],
            &b"HFX CPUI isolated pairing sample v1\r\n"[..],
            &b"HFX CPUI isolated pairing sample v1 "[..],
            &b"hfx cpui isolated pairing sample v1"[..],
        ] {
            fs::write(&marker, near_miss).unwrap();
            assert_eq!(refusal(&tmp.0), INVALID_MARKER);
            assert!(!tmp.0.join(wire::PAIRING_DIR).exists());
        }
        fs::write(&marker, MARKER_CONTENT).unwrap();
        assert!(check_pairing_directory(&tmp.0).is_ok());
    }

    #[test]
    fn a_marker_without_the_trial_directory_prefix_is_still_refused() {
        // A stray marker in an ordinary directory must not open pairing.
        let tmp = TestDir::with_name("hfx-pair-scope-ordinary-dir");
        fs::write(tmp.0.join(MARKER_NAME), MARKER_CONTENT).unwrap();
        assert!(check_receive_directory(&tmp.0).is_ok());
        assert_eq!(refusal(&tmp.0), FOREIGN_DIRECTORY);
        assert!(!tmp.0.join(wire::PAIRING_DIR).exists());
    }

    #[test]
    fn co_located_production_files_are_refused_even_with_a_valid_marker() {
        let tmp = TestDir::new();
        fs::write(tmp.0.join(MARKER_NAME), MARKER_CONTENT).unwrap();
        for name in [
            "config.ini",
            "HybridFileXfer-Receiver.exe",
            "HybridFileXfer-Receiver-cli.exe",
        ] {
            let path = tmp.0.join(name);
            fs::write(&path, b"dummy").unwrap();
            assert_eq!(refusal(&tmp.0), COLOCATED_RECEIVER);
            assert!(!tmp.0.join(wire::PAIRING_DIR).exists());
            fs::remove_file(path).unwrap();
        }
        assert!(check_pairing_directory(&tmp.0).is_ok());
    }

    #[test]
    fn hard_linked_marker_is_refused_even_with_exact_bytes() {
        let tmp = TestDir::new();
        let outside = tmp.0.join("other-owned-fixture");
        fs::write(&outside, MARKER_CONTENT).unwrap();
        fs::hard_link(&outside, tmp.0.join(MARKER_NAME)).unwrap();
        assert_eq!(refusal(&tmp.0), LINKED_MATERIAL);
        assert!(!tmp.0.join(wire::PAIRING_DIR).exists());
    }

    #[test]
    fn ordinary_synthetic_entries_in_the_pairing_directory_are_accepted() {
        // Metadata-only: placeholder regular files stand in for backend state
        // and are never parsed as identity or trust records by the guard.
        let tmp = TestDir::new();
        fs::write(tmp.0.join(MARKER_NAME), MARKER_CONTENT).unwrap();
        let pairing = tmp.0.join(wire::PAIRING_DIR);
        fs::create_dir(&pairing).unwrap();
        fs::write(pairing.join(wire::IDENTITY_FILE), b"synthetic placeholder").unwrap();
        fs::write(pairing.join(wire::TRUST_FILE), b"{}").unwrap();
        assert!(check_pairing_directory(&tmp.0).is_ok());
    }
}
