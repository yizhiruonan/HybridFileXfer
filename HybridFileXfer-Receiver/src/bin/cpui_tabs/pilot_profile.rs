//! Startup gate and isolated data profile for the explicit CPUI trial.
//!
//! This module is deliberately independent from Slint and from the regular
//! receiver host. It never calls into the installed GUI, never posts a window
//! message, and never registers a tray class, startup entry or shortcut.
//!
//! The trial accepts these program-argument forms (argv[0] is not included):
//!     <no arguments>
//!     --cpui-receiver-pilot
//!     --cpui-receiver-pilot --autostart
//!     --cpui-receiver-pilot --send <path1> <path2> ...
//! The first two both open the normal trial window (no arguments is the
//! double-click form), the third is the autostart form (exactly two arguments),
//! and the fourth is a Send-To request. After --send
//! every remaining argument is kept verbatim as an OsString path (zero or
//! more paths, including Chinese, spaces and non-Unicode names) and is never
//! parsed as an option, even when its text equals --send, --autostart or
//! --cpui-receiver-pilot. Everything else is rejected before the filesystem,
//! the instance mutex or any legacy window is touched: a first
//! argument other than --cpui-receiver-pilot, duplicate or unknown arguments,
//! --autostart followed by anything, --send anywhere but the second argument,
//! a repeated --cpui-receiver-pilot, or a path without --send.
//!
//! This profile module itself still never writes the registry, startup entries,
//! shortcuts or Explorer Send-To links. Recording the launch mode and paths in
//! PilotProfile.startup only describes how the process was started; hosts
//! decide separately whether autostart or Send-To may act on them.
//!
//! All mutable trial data lives under <directory containing the exe> /
//! cpui-pilot-data. The regular exe-sibling config.ini is never loaded or
//! written by this module. The only link to the regular receiver is a
//! read-only FindWindowW probe for its existing tray window, used to refuse a
//! simultaneous trial. The host should call legacy_receiver_running() again
//! immediately before starting its engine; nothing in this module sends a
//! message to, closes, or otherwise influences that receiver.
//!
//! Link guard and TOCTOU limitation: open() checks symlink_metadata reparse
//! attributes and canonicalize containment for the raw data directory, its
//! config/log children and the default receive directory. Existing regular
//! config/log files are also opened for Windows metadata only (no content is
//! read or written) and must report exactly one hard link through
//! GetFileInformationByHandle. save_isolated_config repeats the data-directory
//! and config checks before every post-open save. These are check-time pathname
//! guards, not pinned directory handles or an atomic rename/link transaction.
//! A process able to modify the exe directory concurrently could swap a
//! checked component after validation and before Config::load, Config::save, or
//! the host opens receiver.log, so those later operations are not protected by
//! this check (classic TOCTOU). Hard-link counts are likewise samples taken at
//! check time. Keep cpui-pilot-data in a user-controlled directory that other
//! principals cannot write. The legacy window probe and the trial mutex are
//! likewise separate, non-atomic checks.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;

use hfx_receiver::config::Config;

#[cfg(windows)]
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::CreateMutexW;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;

/// The sole accepted first trial argument, passed without argv[0].
pub(super) const PILOT_ARG: &str = "--cpui-receiver-pilot";
/// Optional second argument selecting autostart mode; it must be the last one.
const AUTOSTART_ARG: &str = "--autostart";
/// Optional second argument introducing raw Send-To paths. Once seen, every
/// remaining argument is a path and no further option parsing happens.
const SEND_ARG: &str = "--send";
/// Formal release direct SendTo: `--send-to <route_key> <path>...`.
const SEND_TO_ARG: &str = "--send-to";
/// Private subdirectory next to the trial executable.
pub(super) const DATA_DIR_NAME: &str = "cpui-pilot-data";
const CONFIG_FILE_NAME: &str = "config.ini";
const LOG_FILE_NAME: &str = "receiver.log";
const RECEIVE_DIR_NAME: &str = "receive";

/// Distinct from the old CPUI tree's GUI guard. Local\ scopes the object to
/// the current interactive Windows session and the trial only: it neither
/// collides with nor replaces the regular receiver or the CLI.
#[cfg(feature = "formal-release")]
pub(super) const PILOT_MUTEX_NAME: &str = r"Local\HybridFileXfer-Receiver-Release-Instance";
#[cfg(not(feature = "formal-release"))]
pub(super) const PILOT_MUTEX_NAME: &str = r"Local\HybridFileXfer-Receiver-CPUI-Pilot-Instance";

/// Existing baseline receiver tray window identity. Only queried, never sent.
const LEGACY_TRAY_CLASS: &str = "HfxTrayWindow";
const LEGACY_TRAY_TITLE: &str = "HybridFileXfer Tray";

/// Why the trial refused to open. Every variant is a hard refusal; there is no
/// fallback to the normal Slint GUI, the CLI, or a shared production profile.
#[derive(Debug)]
pub(super) enum PilotOpenError {
    InvalidArguments,
    LegacyReceiverRunning,
    AlreadyRunning,
    GuardUnavailable(u32),
    InvalidExecutable,
    UnsafePath {
        path: PathBuf,
        reason: &'static str,
    },
    Io {
        action: &'static str,
        path: PathBuf,
        error: io::Error,
    },
}

impl PilotOpenError {
    fn io(action: &'static str, path: &Path, error: io::Error) -> Self {
        Self::Io {
            action,
            path: path.to_path_buf(),
            error,
        }
    }

    fn unsafe_path(path: &Path, reason: &'static str) -> Self {
        Self::UnsafePath {
            path: path.to_path_buf(),
            reason,
        }
    }
}

impl std::fmt::Display for PilotOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PilotOpenError::InvalidArguments => write!(
                f,
                "the CPUI trial accepts no arguments (double-click), {PILOT_ARG}, {PILOT_ARG} --autostart, or {PILOT_ARG} --send <path>..."
            ),
            PilotOpenError::LegacyReceiverRunning => write!(
                f,
                "the installed receiver GUI is running; close it before starting the CPUI trial"
            ),
            PilotOpenError::AlreadyRunning => write!(
                f,
                "another CPUI trial instance is already running in this Windows session"
            ),
            PilotOpenError::GuardUnavailable(code) => write!(
                f,
                "the CPUI trial instance guard is unavailable (Win32 error {code})"
            ),
            PilotOpenError::InvalidExecutable => {
                write!(
                    f,
                    "cannot determine the directory containing the trial executable"
                )
            }
            PilotOpenError::UnsafePath { path, reason } => {
                write!(
                    f,
                    "refusing isolated pilot path {}: {reason}",
                    path.display()
                )
            }
            PilotOpenError::Io {
                action,
                path,
                error,
            } => {
                write!(f, "{action} {}: {error}", path.display())
            }
        }
    }
}

impl std::error::Error for PilotOpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PilotOpenError::Io { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// How the trial was launched, derived strictly from its program arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LaunchMode {
    /// `--cpui-receiver-pilot`
    Normal,
    /// `--cpui-receiver-pilot --autostart` (exactly two arguments)
    Autostart,
    /// `--cpui-receiver-pilot --send <path1> <path2> ...`
    SendTo,
}

#[allow(dead_code)] // Convenience predicates for the host wiring.
impl LaunchMode {
    pub(super) fn is_autostart(self) -> bool {
        matches!(self, Self::Autostart)
    }

    pub(super) fn is_sendto(self) -> bool {
        matches!(self, Self::SendTo)
    }
}

/// Validated startup request for the trial. `send_paths` keeps each path's
/// original OsString bits and is non-empty only for LaunchMode::SendTo; the
/// Normal and Autostart forms never carry paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StartupOptions {
    pub(super) mode: LaunchMode,
    pub(super) send_paths: Vec<PathBuf>,
    /// Exact lifecycle session key for a `--send-to <key> <paths...>` launch.
    /// `None` for every trial/legacy `--send` form (opens the picker).
    pub(super) send_target: Option<String>,
}

impl StartupOptions {
    pub(super) fn normal() -> Self {
        Self {
            mode: LaunchMode::Normal,
            send_paths: Vec::new(),
            send_target: None,
        }
    }

    pub(super) fn autostart() -> Self {
        Self {
            mode: LaunchMode::Autostart,
            send_paths: Vec::new(),
            send_target: None,
        }
    }

    /// Send-To request carrying the given raw paths (zero or more).
    pub(super) fn send_to(paths: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            mode: LaunchMode::SendTo,
            send_paths: paths.into_iter().collect(),
            send_target: None,
        }
    }

    /// Direct device Send-To: paths go to exactly `target` without a picker.
    pub(super) fn send_to_target(
        target: impl Into<String>,
        paths: impl IntoIterator<Item = PathBuf>,
    ) -> Self {
        Self {
            mode: LaunchMode::SendTo,
            send_paths: paths.into_iter().collect(),
            send_target: Some(target.into()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuardError {
    AlreadyRunning,
    Unavailable(u32),
}

impl From<GuardError> for PilotOpenError {
    fn from(error: GuardError) -> Self {
        match error {
            GuardError::AlreadyRunning => PilotOpenError::AlreadyRunning,
            GuardError::Unavailable(code) => PilotOpenError::GuardUnavailable(code),
        }
    }
}

/// Owns the instance lease for this trial. Keep the profile alive for the whole
/// process lifetime so the Windows mutex handle stays open. Moving Config or
/// other fields out of the profile leaves this private field alive until the
/// remaining binding is dropped.
pub(super) struct PilotProfile {
    pub(super) config: Config,
    pub(super) config_path: PathBuf,
    pub(super) data_dir: PathBuf,
    /// Directory searched beside the trial for adb.exe. This remains the
    /// executable directory, not the mutable cpui-pilot-data directory.
    pub(super) adb_search_dir: PathBuf,
    /// Isolated receiver.log path; the host must use this instead of exe_dir.
    pub(super) log_path: PathBuf,
    /// Launch form and raw Send-To paths accepted by the startup gate.
    pub(super) startup: StartupOptions,
    _instance: InstanceGuard,
}

impl PilotProfile {
    pub(super) fn log_path(&self) -> &Path {
        &self.log_path
    }
}

/// The mutex is not owned (CreateMutexW initial owner is false); the kernel
/// object exists while at least one handle is open. The OS closes the handle
/// on normal drop or process termination, including a crash, so no stale
/// persistent lock can survive the process.
enum InstanceGuard {
    #[cfg(windows)]
    Named(NamedMutex),
    #[cfg(test)]
    Fake,
}

impl InstanceGuard {
    fn acquire_system() -> Result<Self, GuardError> {
        #[cfg(windows)]
        {
            NamedMutex::acquire_named(PILOT_MUTEX_NAME).map(InstanceGuard::Named)
        }
        #[cfg(not(windows))]
        {
            Err(GuardError::Unavailable(0))
        }
    }
}

#[cfg(windows)]
struct NamedMutex {
    handle: usize,
}

#[cfg(windows)]
impl NamedMutex {
    fn acquire_named(name: &str) -> Result<Self, GuardError> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(GuardError::Unavailable(unsafe { GetLastError() }));
        }
        let last_error = unsafe { GetLastError() };
        if last_error == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(GuardError::AlreadyRunning);
        }
        Ok(Self {
            handle: handle as usize,
        })
    }
}

#[cfg(windows)]
impl Drop for NamedMutex {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                let _ = CloseHandle(self.handle as *mut core::ffi::c_void);
            }
            self.handle = 0;
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Read-only check for the already-installed regular receiver's tray window.
///
/// This is intentionally only FindWindowW with the existing class and title.
/// It sends no message, does not show or activate the window, does not inspect
/// or modify its state, and does not intercept Explorer delivery. A hidden
/// tray window still counts as running. This probe is advisory: an unmodified
/// legacy receiver has no knowledge of the trial mutex, so it could start just
/// after this check. The host should call this again immediately before Start.
pub(super) fn legacy_receiver_running() -> bool {
    #[cfg(windows)]
    {
        let class = wide(LEGACY_TRAY_CLASS);
        let title = wide(LEGACY_TRAY_TITLE);
        let hwnd = unsafe { FindWindowW(class.as_ptr(), title.as_ptr()) };
        !hwnd.is_null()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Parse the trial program arguments without argv[0].
///
/// Accepted forms, and nothing else:
/// * `[]` (double-click) or `[PILOT_ARG]` -> LaunchMode::Normal;
/// * `[PILOT_ARG, "--autostart"]` -> LaunchMode::Autostart (exactly two
///   arguments; anything after --autostart is rejected);
/// * `[PILOT_ARG, "--send", path...]` -> LaunchMode::SendTo. `--send` must be
///   the second argument and is followed by zero or more paths. Every
///   remaining argument is preserved verbatim as an OsString path (Chinese,
///   spaces and non-Unicode included) and is never parsed as an option, even
///   when its text equals --send, --autostart or PILOT_ARG.
///
/// Anything else is PilotOpenError::InvalidArguments: a first
/// argument other than PILOT_ARG, duplicate or unknown arguments, --autostart
/// followed by anything, --send anywhere else (including as the first
/// argument), a duplicate PILOT_ARG, an empty argument in option position, or
/// a path without --send.
pub(super) fn parse_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<StartupOptions, PilotOpenError> {
    #[cfg(feature = "formal-release")]
    {
        let mut args = args.into_iter();
        let Some(first) = args.next() else {
            return Ok(StartupOptions::normal());
        };
        if first == OsString::from(AUTOSTART_ARG) {
            return if args.next().is_none() {
                Ok(StartupOptions::autostart())
            } else {
                Err(PilotOpenError::InvalidArguments)
            };
        }
        if first == OsString::from(SEND_ARG) {
            return Ok(StartupOptions::send_to(args.map(PathBuf::from)));
        }
        if first == OsString::from(SEND_TO_ARG) {
            let Some(raw_target) = args.next() else {
                return Err(PilotOpenError::InvalidArguments);
            };
            let Ok(target) = raw_target.into_string() else {
                return Err(PilotOpenError::InvalidArguments);
            };
            if target.trim().is_empty()
                || target.chars().any(|ch| ch.is_control())
                || target.chars().count() > 512
            {
                return Err(PilotOpenError::InvalidArguments);
            }
            return Ok(StartupOptions::send_to_target(
                target,
                args.map(PathBuf::from),
            ));
        }
        if first == OsString::from(PILOT_ARG) {
            return parse_trial_args(args);
        }
        return Err(PilotOpenError::InvalidArguments);
    }
    #[cfg(not(feature = "formal-release"))]
    {
        parse_trial_args(args)
    }
}

fn parse_trial_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<StartupOptions, PilotOpenError> {
    let mut args = args.into_iter();
    let Some(first) = args.next() else {
        // Double-clicking the explorer executable supplies no arguments.
        return Ok(StartupOptions::normal());
    };
    if first != OsString::from(PILOT_ARG) {
        return Err(PilotOpenError::InvalidArguments);
    }
    let Some(second) = args.next() else {
        return Ok(StartupOptions::normal());
    };
    if second == OsString::from(AUTOSTART_ARG) {
        return if args.next().is_none() {
            Ok(StartupOptions::autostart())
        } else {
            Err(PilotOpenError::InvalidArguments)
        };
    }
    if second == OsString::from(SEND_ARG) {
        // Everything after --send is a raw path, even if it looks like an
        // option. No further option parsing or duplicate detection happens.
        let send_paths: Vec<PathBuf> = args.map(PathBuf::from).collect();
        return Ok(StartupOptions::send_to(send_paths));
    }
    // Unknown option, duplicate PILOT_ARG, empty argument, or a path without
    // --send: every one of these is refused.
    Err(PilotOpenError::InvalidArguments)
}

/// True only when `args` (without argv[0]) is one of the accepted normal
/// (including no arguments), autostart or Send-To forms. Performs no
/// filesystem, mutex or window access.
pub(super) fn startup_args_valid(args: &[OsString]) -> bool {
    parse_args(args.iter().cloned()).is_ok()
}

/// Backward-compatible validity check taking any iterator of arguments. It
/// delegates to startup_args_valid(), so both names accept exactly the same
/// startup forms.
pub(super) fn pilot_args_valid(args: impl IntoIterator<Item = OsString>) -> bool {
    let args: Vec<OsString> = args.into_iter().collect();
    startup_args_valid(&args)
}

/// Open the explicit CPUI trial profile.
///
/// Order of operations:
/// 1. strict argument gate;
/// 2. derive the directory containing exe without touching disk;
/// 3. read-only refusal if the regular receiver tray is already open;
/// 4. acquire the trial-only named Windows mutex (refuse a second trial);
/// 5. validate/create cpui-pilot-data and its isolated children;
/// 6. load only cpui-pilot-data/config.ini, or use in-memory isolated defaults.
///
/// exe is the executable path, normally std::env::current_exe()?. args are the
/// program arguments without argv[0].
pub(super) fn open(
    args: impl IntoIterator<Item = OsString>,
    exe: &Path,
) -> Result<PilotProfile, PilotOpenError> {
    open_with(
        args,
        exe,
        legacy_receiver_running,
        InstanceGuard::acquire_system,
    )
}

fn open_with<L, G>(
    args: impl IntoIterator<Item = OsString>,
    exe: &Path,
    legacy_running: L,
    acquire_guard: G,
) -> Result<PilotProfile, PilotOpenError>
where
    L: FnOnce() -> bool,
    G: FnOnce() -> Result<InstanceGuard, GuardError>,
{
    let startup = parse_args(args)?;
    let exe_dir = executable_dir(exe)?;
    if legacy_running() {
        return Err(PilotOpenError::LegacyReceiverRunning);
    }
    // Bind the lease to a local first; if any filesystem validation fails it is
    // dropped on return, releasing the mutex for a corrected retry.
    let instance = acquire_guard()?;

    let data_dir = data_directory(&exe_dir);
    let config_path = data_dir.join(CONFIG_FILE_NAME);
    let log_path = data_dir.join(LOG_FILE_NAME);
    let default_receive = data_dir.join(RECEIVE_DIR_NAME);
    prepare_storage(
        &exe_dir,
        &data_dir,
        &config_path,
        &log_path,
        &default_receive,
    )?;
    #[cfg(feature = "formal-release")]
    let config = load_release_config(&config_path)?;
    #[cfg(not(feature = "formal-release"))]
    let config = load_isolated_config(&config_path, &default_receive)?;

    Ok(PilotProfile {
        config,
        config_path,
        data_dir,
        adb_search_dir: exe_dir,
        log_path,
        startup,
        _instance: instance,
    })
}

fn data_directory(exe_dir: &Path) -> PathBuf {
    #[cfg(feature = "formal-release")]
    {
        exe_dir.to_path_buf()
    }
    #[cfg(not(feature = "formal-release"))]
    {
        exe_dir.join(DATA_DIR_NAME)
    }
}

/// Formal release reads the normal portable config next to the executable;
/// missing file means Config::default().
#[cfg(feature = "formal-release")]
fn load_release_config(config_path: &Path) -> Result<Config, PilotOpenError> {
    match fs::read_to_string(config_path) {
        Ok(_) => Ok(Config::load(config_path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(PilotOpenError::io(
            "read receiver config",
            config_path,
            error,
        )),
    }
}

fn executable_dir(exe: &Path) -> Result<PathBuf, PilotOpenError> {
    if exe.file_name().is_none() {
        return Err(PilotOpenError::InvalidExecutable);
    }
    let parent = exe.parent().ok_or(PilotOpenError::InvalidExecutable)?;
    if parent.as_os_str().is_empty() {
        Ok(PathBuf::from("."))
    } else {
        Ok(parent.to_path_buf())
    }
}

fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Why the metadata-only regular-file handle check did not accept a path.
enum RegularFileHandleError {
    Unsafe(&'static str),
    Io(io::Error),
}

/// Re-open an existing file with only FILE_READ_ATTRIBUTES and ask Windows for
/// its handle metadata. FILE_FLAG_OPEN_REPARSE_POINT makes a link itself the
/// queried object instead of following it; sharing every mode avoids blocking
/// an existing reader/writer. No file contents are read and no timestamps or
/// data are written. The handle is closed before this function returns.
#[cfg(windows)]
fn check_regular_file_handle(path: &Path) -> Result<(), RegularFileHandleError> {
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(RegularFileHandleError::Io)?;
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // The borrowed handle stays valid for this query; only metadata is read.
    let queried =
        unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), info.as_mut_ptr()) };
    if queried == 0 {
        return Err(RegularFileHandleError::Io(io::Error::last_os_error()));
    }
    let info = unsafe { info.assume_init() };
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(RegularFileHandleError::Unsafe(
            "isolated file path is a reparse point (symlink or junction)",
        ));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(RegularFileHandleError::Unsafe(
            "isolated file path exists but is not a regular file",
        ));
    }
    if info.nNumberOfLinks != 1 {
        return Err(RegularFileHandleError::Unsafe(
            "isolated file must have exactly one hard link",
        ));
    }
    Ok(())
}

/// The trial binary is Windows-only; other targets keep the prior symlink-only
/// behaviour rather than claiming a Win32 hard-link observation.
#[cfg(not(windows))]
fn check_regular_file_handle(_path: &Path) -> Result<(), RegularFileHandleError> {
    Ok(())
}

/// Ensure a real, non-reparse directory exists at path. Missing directories
/// are created one level at a time; create_dir never recursively follows a
/// newly introduced link at an intermediate component.
fn ensure_safe_directory(path: &Path, action: &'static str) -> Result<(), PilotOpenError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_reparse_point(&metadata) {
                return Err(PilotOpenError::unsafe_path(
                    path,
                    "isolated directory is a reparse point (symlink or junction)",
                ));
            }
            if !metadata.file_type().is_dir() {
                return Err(PilotOpenError::unsafe_path(
                    path,
                    "isolated directory path exists but is not a directory",
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(PilotOpenError::io(action, path, error)),
            }
            let metadata = fs::symlink_metadata(path)
                .map_err(|error| PilotOpenError::io(action, path, error))?;
            if is_reparse_point(&metadata) {
                return Err(PilotOpenError::unsafe_path(
                    path,
                    "newly created isolated directory became a reparse point",
                ));
            }
            if !metadata.file_type().is_dir() {
                return Err(PilotOpenError::unsafe_path(
                    path,
                    "newly created isolated path is not a directory",
                ));
            }
            Ok(())
        }
        Err(error) => Err(PilotOpenError::io(action, path, error)),
    }
}

/// An absent config/log is fine. An existing one must be a plain regular file,
/// not a symlink/junction/reparse point or a directory occupying its name, and
/// its Windows metadata handle must report exactly one hard link. Returns true
/// only when the path existed. Only read-only metadata is inspected.
fn inspect_safe_regular_file_or_missing(
    path: &Path,
    action: &'static str,
) -> Result<bool, PilotOpenError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_reparse_point(&metadata) {
                return Err(PilotOpenError::unsafe_path(
                    path,
                    "isolated file path is a reparse point (symlink or junction)",
                ));
            }
            if !metadata.file_type().is_file() {
                return Err(PilotOpenError::unsafe_path(
                    path,
                    "isolated file path exists but is not a regular file",
                ));
            }
            check_regular_file_handle(path).map_err(|error| match error {
                RegularFileHandleError::Unsafe(reason) => PilotOpenError::unsafe_path(path, reason),
                RegularFileHandleError::Io(error) => PilotOpenError::io(action, path, error),
            })?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(PilotOpenError::io(action, path, error)),
    }
}

fn ensure_safe_regular_file_or_missing(
    path: &Path,
    action: &'static str,
) -> Result<(), PilotOpenError> {
    inspect_safe_regular_file_or_missing(path, action).map(|_| ())
}

fn canonicalize(path: &Path, action: &'static str) -> Result<PathBuf, PilotOpenError> {
    fs::canonicalize(path).map_err(|error| PilotOpenError::io(action, path, error))
}

/// Create/validate the private directory tree and check that the resolved
/// config/log/receive paths are direct children of the resolved pilot data
/// directory, itself a direct child of the resolved executable directory.
///
/// This is a check-time guard using symlink_metadata and canonicalize. It is
/// not a pinned directory handle; see the module limitation documented on
/// prepare_storage callers and in the task report.
fn prepare_storage(
    exe_dir: &Path,
    data_dir: &Path,
    config_path: &Path,
    log_path: &Path,
    default_receive: &Path,
) -> Result<(), PilotOpenError> {
    #[cfg(feature = "formal-release")]
    {
        let _ = (data_dir, default_receive);
        let resolved_exe = canonicalize(exe_dir, "resolve executable directory")?;
        ensure_safe_regular_file_or_missing(config_path, "inspect receiver config path")?;
        ensure_safe_regular_file_or_missing(log_path, "inspect receiver log path")?;
        for path in [config_path, log_path] {
            match canonicalize(path, "resolve receiver file path") {
                Ok(resolved) => {
                    if resolved.parent() != Some(resolved_exe.as_path()) {
                        return Err(PilotOpenError::unsafe_path(
                            path,
                            "receiver file does not resolve directly inside the executable directory",
                        ));
                    }
                }
                Err(PilotOpenError::Io { error, .. })
                    if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        return Ok(());
    }
    #[cfg(not(feature = "formal-release"))]
    {
        ensure_safe_directory(data_dir, "create isolated data directory")?;
        let resolved_exe = canonicalize(exe_dir, "resolve executable directory")?;
        let resolved_data = canonicalize(data_dir, "resolve isolated data directory")?;
        if resolved_data == resolved_exe || resolved_data.parent() != Some(resolved_exe.as_path()) {
            return Err(PilotOpenError::unsafe_path(
                data_dir,
                "isolated data directory does not resolve to a child of the executable directory",
            ));
        }

        ensure_safe_regular_file_or_missing(config_path, "inspect isolated config path")?;
        ensure_safe_regular_file_or_missing(log_path, "inspect isolated log path")?;
        for path in [config_path, log_path] {
            match canonicalize(path, "resolve isolated file path") {
                Ok(resolved) => {
                    if resolved.parent() != Some(resolved_data.as_path()) {
                        return Err(PilotOpenError::unsafe_path(
                            path,
                            "isolated file does not resolve directly inside cpui-pilot-data",
                        ));
                    }
                }
                Err(PilotOpenError::Io { error, .. })
                    if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }

        ensure_safe_directory(default_receive, "create isolated receive directory")?;
        let resolved_receive = canonicalize(default_receive, "resolve isolated receive directory")?;
        if resolved_receive.parent() != Some(resolved_data.as_path()) {
            return Err(PilotOpenError::unsafe_path(
                default_receive,
                "isolated receive directory does not resolve directly inside cpui-pilot-data",
            ));
        }

        // Detect a swap of the data directory itself during setup.
        let resolved_again = canonicalize(data_dir, "re-resolve isolated data directory")?;
        if resolved_again != resolved_data {
            return Err(PilotOpenError::unsafe_path(
                data_dir,
                "isolated data directory changed while it was being validated",
            ));
        }
        Ok(())
    }
}

/// Mirrors the assignment syntax relevant to Config::load: trimmed lines,
/// full-line # or ; comments ignored, case-insensitive keys, first = split.
/// Aliases are checked with the same spelling Config::load accepts.
fn has_effective_setting(raw: &str, keys: &[&str], require_non_empty_value: bool) -> bool {
    raw.lines().any(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            return false;
        }
        let Some((key, value)) = line.split_once('=') else {
            return false;
        };
        keys.contains(&key.trim().to_ascii_lowercase().as_str())
            && (!require_non_empty_value || !value.trim().is_empty())
    })
}

/// Load only the isolated config. When the file is missing, or when an
/// existing file has no effective receive/tray assignment, only those two
/// isolation-sensitive defaults are overridden: receive goes to
/// cpui-pilot-data/receive and tray is disabled. Explicit settings, including
/// Config::load aliases and accepted casing, retain normal parsing semantics.
fn load_isolated_config(
    config_path: &Path,
    default_receive: &Path,
) -> Result<Config, PilotOpenError> {
    match fs::read_to_string(config_path) {
        Ok(raw) => {
            let mut config = Config::load(config_path);
            if !has_effective_setting(&raw, &["receive_dir", "receive-dir", "home_dir"], true) {
                config.receive_dir = default_receive.to_path_buf();
            }
            if !has_effective_setting(&raw, &["minimize_to_tray", "tray"], false) {
                config.minimize_to_tray = false;
            }
            Ok(config)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut config = Config::default();
            config.receive_dir = default_receive.to_path_buf();
            config.minimize_to_tray = false;
            Ok(config)
        }
        Err(error) => Err(PilotOpenError::io(
            "read isolated config",
            config_path,
            error,
        )),
    }
}

fn save_guard_error(path: &Path, reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("refusing isolated pilot save {}: {reason}", path.display()),
    )
}

fn save_io_error(action: &'static str, path: &Path, error: io::Error) -> io::Error {
    let kind = error.kind();
    io::Error::new(kind, format!("{action} {}: {error}", path.display()))
}

fn save_guard_io(error: PilotOpenError) -> io::Error {
    match error {
        PilotOpenError::UnsafePath { path, reason } => save_guard_error(&path, reason),
        PilotOpenError::Io {
            action,
            path,
            error,
        } => save_io_error(action, &path, error),
        other => io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing isolated pilot save: {other}"),
        ),
    }
}

/// Guard and persist the isolated trial configuration after startup.
///
/// The host passes the executable directory and config path established by
/// open(). Before touching the target, this refuses unless:
/// * `config_path` is exactly `<exe_dir>/cpui-pilot-data/config.ini`;
/// * `<exe_dir>/cpui-pilot-data` already exists as an ordinary non-reparse
///   directory that canonicalizes to a direct child of the canonical exe dir;
/// * an existing config is a regular, non-reparse file with exactly one hard
///   link whose canonical path is directly inside the resolved data directory.
///
/// A missing config.ini is allowed for the first save. This guard never
/// creates a directory or file. Only after every check succeeds does it call
/// the original `Config::save`, leaving its format, overwrite and error
/// behaviour unchanged. The caller's `config` value is only read.
///
/// This is check-time protection, not an atomic save/exclusive-create claim:
/// the path lookups and metadata handle are not pinned across Config::save, so
/// a concurrent writer able to modify the exe directory could still swap a
/// validated component before or during the write. See the module TOCTOU note.
pub(super) fn save_isolated_config(
    exe_dir: &Path,
    config_path: &Path,
    config: &Config,
) -> io::Result<()> {
    #[cfg(feature = "formal-release")]
    {
        let expected_config_path = exe_dir.join(CONFIG_FILE_NAME);
        if config_path != expected_config_path.as_path() {
            return Err(save_guard_error(
                config_path,
                "save target must be exactly <exe_dir>/config.ini",
            ));
        }
        let resolved_exe = fs::canonicalize(exe_dir)
            .map_err(|error| save_io_error("resolve executable directory", exe_dir, error))?;
        let config_exists =
            inspect_safe_regular_file_or_missing(config_path, "inspect receiver config path")
                .map_err(save_guard_io)?;
        if config_exists {
            let resolved_config = fs::canonicalize(config_path).map_err(|error| {
                save_io_error("resolve receiver config path", config_path, error)
            })?;
            if resolved_config.parent() != Some(resolved_exe.as_path()) {
                return Err(save_guard_error(
                    config_path,
                    "receiver config does not resolve directly inside the executable directory",
                ));
            }
        }
        return config.save(config_path);
    }
    #[cfg(not(feature = "formal-release"))]
    {
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        let expected_config_path = data_dir.join(CONFIG_FILE_NAME);
        if config_path != expected_config_path.as_path() {
            return Err(save_guard_error(
                config_path,
                "save target must be exactly <exe_dir>/cpui-pilot-data/config.ini",
            ));
        }

        // Unlike open(), save never creates the data directory: it must already
        // exist as an ordinary directory left by the startup path.
        let data_metadata = fs::symlink_metadata(&data_dir)
            .map_err(|error| save_io_error("inspect isolated data directory", &data_dir, error))?;
        if is_reparse_point(&data_metadata) {
            return Err(save_guard_error(
                &data_dir,
                "isolated directory is a reparse point (symlink or junction)",
            ));
        }
        if !data_metadata.file_type().is_dir() {
            return Err(save_guard_error(
                &data_dir,
                "isolated directory path exists but is not a directory",
            ));
        }

        let resolved_exe = fs::canonicalize(exe_dir)
            .map_err(|error| save_io_error("resolve executable directory", exe_dir, error))?;
        let resolved_data = fs::canonicalize(&data_dir)
            .map_err(|error| save_io_error("resolve isolated data directory", &data_dir, error))?;
        if resolved_data == resolved_exe || resolved_data.parent() != Some(resolved_exe.as_path()) {
            return Err(save_guard_error(
                &data_dir,
                "isolated data directory does not resolve to a child of the executable directory",
            ));
        }

        let config_exists =
            inspect_safe_regular_file_or_missing(config_path, "inspect isolated config path")
                .map_err(save_guard_io)?;
        if config_exists {
            let resolved_config = fs::canonicalize(config_path).map_err(|error| {
                save_io_error("resolve isolated config path", config_path, error)
            })?;
            if resolved_config.parent() != Some(resolved_data.as_path()) {
                return Err(save_guard_error(
                    config_path,
                    "isolated config does not resolve directly inside cpui-pilot-data",
                ));
            }
        }

        // Mirror open()'s final re-resolution of the data directory. This is still
        // only a check-time observation made before the original writer runs.
        let resolved_data_again = fs::canonicalize(&data_dir).map_err(|error| {
            save_io_error("re-resolve isolated data directory", &data_dir, error)
        })?;
        if resolved_data_again != resolved_data {
            return Err(save_guard_error(
                &data_dir,
                "isolated data directory changed while it was being validated",
            ));
        }

        config.save(config_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let sequence = NEXT.fetch_add(1, Ordering::SeqCst);
            let mut path = std::env::temp_dir();
            path.push(format!(
                "hfx-pilot-profile-test-{}-{}-{}",
                std::process::id(),
                label,
                sequence
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test temp root");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn dir(&self, name: &str) -> PathBuf {
            let path = self.path.join(name);
            fs::create_dir_all(&path).expect("create test directory");
            path
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn exact_args() -> Vec<OsString> {
        vec![OsString::from(PILOT_ARG)]
    }

    fn fake_open(
        args: impl IntoIterator<Item = OsString>,
        exe: &Path,
    ) -> Result<PilotProfile, PilotOpenError> {
        open_with(args, exe, || false, || Ok(InstanceGuard::Fake))
    }

    fn strings(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn double_click_without_arguments_opens_normal_mode() {
        let options = parse_args(Vec::<OsString>::new()).expect("double-click opens normal mode");
        assert_eq!(options, StartupOptions::normal());
        assert_eq!(options.mode, LaunchMode::Normal);
        assert!(options.send_paths.is_empty());
        assert!(startup_args_valid(&[]));
        assert!(pilot_args_valid(std::iter::empty::<OsString>()));
    }

    #[test]
    fn parse_args_accepts_double_click_and_documented_startup_forms() {
        assert_eq!(
            parse_args(exact_args()).expect("normal arguments parse"),
            StartupOptions {
                mode: LaunchMode::Normal,
                send_paths: Vec::new(),
                send_target: None,
            }
        );
        assert_eq!(
            parse_args(strings(&[PILOT_ARG])).expect("single switch parses"),
            StartupOptions::normal()
        );
        assert!(startup_args_valid(&exact_args()));
        assert!(pilot_args_valid(exact_args()));

        assert_eq!(
            parse_args(strings(&[PILOT_ARG, "--autostart"])).expect("autostart parses"),
            StartupOptions::autostart()
        );
        assert!(startup_args_valid(&strings(&[PILOT_ARG, "--autostart"])));
        assert!(pilot_args_valid(strings(&[PILOT_ARG, "--autostart"])));

        assert_eq!(
            parse_args(strings(&[PILOT_ARG, "--send"])).expect("empty send parses"),
            StartupOptions::send_to(Vec::new())
        );
        assert_eq!(
            parse_args(strings(&[PILOT_ARG, "--send", "C:/a.txt"])).expect("send parses"),
            StartupOptions::send_to(vec![PathBuf::from("C:/a.txt")])
        );
        assert_eq!(
            parse_args(strings(&[
                PILOT_ARG,
                "--send",
                "C:/中文 目录/报告 一.txt",
                "C:/with space/two files.txt",
                "relative/three.bin",
                "",
            ]))
            .expect("multi-path send parses"),
            StartupOptions::send_to(vec![
                PathBuf::from("C:/中文 目录/报告 一.txt"),
                PathBuf::from("C:/with space/two files.txt"),
                PathBuf::from("relative/three.bin"),
                PathBuf::from(""),
            ])
        );
        for case in [
            vec![PILOT_ARG, "--send"],
            vec![PILOT_ARG, "--send", "C:/a.txt"],
            vec![PILOT_ARG, "--send", "C:/中文 目录/报告 一.txt", "C:/b.txt"],
        ] {
            let args = strings(&case);
            assert!(startup_args_valid(&args), "must accept {case:?}");
            assert!(pilot_args_valid(args), "must accept {case:?}");
        }
    }

    #[test]
    fn send_keeps_every_remaining_argument_as_a_raw_path_even_option_lookalikes() {
        let options = parse_args(strings(&[
            PILOT_ARG,
            "--send",
            "--send",
            "--autostart",
            PILOT_ARG,
            "--send",
            "C:/after/another-send.txt",
        ]))
        .expect("everything after the first --send is a raw path");
        assert_eq!(options.mode, LaunchMode::SendTo);
        assert_eq!(
            options.send_paths,
            vec![
                PathBuf::from("--send"),
                PathBuf::from("--autostart"),
                PathBuf::from(PILOT_ARG),
                PathBuf::from("--send"),
                PathBuf::from("C:/after/another-send.txt"),
            ]
        );
        assert_eq!(
            parse_args(strings(&[PILOT_ARG, "--send", "--send"])).expect("send --send parses"),
            StartupOptions::send_to(vec![PathBuf::from("--send")])
        );
    }

    #[test]
    fn launch_mode_helpers_match_the_parsed_mode() {
        let normal = parse_args(exact_args()).expect("normal mode");
        assert_eq!(normal.mode, LaunchMode::Normal);
        assert!(!normal.mode.is_autostart());
        assert!(!normal.mode.is_sendto());
        assert!(normal.send_paths.is_empty());

        let autostart = parse_args(strings(&[PILOT_ARG, "--autostart"])).expect("autostart mode");
        assert_eq!(autostart.mode, LaunchMode::Autostart);
        assert!(autostart.mode.is_autostart());
        assert!(!autostart.mode.is_sendto());
        assert!(autostart.send_paths.is_empty());

        let sendto = parse_args(strings(&[PILOT_ARG, "--send", "C:/a.txt"])).expect("send-to mode");
        assert_eq!(sendto.mode, LaunchMode::SendTo);
        assert!(sendto.mode.is_sendto());
        assert!(!sendto.mode.is_autostart());
        assert_eq!(sendto.send_paths, vec![PathBuf::from("C:/a.txt")]);
    }

    #[test]
    fn argument_gate_rejects_every_other_form() {
        let rejected: Vec<Vec<&str>> = vec![
            vec![""],
            vec![PILOT_ARG, PILOT_ARG],
            vec![PILOT_ARG, "--autostart", PILOT_ARG],
            vec![PILOT_ARG, "--autostart", "--autostart"],
            vec![PILOT_ARG, "--autostart", "--send"],
            vec![PILOT_ARG, "--autostart", "--send", "C:/a.txt"],
            vec![PILOT_ARG, "--autostart", "C:/Users/test/Desktop/file.txt"],
            vec![PILOT_ARG, "--autostart", ""],
            vec![PILOT_ARG, "--to", "SERIAL"],
            vec![PILOT_ARG, "-v"],
            vec![PILOT_ARG, ""],
            vec![PILOT_ARG, "C:/Users/test/Desktop/file.txt"],
            vec![PILOT_ARG, "--sendx", "C:/a.txt"],
            vec![PILOT_ARG, "--autostart=1"],
            vec![PILOT_ARG, "--autostart "],
            vec!["C:/Users/test/Desktop/file.txt"],
            vec!["--send"],
            vec!["--send", PILOT_ARG],
            vec!["--send", PILOT_ARG, "--send"],
            vec!["--send", "C:/a.txt"],
            vec!["--send", "--send"],
            vec!["--send", "--autostart"],
            vec!["--autostart"],
            vec!["--autostart", PILOT_ARG],
            vec!["--autostart", "--send", "C:/a.txt"],
            vec!["--to", "SERIAL", PILOT_ARG],
            vec!["--cpui-receiver-pilot=1"],
            vec!["--cpui-receiver-pilot-extra"],
            vec!["prefix--cpui-receiver-pilot"],
            vec!["--CPUI-RECEIVER-PILOT"],
            vec!["--cpui-receiver-pilot "],
            vec![" --cpui-receiver-pilot"],
        ];
        for case in rejected {
            let args = strings(&case);
            assert!(
                matches!(
                    parse_args(args.clone()),
                    Err(PilotOpenError::InvalidArguments)
                ),
                "parse_args must reject {case:?}"
            );
            assert!(
                !startup_args_valid(&args),
                "startup_args_valid must reject {case:?}"
            );
            assert!(
                !pilot_args_valid(args),
                "pilot_args_valid must reject {case:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn non_unicode_first_argument_is_rejected_but_non_unicode_send_paths_are_preserved() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        let odd = OsString::from_wide(&[0xD800]);
        assert!(matches!(
            parse_args([odd.clone()]),
            Err(PilotOpenError::InvalidArguments)
        ));
        assert!(!startup_args_valid(&[odd.clone()]));
        assert!(!pilot_args_valid([odd.clone()]));

        let odd_path_wide: Vec<u16> = vec![
            0x0043, 0x003A, 0x005C, 0x4E2D, 0x6587, 0xD800, 0x0020, 0x6A94, 0x4EF6, 0x002E, 0x0074,
            0x0078, 0x0074,
        ];
        let odd_path = OsString::from_wide(&odd_path_wide);
        let options = parse_args(vec![
            OsString::from(PILOT_ARG),
            OsString::from("--send"),
            OsString::from("C:/中文 目录/报告 一.txt"),
            odd_path.clone(),
            OsString::from("C:/with space/a b.txt"),
        ])
        .expect("valid Send-To arguments with non-Unicode path");
        assert_eq!(options.mode, LaunchMode::SendTo);
        assert_eq!(options.send_paths.len(), 3);
        assert_eq!(
            options.send_paths[0],
            PathBuf::from("C:/中文 目录/报告 一.txt")
        );
        assert_eq!(options.send_paths[1].as_os_str(), odd_path.as_os_str());
        assert_eq!(
            options.send_paths[1]
                .as_os_str()
                .encode_wide()
                .collect::<Vec<u16>>(),
            odd_path_wide
        );
        assert_eq!(
            options.send_paths[2],
            PathBuf::from("C:/with space/a b.txt")
        );
    }

    #[test]
    fn invalid_arguments_message_lists_accepted_forms_including_double_click() {
        let text = PilotOpenError::InvalidArguments.to_string();
        for expected in [
            "no arguments (double-click)",
            "--cpui-receiver-pilot",
            "--cpui-receiver-pilot --autostart",
            "--cpui-receiver-pilot --send <path>...",
        ] {
            assert!(
                text.contains(expected),
                "message {text:?} must mention {expected}"
            );
        }
    }

    #[test]
    fn invalid_arguments_refuse_before_probe_guard_or_filesystem() {
        let rejected: Vec<Vec<&str>> = vec![
            vec![PILOT_ARG, "--autostart", "C:/Users/test/Desktop/file.txt"],
            vec![PILOT_ARG, "--sendx", "C:/Users/test/Desktop/file.txt"],
            vec![PILOT_ARG, "--to", "SERIAL"],
            vec![PILOT_ARG, "C:/Users/test/Desktop/file.txt"],
            vec![PILOT_ARG, PILOT_ARG],
            vec!["--send", "C:/Users/test/Desktop/file.txt"],
            vec!["--autostart", PILOT_ARG],
        ];
        for case in rejected {
            let legacy_called = Arc::new(AtomicBool::new(false));
            let guard_called = Arc::new(AtomicBool::new(false));
            let legacy_flag = Arc::clone(&legacy_called);
            let guard_flag = Arc::clone(&guard_called);

            let result = open_with(
                strings(&case),
                Path::new("C:/this/path/must/not/be/touched/app.exe"),
                || {
                    legacy_flag.store(true, Ordering::SeqCst);
                    false
                },
                || {
                    guard_flag.store(true, Ordering::SeqCst);
                    Ok(InstanceGuard::Fake)
                },
            );
            assert!(
                matches!(result, Err(PilotOpenError::InvalidArguments)),
                "must refuse {case:?} with InvalidArguments"
            );
            assert!(
                !legacy_called.load(Ordering::SeqCst),
                "legacy probe must not run for {case:?}"
            );
            assert!(
                !guard_called.load(Ordering::SeqCst),
                "instance guard must not run for {case:?}"
            );
        }
    }

    #[test]
    fn open_records_parsed_startup_options_in_the_profile() {
        let root = TempRoot::new("startup-options");
        let exe_dir = root.dir("install");
        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");

        let normal = fake_open(exact_args(), &exe).expect("open normal trial profile");
        assert_eq!(normal.startup, StartupOptions::normal());
        assert_eq!(normal.startup.mode, LaunchMode::Normal);

        let autostart = fake_open(strings(&[PILOT_ARG, "--autostart"]), &exe)
            .expect("open autostart trial profile");
        assert_eq!(autostart.startup, StartupOptions::autostart());
        assert_eq!(autostart.startup.mode, LaunchMode::Autostart);
        assert!(autostart.startup.send_paths.is_empty());

        let send_paths = vec![
            PathBuf::from("C:/中文 目录/报告 一.txt"),
            PathBuf::from("C:/plain.txt"),
        ];
        let mut args = vec![OsString::from(PILOT_ARG), OsString::from("--send")];
        args.extend(
            send_paths
                .iter()
                .map(|path| path.as_os_str().to_os_string()),
        );
        let sendto = fake_open(args, &exe).expect("open Send-To trial profile");
        assert_eq!(sendto.startup, StartupOptions::send_to(send_paths));
        assert_eq!(sendto.startup.mode, LaunchMode::SendTo);
    }

    #[test]
    fn missing_isolated_config_uses_private_receive_and_tray_off_not_production_config() {
        let root = TempRoot::new("missing");
        let exe_dir = root.dir("install");
        let production_path = exe_dir.join("config.ini");
        let production_receive = root.path().join("production-receive");
        let mut production = Config::default();
        production.port = 4999;
        production.receive_dir = production_receive.clone();
        production.minimize_to_tray = true;
        production.speed_limit_mb = 77;
        production
            .save(&production_path)
            .expect("write fake production config");
        let production_before =
            fs::read(&production_path).expect("snapshot fake production config");

        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");
        fs::write(&exe, b"fake exe placeholder").expect("write fake exe");
        let profile = fake_open(exact_args(), &exe).expect("open isolated trial profile");

        let data_dir = exe_dir.join(DATA_DIR_NAME);
        assert_eq!(profile.data_dir, data_dir);
        assert_eq!(profile.config_path, data_dir.join("config.ini"));
        assert_eq!(profile.log_path, data_dir.join("receiver.log"));
        assert_eq!(profile.log_path(), data_dir.join("receiver.log").as_path());
        assert_eq!(profile.adb_search_dir, exe_dir);
        assert_eq!(profile.startup, StartupOptions::normal());
        assert_eq!(profile.config.receive_dir, data_dir.join("receive"));
        assert_eq!(profile.config.port, 5740);
        assert!(!profile.config.minimize_to_tray);
        assert_eq!(profile.config.speed_limit_mb, 0);
        assert_ne!(profile.config.receive_dir, production_receive);
        assert!(
            !profile.config_path.exists(),
            "open must not silently save defaults"
        );
        assert!(!profile.log_path.exists());
        assert!(profile.data_dir.is_dir());
        assert!(profile.config.receive_dir.is_dir());
        assert!(!production_receive.exists());
        assert_eq!(
            fs::read(&production_path).expect("re-read fake production config"),
            production_before
        );
        let still_production = Config::load(&production_path);
        assert_eq!(still_production.port, 4999);
        assert_eq!(still_production.receive_dir, production_receive);
        assert!(still_production.minimize_to_tray);
    }

    #[test]
    fn existing_isolated_config_is_loaded_without_consulting_sibling_production_config() {
        let root = TempRoot::new("existing");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).expect("create isolated data directory");

        let production_path = exe_dir.join("config.ini");
        let mut production = Config::default();
        production.port = 4999;
        production.receive_dir = root.path().join("production-receive");
        production.minimize_to_tray = true;
        production
            .save(&production_path)
            .expect("write fake production config");
        let production_before = fs::read(&production_path).expect("snapshot production config");

        let isolated_path = data_dir.join("config.ini");
        let custom_receive = data_dir.join("custom-receive");
        let mut isolated = Config::default();
        isolated.port = 6123;
        isolated.receive_dir = custom_receive.clone();
        isolated.minimize_to_tray = true;
        isolated.max_devices = 2;
        isolated.speed_limit_mb = 11;
        isolated
            .save(&isolated_path)
            .expect("write isolated config");
        let isolated_before = fs::read(&isolated_path).expect("snapshot isolated config");
        let existing_log = data_dir.join("receiver.log");
        fs::write(&existing_log, b"isolated log already here").expect("write isolated log");

        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");
        let profile = fake_open(exact_args(), &exe).expect("open existing isolated profile");

        assert_eq!(profile.config_path, isolated_path);
        assert_eq!(profile.log_path, existing_log);
        assert_eq!(profile.config.port, 6123);
        assert_eq!(profile.config.receive_dir, custom_receive);
        assert!(profile.config.minimize_to_tray);
        assert_eq!(profile.config.max_devices, 2);
        assert_eq!(profile.config.speed_limit_mb, 11);
        assert_ne!(profile.config.port, production.port);
        assert_eq!(
            fs::read(&isolated_path).expect("re-read isolated config"),
            isolated_before
        );
        assert_eq!(
            fs::read(&profile.log_path).expect("re-read isolated log"),
            b"isolated log already here"
        );
        assert_eq!(
            fs::read(&production_path).expect("re-read production config"),
            production_before
        );
    }

    #[test]
    fn existing_config_without_isolation_keys_gets_private_receive_and_tray_off() {
        let root = TempRoot::new("partial");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).expect("create isolated data directory");
        let isolated_path = data_dir.join("config.ini");
        fs::write(
            &isolated_path,
            "port = 6234\nspeed_limit = 5\n# tray = 0\n; receive_dir = C:/ignored\nreceive_dir =\n",
        )
        .expect("write partial config");

        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");
        let profile = fake_open(exact_args(), &exe).expect("open partial isolated config");

        assert_eq!(profile.config.port, 6234);
        assert_eq!(profile.config.speed_limit_mb, 5);
        assert_eq!(profile.config.receive_dir, data_dir.join("receive"));
        assert!(!profile.config.minimize_to_tray);
    }

    #[test]
    fn explicit_config_aliases_and_casing_are_preserved() {
        let root = TempRoot::new("aliases");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).expect("create isolated data directory");
        let chosen_receive = root.path().join("chosen-isolated-receive");
        let isolated_path = data_dir.join("config.ini");
        fs::write(
            &isolated_path,
            format!(
                "HOME_DIR = {}\nTRAY = 1\nport = 6300\n",
                chosen_receive.display()
            ),
        )
        .expect("write alias config");

        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");
        let profile = fake_open(exact_args(), &exe).expect("open alias config");
        assert_eq!(profile.config.port, 6300);
        assert_eq!(profile.config.receive_dir, chosen_receive);
        assert!(profile.config.minimize_to_tray);
    }

    #[test]
    fn running_legacy_receiver_refuses_before_instance_guard_or_data_creation() {
        let root = TempRoot::new("legacy");
        let exe_dir = root.dir("install");
        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");
        let guard_called = Arc::new(AtomicBool::new(false));
        let guard_flag = Arc::clone(&guard_called);

        let result = open_with(
            exact_args(),
            &exe,
            || true,
            || {
                guard_flag.store(true, Ordering::SeqCst);
                Ok(InstanceGuard::Fake)
            },
        );
        assert!(matches!(result, Err(PilotOpenError::LegacyReceiverRunning)));
        assert!(!guard_called.load(Ordering::SeqCst));
        assert!(!exe_dir.join(DATA_DIR_NAME).exists());
    }

    #[test]
    fn busy_or_unavailable_trial_guard_refuses_before_data_creation() {
        let root = TempRoot::new("busy");
        let exe_dir = root.dir("install");
        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");

        let result = open_with(
            exact_args(),
            &exe,
            || false,
            || Err(GuardError::AlreadyRunning),
        );
        assert!(matches!(result, Err(PilotOpenError::AlreadyRunning)));
        assert!(!exe_dir.join(DATA_DIR_NAME).exists());

        let result = open_with(
            exact_args(),
            &exe,
            || false,
            || Err(GuardError::Unavailable(5)),
        );
        assert!(matches!(result, Err(PilotOpenError::GuardUnavailable(5))));
        assert!(!exe_dir.join(DATA_DIR_NAME).exists());
    }

    #[cfg(windows)]
    #[test]
    fn trial_named_mutex_is_exclusive_and_released_when_handle_drops() {
        static NEXT_NAME: AtomicU64 = AtomicU64::new(0);
        let sequence = NEXT_NAME.fetch_add(1, Ordering::SeqCst);
        let name = format!(
            r"Local\HybridFileXfer-CPUI-Pilot-test-{}-{}",
            std::process::id(),
            sequence
        );
        let first = NamedMutex::acquire_named(&name).expect("first acquire");
        assert!(matches!(
            NamedMutex::acquire_named(&name),
            Err(GuardError::AlreadyRunning)
        ));
        drop(first);
        let second = NamedMutex::acquire_named(&name).expect("reacquire after last handle drops");
        drop(second);
        let third = NamedMutex::acquire_named(&name).expect("reacquire again");
        drop(third);

        assert!(PILOT_MUTEX_NAME.starts_with(r"Local\"));
        assert_ne!(
            PILOT_MUTEX_NAME,
            r"Local\HybridFileXfer-Receiver-GUI-Instance"
        );
    }

    #[cfg(windows)]
    struct JunctionLink {
        path: PathBuf,
    }

    #[cfg(windows)]
    impl Drop for JunctionLink {
        fn drop(&mut self) {
            let _ = fs::remove_dir(&self.path);
        }
    }

    #[cfg(windows)]
    fn make_junction(link: &Path, target: &Path) -> io::Result<()> {
        let status = Command::new("cmd")
            .arg("/D")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Other,
                "mklink /J failed while preparing a temporary test junction",
            ))
        }
    }

    #[cfg(windows)]
    #[test]
    fn junction_at_cpui_pilot_data_is_refused_without_reading_its_target() {
        let root = TempRoot::new("data-junction");
        let exe_dir = root.dir("install");
        let target_dir = root.dir("production-target");
        let production_path = target_dir.join("config.ini");
        let mut production = Config::default();
        production.port = 4999;
        production.receive_dir = root.path().join("production-receive");
        production.minimize_to_tray = true;
        production
            .save(&production_path)
            .expect("write target sentinel config");
        let production_before = fs::read(&production_path).expect("snapshot target sentinel");

        let link = exe_dir.join(DATA_DIR_NAME);
        make_junction(&link, &target_dir).expect("create test junction");
        let _junction = JunctionLink { path: link.clone() };
        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");

        let result = fake_open(exact_args(), &exe);
        match result {
            Err(PilotOpenError::UnsafePath { path, reason }) => {
                assert_eq!(path, link);
                assert!(reason.contains("reparse"), "reason was {reason}");
            }
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("junction data directory must be refused"),
        }
        assert_eq!(
            fs::read(&production_path).expect("target sentinel still readable"),
            production_before
        );
    }

    #[cfg(windows)]
    #[test]
    fn junction_at_isolated_config_path_is_refused() {
        let root = TempRoot::new("config-junction");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).expect("create data dir");
        let target_dir = root.dir("redirect-target");
        let link = data_dir.join("config.ini");
        make_junction(&link, &target_dir).expect("create config path junction");
        let _junction = JunctionLink { path: link.clone() };
        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");

        let result = fake_open(exact_args(), &exe);
        match result {
            Err(PilotOpenError::UnsafePath { path, reason }) => {
                assert_eq!(path, link);
                assert!(reason.contains("reparse"), "reason was {reason}");
            }
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("junction config path must be refused"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn junction_at_isolated_log_path_is_refused() {
        let root = TempRoot::new("log-junction");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).expect("create data dir");
        let target_dir = root.dir("redirect-target");
        let link = data_dir.join("receiver.log");
        make_junction(&link, &target_dir).expect("create log path junction");
        let _junction = JunctionLink { path: link.clone() };
        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");

        let result = fake_open(exact_args(), &exe);
        match result {
            Err(PilotOpenError::UnsafePath { path, reason }) => {
                assert_eq!(path, link);
                assert!(reason.contains("reparse"), "reason was {reason}");
            }
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("junction log path must be refused"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn hard_linked_isolated_config_is_refused_at_open_without_modifying_target() {
        let root = TempRoot::new("open-config-hardlink");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).expect("create isolated data directory");
        let outside = root.dir("outside-config");
        let target = outside.join("sentinel.ini");
        let sentinel: &[u8] = b"; synthetic hard-link target sentinel\nport = 4999\n";
        fs::write(&target, sentinel).expect("write hard-link target sentinel");
        let link = data_dir.join(CONFIG_FILE_NAME);
        fs::hard_link(&target, &link).expect("create synthetic config hard link");
        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");

        match fake_open(exact_args(), &exe) {
            Err(PilotOpenError::UnsafePath { path, reason }) => {
                assert_eq!(path, link);
                assert!(reason.contains("hard link"), "reason was {reason}");
            }
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("hard-linked config must be refused at open"),
        }
        assert_eq!(fs::read(&target).expect("read target sentinel"), sentinel);
        assert_eq!(fs::read(&link).expect("read linked sentinel"), sentinel);
        assert!(!data_dir.join(RECEIVE_DIR_NAME).exists());
        assert!(!data_dir.join(LOG_FILE_NAME).exists());
    }

    #[cfg(windows)]
    #[test]
    fn hard_linked_isolated_log_is_refused_at_open_without_modifying_target() {
        let root = TempRoot::new("open-log-hardlink");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).expect("create isolated data directory");
        let config_path = data_dir.join(CONFIG_FILE_NAME);
        let config_before: &[u8] = b"# synthetic ordinary isolated config\nport = 6201\n";
        fs::write(&config_path, config_before).expect("write ordinary config fixture");
        let outside = root.dir("outside-log");
        let target = outside.join("sentinel.log");
        let sentinel: &[u8] = b"synthetic hard-link target log\n";
        fs::write(&target, sentinel).expect("write hard-link target sentinel");
        let link = data_dir.join(LOG_FILE_NAME);
        fs::hard_link(&target, &link).expect("create synthetic log hard link");
        let exe = exe_dir.join("HybridFileXfer-Receiver-cpui-pilot.exe");

        match fake_open(exact_args(), &exe) {
            Err(PilotOpenError::UnsafePath { path, reason }) => {
                assert_eq!(path, link);
                assert!(reason.contains("hard link"), "reason was {reason}");
            }
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("hard-linked log must be refused at open"),
        }
        assert_eq!(fs::read(&target).expect("read target sentinel"), sentinel);
        assert_eq!(fs::read(&link).expect("read linked sentinel"), sentinel);
        assert_eq!(
            fs::read(&config_path).expect("read ordinary config fixture"),
            config_before
        );
        assert!(!data_dir.join(RECEIVE_DIR_NAME).exists());
    }

    #[cfg(windows)]
    #[test]
    fn save_refuses_any_target_but_exact_isolated_config_path() {
        let root = TempRoot::new("save-wrong-path");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).expect("create isolated data directory");
        let expected = data_dir.join(CONFIG_FILE_NAME);
        let expected_before: &[u8] = b"synthetic isolated config sentinel\n";
        fs::write(&expected, expected_before).expect("write isolated sentinel");
        let production = exe_dir.join(CONFIG_FILE_NAME);
        let production_before: &[u8] = b"synthetic production sentinel\n";
        fs::write(&production, production_before).expect("write production sibling sentinel");
        let other_isolated = data_dir.join("other.ini");
        let other_before: &[u8] = b"synthetic other sentinel\n";
        fs::write(&other_isolated, other_before).expect("write other sentinel");
        let other_exe_candidate = root.path().join(DATA_DIR_NAME).join(CONFIG_FILE_NAME);

        let mut config = Config::default();
        config.port = 6401;
        config.receive_dir = data_dir.join(RECEIVE_DIR_NAME);
        config.minimize_to_tray = false;

        let wrong_paths = [
            (production.clone(), "production sibling"),
            (other_isolated.clone(), "other file name"),
            (other_exe_candidate.clone(), "other exe directory"),
            (
                data_dir
                    .join("..")
                    .join(DATA_DIR_NAME)
                    .join(CONFIG_FILE_NAME),
                "non-exact dot-dot spelling",
            ),
        ];
        for (path, label) in wrong_paths {
            let error = save_isolated_config(&exe_dir, &path, &config)
                .expect_err("non-exact save target must be refused");
            assert_eq!(
                error.kind(),
                io::ErrorKind::PermissionDenied,
                "{label}: {error}"
            );
            assert!(error.to_string().contains("exactly"), "{label}: {error}");
        }
        assert_eq!(
            fs::read(&expected).expect("re-read isolated sentinel"),
            expected_before
        );
        assert_eq!(
            fs::read(&production).expect("re-read production sentinel"),
            production_before
        );
        assert_eq!(
            fs::read(&other_isolated).expect("re-read other sentinel"),
            other_before
        );
        assert!(!other_exe_candidate.exists());
        let mut install_entries: Vec<_> = fs::read_dir(&exe_dir)
            .expect("list synthetic install directory")
            .map(|entry| entry.expect("read install entry").file_name())
            .collect();
        install_entries.sort();
        assert_eq!(
            install_entries,
            vec![
                OsString::from(CONFIG_FILE_NAME),
                OsString::from(DATA_DIR_NAME)
            ]
        );
        let mut data_entries: Vec<_> = fs::read_dir(&data_dir)
            .expect("list synthetic data directory")
            .map(|entry| entry.expect("read data entry").file_name())
            .collect();
        data_entries.sort();
        assert_eq!(
            data_entries,
            vec![
                OsString::from(CONFIG_FILE_NAME),
                OsString::from("other.ini")
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn save_refuses_missing_data_directory_without_creating_anything() {
        let root = TempRoot::new("save-missing-data");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        let config_path = data_dir.join(CONFIG_FILE_NAME);
        let mut config = Config::default();
        config.port = 6402;
        config.receive_dir = data_dir.join(RECEIVE_DIR_NAME);
        config.minimize_to_tray = false;

        let error = save_isolated_config(&exe_dir, &config_path, &config)
            .expect_err("save must require an existing data directory");
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert!(error.to_string().contains(DATA_DIR_NAME), "{error}");
        assert!(!data_dir.exists());
        assert_eq!(
            fs::read_dir(&exe_dir)
                .expect("list synthetic install directory")
                .count(),
            0,
            "the refusing guard must not create files or directories"
        );
    }

    #[cfg(windows)]
    #[test]
    fn save_refuses_non_directory_data_path_without_modifying_it() {
        let root = TempRoot::new("save-file-as-data");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        let blocker: &[u8] = b"synthetic file occupying the data directory name\n";
        fs::write(&data_dir, blocker).expect("write blocking regular file");
        let config_path = data_dir.join(CONFIG_FILE_NAME);
        let mut config = Config::default();
        config.port = 6403;
        config.receive_dir = data_dir.join(RECEIVE_DIR_NAME);
        config.minimize_to_tray = false;

        let error = save_isolated_config(&exe_dir, &config_path, &config)
            .expect_err("a regular file at cpui-pilot-data must be refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        assert!(error.to_string().contains("not a directory"), "{error}");
        assert_eq!(fs::read(&data_dir).expect("re-read blocking file"), blocker);
        assert!(!config_path.exists());
        let entries: Vec<_> = fs::read_dir(&exe_dir)
            .expect("list synthetic install directory")
            .map(|entry| entry.expect("read install entry").file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from(DATA_DIR_NAME)]);
    }

    #[cfg(windows)]
    #[test]
    fn save_refuses_junction_data_dir_without_touching_redirect_target() {
        let root = TempRoot::new("save-data-junction");
        let exe_dir = root.dir("install");
        let outside = root.dir("outside-data");
        let target_config = outside.join(CONFIG_FILE_NAME);
        let sentinel: &[u8] = b"synthetic redirect target sentinel\n";
        fs::write(&target_config, sentinel).expect("write redirect target sentinel");
        let link = exe_dir.join(DATA_DIR_NAME);
        make_junction(&link, &outside).expect("create data junction");
        let _junction = JunctionLink { path: link.clone() };
        let config_path = link.join(CONFIG_FILE_NAME);
        let mut config = Config::default();
        config.port = 6404;
        config.receive_dir = link.join(RECEIVE_DIR_NAME);
        config.minimize_to_tray = false;

        let error = save_isolated_config(&exe_dir, &config_path, &config)
            .expect_err("junction data directory must be refused at save");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        assert!(error.to_string().contains("reparse"), "{error}");
        assert_eq!(
            fs::read(&target_config).expect("read redirect target sentinel"),
            sentinel
        );
        let outside_entries: Vec<_> = fs::read_dir(&outside)
            .expect("list synthetic redirect target")
            .map(|entry| entry.expect("read redirect target entry").file_name())
            .collect();
        assert_eq!(outside_entries, vec![OsString::from(CONFIG_FILE_NAME)]);
        assert!(!outside.join(RECEIVE_DIR_NAME).exists());
    }

    #[cfg(windows)]
    #[test]
    fn save_refuses_hard_linked_config_and_leaves_both_links_unchanged() {
        let root = TempRoot::new("save-config-hardlink");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).expect("create isolated data directory");
        let outside = root.dir("outside-config");
        let target = outside.join("sentinel.ini");
        let sentinel: &[u8] = b"synthetic hard-link target sentinel\nport = 4999\n";
        fs::write(&target, sentinel).expect("write hard-link target sentinel");
        let config_path = data_dir.join(CONFIG_FILE_NAME);
        fs::hard_link(&target, &config_path).expect("create synthetic config hard link");
        let mut config = Config::default();
        config.port = 6405;
        config.receive_dir = data_dir.join(RECEIVE_DIR_NAME);
        config.minimize_to_tray = false;

        let error = save_isolated_config(&exe_dir, &config_path, &config)
            .expect_err("hard-linked config must be refused at save");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        assert!(error.to_string().contains("hard link"), "{error}");
        assert_eq!(fs::read(&target).expect("read target sentinel"), sentinel);
        assert_eq!(
            fs::read(&config_path).expect("read linked sentinel"),
            sentinel
        );
        let data_entries: Vec<_> = fs::read_dir(&data_dir)
            .expect("list synthetic data directory")
            .map(|entry| entry.expect("read data entry").file_name())
            .collect();
        assert_eq!(data_entries, vec![OsString::from(CONFIG_FILE_NAME)]);
        assert!(!data_dir.join(RECEIVE_DIR_NAME).exists());
    }

    #[cfg(windows)]
    #[test]
    fn save_refuses_junction_config_and_preserves_redirect_target() {
        let root = TempRoot::new("save-config-junction");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).expect("create isolated data directory");
        let outside = root.dir("outside-config-target");
        let target_config = outside.join(CONFIG_FILE_NAME);
        let sentinel: &[u8] = b"synthetic config redirect target sentinel\n";
        fs::write(&target_config, sentinel).expect("write redirect target sentinel");
        let link = data_dir.join(CONFIG_FILE_NAME);
        make_junction(&link, &outside).expect("create config junction");
        let _junction = JunctionLink { path: link.clone() };
        let mut config = Config::default();
        config.port = 6406;
        config.receive_dir = data_dir.join(RECEIVE_DIR_NAME);
        config.minimize_to_tray = false;

        let error = save_isolated_config(&exe_dir, &link, &config)
            .expect_err("reparse-point config must be refused at save");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        assert!(error.to_string().contains("reparse"), "{error}");
        assert_eq!(
            fs::read(&target_config).expect("read redirect target sentinel"),
            sentinel
        );
        let outside_entries: Vec<_> = fs::read_dir(&outside)
            .expect("list synthetic redirect target")
            .map(|entry| entry.expect("read redirect target entry").file_name())
            .collect();
        assert_eq!(outside_entries, vec![OsString::from(CONFIG_FILE_NAME)]);
        assert!(!data_dir.join(RECEIVE_DIR_NAME).exists());
    }

    #[cfg(windows)]
    #[test]
    fn save_refuses_directory_occupying_config_name_without_modifying_it() {
        let root = TempRoot::new("save-config-directory");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).expect("create isolated data directory");
        let config_path = data_dir.join(CONFIG_FILE_NAME);
        fs::create_dir(&config_path).expect("create directory occupying config name");
        let marker = config_path.join("synthetic-marker.txt");
        let marker_before: &[u8] = b"synthetic directory marker must remain\n";
        fs::write(&marker, marker_before).expect("write synthetic directory marker");
        let mut config = Config::default();
        config.port = 6407;
        config.receive_dir = data_dir.join(RECEIVE_DIR_NAME);
        config.minimize_to_tray = false;

        let error = save_isolated_config(&exe_dir, &config_path, &config)
            .expect_err("directory occupying config.ini must be refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        assert!(error.to_string().contains("not a regular file"), "{error}");
        assert!(config_path.is_dir());
        assert_eq!(
            fs::read(&marker).expect("read directory marker"),
            marker_before
        );
        assert!(!data_dir.join(RECEIVE_DIR_NAME).exists());
    }

    #[cfg(windows)]
    #[test]
    fn save_isolated_config_writes_only_config_in_original_format_on_each_save() {
        let root = TempRoot::new("save-success");
        let exe_dir = root.dir("install");
        let data_dir = exe_dir.join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).expect("create isolated data directory");
        let config_path = data_dir.join(CONFIG_FILE_NAME);
        let log_path = data_dir.join(LOG_FILE_NAME);
        let baseline_root = TempRoot::new("save-baseline");
        let baseline_path = baseline_root.path().join(CONFIG_FILE_NAME);

        let mut config = Config::default();
        config.receive_dir = data_dir.join(RECEIVE_DIR_NAME);
        config.port = 6410;
        config.minimize_to_tray = false;
        config.max_devices = 4;
        config.speed_limit_mb = 37;
        config.device = Some("SYNTHETIC-SERIAL".to_owned());
        config.sendto = true;
        config.theme_mode = 2;
        config.use_system_accent = true;
        config.xfer_win_pos = Some((-12, 34));
        config
            .device_speed_limits
            .insert("SYNTHETIC-DEVICE".to_owned(), 0);
        config
            .device_speed_limits
            .insert("SECOND-DEVICE".to_owned(), 25);

        config
            .save(&baseline_path)
            .expect("write synthetic reference with original Config::save");
        save_isolated_config(&exe_dir, &config_path, &config)
            .expect("first guarded save may create missing isolated config");
        let first = fs::read(&config_path).expect("read first guarded save");
        assert_eq!(
            first,
            fs::read(&baseline_path).expect("read first reference Config::save output")
        );
        let loaded = Config::load(&config_path);
        assert_eq!(loaded.receive_dir, config.receive_dir);
        assert_eq!(loaded.port, config.port);
        assert_eq!(loaded.minimize_to_tray, config.minimize_to_tray);
        assert_eq!(loaded.max_devices, config.max_devices);
        assert_eq!(loaded.speed_limit_mb, config.speed_limit_mb);
        assert_eq!(loaded.device, config.device);
        assert_eq!(loaded.sendto, config.sendto);
        assert_eq!(loaded.theme_mode, config.theme_mode);
        assert_eq!(loaded.use_system_accent, config.use_system_accent);
        assert_eq!(loaded.xfer_win_pos, config.xfer_win_pos);
        assert_eq!(loaded.device_speed_limits, config.device_speed_limits);
        assert!(!log_path.exists(), "config save must not create a log");
        assert!(!exe_dir.join(CONFIG_FILE_NAME).exists());
        assert!(!data_dir.join(RECEIVE_DIR_NAME).exists());
        let mut first_entries: Vec<_> = fs::read_dir(&data_dir)
            .expect("list synthetic data directory")
            .map(|entry| entry.expect("read data entry").file_name())
            .collect();
        first_entries.sort();
        assert_eq!(first_entries, vec![OsString::from(CONFIG_FILE_NAME)]);

        let log_before: &[u8] = b"synthetic existing log that config save must leave alone\n";
        fs::write(&log_path, log_before).expect("write synthetic log fixture");
        let mut updated = config.clone();
        updated.port = 6411;
        updated.minimize_to_tray = true;
        updated.speed_limit_mb = 0;
        updated.xfer_win_pos = None;
        updated.device_speed_limits.clear();
        updated
            .device_speed_limits
            .insert("THIRD-DEVICE".to_owned(), 64);
        updated
            .save(&baseline_path)
            .expect("overwrite synthetic reference with original Config::save");
        save_isolated_config(&exe_dir, &config_path, &updated)
            .expect("second guarded save must accept an ordinary existing config");
        let second = fs::read(&config_path).expect("read second guarded save");
        assert_ne!(first, second);
        assert_eq!(
            second,
            fs::read(&baseline_path).expect("read updated reference Config::save output")
        );
        assert_eq!(Config::load(&config_path).port, 6411);
        assert_eq!(
            fs::read(&log_path).expect("read synthetic log fixture"),
            log_before
        );
        let mut second_entries: Vec<_> = fs::read_dir(&data_dir)
            .expect("list synthetic data directory after second save")
            .map(|entry| entry.expect("read data entry").file_name())
            .collect();
        second_entries.sort();
        assert_eq!(
            second_entries,
            vec![
                OsString::from(CONFIG_FILE_NAME),
                OsString::from(LOG_FILE_NAME)
            ]
        );
        let install_entries: Vec<_> = fs::read_dir(&exe_dir)
            .expect("list synthetic install directory")
            .map(|entry| entry.expect("read install entry").file_name())
            .collect();
        assert_eq!(install_entries, vec![OsString::from(DATA_DIR_NAME)]);
    }

    #[cfg(feature = "formal-release")]
    #[test]
    fn formal_parse_accepts_send_to_target_and_keeps_paths_verbatim() {
        let options = parse_args(strings(&[
            "--send-to",
            "192.168.3.123:5740",
            "C:/中文 目录/报告 一.txt",
            "--send-to",
            "relative.bin",
        ]))
        .expect("formal --send-to parses");
        assert_eq!(options.mode, LaunchMode::SendTo);
        assert_eq!(options.send_target.as_deref(), Some("192.168.3.123:5740"));
        assert_eq!(
            options.send_paths,
            vec![
                PathBuf::from("C:/中文 目录/报告 一.txt"),
                PathBuf::from("--send-to"),
                PathBuf::from("relative.bin"),
            ]
        );
        // ADB mdns serial with dots/dashes and the no-device marker stay exact.
        for target in [
            "adb-HUHES8F6TO5X69H6-B3IqnS._adb-tls-connect._tcp",
            "a6eb08a5",
            "__no_device__",
        ] {
            let parsed = parse_args(strings(&["--send-to", target])).unwrap();
            assert_eq!(parsed.send_target.as_deref(), Some(target));
            assert!(parsed.send_paths.is_empty());
        }
        for bad in [
            vec!["--send-to"],
            vec!["--send-to", ""],
            vec!["--send-to", "   ", "C:/a.txt"],
            vec!["--send-to", "a\nb", "C:/a.txt"],
            vec!["--send-to", "a\0b"],
        ] {
            assert!(
                parse_args(strings(&bad)).is_err(),
                "must reject malformed --send-to: {bad:?}"
            );
        }
        let legacy = parse_args(strings(&["--send", "C:/a.txt"])).unwrap();
        assert_eq!(legacy.send_target, None);
        assert_eq!(legacy.send_paths, vec![PathBuf::from("C:/a.txt")]);
        let auto = parse_args(strings(&["--autostart"])).unwrap();
        assert_eq!(auto, StartupOptions::autostart());
    }
}
