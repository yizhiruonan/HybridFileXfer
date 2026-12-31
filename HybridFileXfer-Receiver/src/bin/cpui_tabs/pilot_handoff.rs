//! Bounded same-user local handoff from a second CPUI SendTo launch to the
//! instance that already owns the trial mutex.
//!
//! The server is a private local named pipe created only after the trial's
//! single-instance mutex has been acquired. A second `--send` process connects,
//! sends the selected paths verbatim (UTF-16 code units, original OsString bits)
//! and waits for an application-level ACK before exiting. The running instance
//! only receives paths for an inert Choose draft; nothing here opens files,
//! selects a device, enqueues, sends or deletes anything.

#![cfg(windows)]

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, WaitNamedPipeW, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};

/// Pipe shared by the single running CPUI trial and its short-lived SendTo
/// second process. Only valid while the trial instance mutex is held.
#[cfg(feature = "formal-release")]
pub(super) const PIPE_NAME: &str = r"\\.\pipe\HybridFileXfer-Receiver-Handoff";
#[cfg(not(feature = "formal-release"))]
pub(super) const PIPE_NAME: &str = r"\\.\pipe\HybridFileXfer-CPUI-Pilot-Handoff";

const MAGIC: &[u8; 8] = b"HFXCPUI1";
/// Formal direct-device form: a UTF-8 route key precedes the unchanged path body.
const MAGIC_TARGET: &[u8; 8] = b"HFXCPUI2";
const HEADER_LEN: usize = 12;
const MAX_TARGET_BYTES: usize = 2048;
const MAX_ITEMS: usize = 4096;
const MAX_PATH_UNITS: usize = 32_767;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const CLIENT_RETRY_BUDGET: Duration = Duration::from_millis(2000);
const POKE_BUDGET: Duration = Duration::from_millis(350);

struct Shared {
    stop: AtomicBool,
    waker: Mutex<Option<cpui::Waker>>,
}

impl Shared {
    fn wake(&self) {
        let waker = lock(&self.waker).clone();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Running server for this process. Dropping it unblocks the worker and joins
/// it without touching UI state, files, the registry or any pending send.
pub(super) struct HandoffServer {
    name: String,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl HandoffServer {
    /// Store (or update) the CPUI waker used to wake hidden main windows after
    /// a message is queued. The waker is invoked without holding any lock.
    pub(super) fn set_waker(&self, waker: cpui::Waker) {
        *lock(&self.shared.waker) = Some(waker);
    }
}

impl Drop for HandoffServer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // A short client connection wakes a worker blocked in ConnectNamedPipe;
        // the worker observes stop before reading a request and exits.
        let _ = poke(&self.name, POKE_BUDGET);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Start the fixed trial handoff server after the instance mutex is held.
/// One admitted SendTo handoff. `target = Some(key)` asks the running app to
/// send directly to that exact connected session; `None` keeps the legacy
/// picker flow (or focus-only when `paths` is empty).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HandoffRequest {
    pub(super) target: Option<String>,
    pub(super) paths: Vec<PathBuf>,
}

pub(super) fn start_server() -> io::Result<(HandoffServer, Receiver<HandoffRequest>)> {
    start_server_at(PIPE_NAME)
}

fn start_server_at(name: &str) -> io::Result<(HandoffServer, Receiver<HandoffRequest>)> {
    let first = create_pipe(name)?;
    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false),
        waker: Mutex::new(None),
    });
    let (sender, receiver) = mpsc::channel();
    let worker_shared = Arc::clone(&shared);
    let owned_name = name.to_owned();
    let first_raw = first as usize;
    let worker = thread::Builder::new()
        .name("hfx-cpui-pilot-handoff".to_owned())
        .spawn(move || {
            worker_main(first_raw as HANDLE, worker_shared, sender);
        });
    let worker = match worker {
        Ok(worker) => worker,
        Err(error) => {
            unsafe {
                let _ = CloseHandle(first_raw as HANDLE);
            }
            return Err(error);
        }
    };
    Ok((
        HandoffServer {
            name: owned_name,
            shared,
            worker: Some(worker),
        },
        receiver,
    ))
}

fn create_pipe(name: &str) -> io::Result<HANDLE> {
    let wide_name = wide(name);
    let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    let handle = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            mode,
            1,
            4096,
            4096,
            0,
            ptr::null(),
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(handle)
    }
}

fn worker_main(handle: HANDLE, shared: Arc<Shared>, sender: Sender<HandoffRequest>) {
    loop {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        let connected = unsafe { ConnectNamedPipe(handle, ptr::null_mut()) };
        if connected == 0 {
            let error = unsafe { GetLastError() };
            if error != ERROR_PIPE_CONNECTED {
                // A stop poke can make the pending connection fail; either way
                // no request is accepted after stop, and a broken handle exits.
                break;
            }
        }
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        let request = read_request(handle);
        let ack = match request {
            Ok(request) => {
                if sender.send(request).is_ok() {
                    shared.wake();
                    b'1'
                } else {
                    b'0'
                }
            }
            Err(_) => b'0',
        };
        let _ = write_all_handle(handle, &[ack]);
        let _ = unsafe { FlushFileBuffers(handle) };
        let _ = unsafe { DisconnectNamedPipe(handle) };
    }
    unsafe {
        let _ = CloseHandle(handle);
    }
}

/// Connect to the already-running CPUI trial and deliver the exact paths. An
/// empty slice is valid and asks the running app only to show its main window.
pub(super) fn deliver(paths: &[PathBuf]) -> Result<(), String> {
    deliver_request(None, paths)
}

/// Deliver paths to an optional exact direct-send target. Existing focus/legacy
/// requests keep the original wire form; targeted requests use HFXCPUI2.
pub(super) fn deliver_request(target: Option<&str>, paths: &[PathBuf]) -> Result<(), String> {
    deliver_with_target_budget(PIPE_NAME, target, paths, CLIENT_RETRY_BUDGET)
}

#[cfg(test)]
fn deliver_to(name: &str, paths: &[PathBuf]) -> Result<(), String> {
    deliver_with_target_budget(name, None, paths, CLIENT_RETRY_BUDGET)
}

#[cfg(test)]
fn deliver_target_to(name: &str, target: &str, paths: &[PathBuf]) -> Result<(), String> {
    deliver_with_target_budget(name, Some(target), paths, CLIENT_RETRY_BUDGET)
}

#[cfg(test)]
fn deliver_with_budget(name: &str, paths: &[PathBuf], budget: Duration) -> Result<(), String> {
    deliver_with_target_budget(name, None, paths, budget)
}

fn deliver_with_target_budget(
    name: &str,
    target: Option<&str>,
    paths: &[PathBuf],
    budget: Duration,
) -> Result<(), String> {
    let payload = encode_request_with_target(target, paths)?;
    let handle = open_client(name, budget)?;
    let result = (|| -> Result<(), String> {
        write_all_handle(handle, &payload).map_err(|error| format!("发送文件列表失败：{error}"))?;
        let mut ack = [0u8; 1];
        read_exact_handle(handle, &mut ack)
            .map_err(|error| format!("等待 CPUI 确认失败：{error}"))?;
        if ack[0] == b'1' {
            Ok(())
        } else {
            Err("已运行的 CPUI 试用拒绝了本次文件投递".to_owned())
        }
    })();
    unsafe {
        let _ = CloseHandle(handle);
    }
    result
}

fn error_text(error: io::Error) -> String {
    format!("{error}（Win32 {}）", error.raw_os_error().unwrap_or(0))
}

fn open_client(name: &str, budget: Duration) -> Result<HANDLE, String> {
    let wide_name = wide(name);
    let deadline = Instant::now() + budget;
    loop {
        let handle = unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            )
        };
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
            return Ok(handle);
        }
        let error = io::Error::last_os_error();
        let code = error.raw_os_error().unwrap_or(0) as u32;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if (code == ERROR_PIPE_BUSY || code == ERROR_FILE_NOT_FOUND) && !remaining.is_zero() {
            if code == ERROR_PIPE_BUSY {
                let wait_ms = remaining.min(Duration::from_millis(200)).as_millis() as u32;
                let _ = unsafe { WaitNamedPipeW(wide_name.as_ptr(), wait_ms.max(1)) };
            } else {
                thread::sleep(Duration::from_millis(15).min(remaining));
            }
            continue;
        }
        return Err(format!(
            "无法连接到已运行的 CPUI 试用：{}",
            error_text(error)
        ));
    }
}

fn poke(name: &str, budget: Duration) -> Result<(), String> {
    let handle = open_client(name, budget)?;
    unsafe {
        let _ = CloseHandle(handle);
    }
    Ok(())
}

fn read_exact_handle(handle: HANDLE, mut buffer: &mut [u8]) -> io::Result<()> {
    while !buffer.is_empty() {
        let mut read: u32 = 0;
        let ok = unsafe {
            ReadFile(
                handle,
                buffer.as_mut_ptr(),
                buffer.len().min(u32::MAX as usize) as u32,
                &mut read,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "命名管道连接已关闭",
            ));
        }
        let consumed = read as usize;
        buffer = &mut buffer[consumed..];
    }
    Ok(())
}

fn write_all_handle(handle: HANDLE, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let mut written: u32 = 0;
        let ok = unsafe {
            WriteFile(
                handle,
                bytes.as_ptr(),
                bytes.len().min(u32::MAX as usize) as u32,
                &mut written,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "命名管道写入 0 字节",
            ));
        }
        bytes = &bytes[written as usize..];
    }
    Ok(())
}

fn read_request(handle: HANDLE) -> Result<HandoffRequest, String> {
    let mut header = [0u8; HEADER_LEN];
    read_exact_handle(handle, &mut header).map_err(|error| error.to_string())?;
    let magic = &header[..8];
    if magic != MAGIC && magic != MAGIC_TARGET {
        return Err("投递消息魔数无效".to_owned());
    }
    let body_len = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    if body_len > MAX_BODY_BYTES {
        return Err("投递消息超过长度上限".to_owned());
    }
    let mut body = vec![0u8; body_len];
    read_exact_handle(handle, &mut body).map_err(|error| error.to_string())?;
    decode_message_parts(magic, &body)
}

fn encode_request(paths: &[PathBuf]) -> Result<Vec<u8>, String> {
    encode_request_with_target(None, paths)
}

fn encode_request_with_target(target: Option<&str>, paths: &[PathBuf]) -> Result<Vec<u8>, String> {
    let (magic, target_prefix) = match target {
        Some(text) => {
            if text.trim().is_empty() || text.chars().any(|ch| ch.is_control()) {
                return Err("投递目标设备无效".to_owned());
            }
            let bytes = text.as_bytes();
            if bytes.len() > MAX_TARGET_BYTES {
                return Err("投递目标设备名称过长".to_owned());
            }
            let mut prefix = Vec::with_capacity(4 + bytes.len());
            prefix.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            prefix.extend_from_slice(bytes);
            (MAGIC_TARGET, prefix)
        }
        None => (MAGIC, Vec::new()),
    };
    let body = encode_paths_body(paths)?;
    let total_body = target_prefix
        .len()
        .checked_add(body.len())
        .ok_or("投递消息过长")?;
    if total_body > MAX_BODY_BYTES {
        return Err("投递路径总长度超过上限".to_owned());
    }
    let mut message = Vec::with_capacity(HEADER_LEN + total_body);
    message.extend_from_slice(magic);
    message.extend_from_slice(&(total_body as u32).to_le_bytes());
    message.extend_from_slice(&target_prefix);
    message.extend_from_slice(&body);
    Ok(message)
}

fn encode_paths_body(paths: &[PathBuf]) -> Result<Vec<u8>, String> {
    if paths.len() > MAX_ITEMS {
        return Err(format!(
            "一次投递的文件过多（{}，上限 {MAX_ITEMS}）",
            paths.len()
        ));
    }
    let mut body = Vec::with_capacity(4 + paths.len() * 16);
    body.extend_from_slice(&(paths.len() as u32).to_le_bytes());
    for path in paths {
        let units: Vec<u16> = path.as_os_str().encode_wide().collect();
        if units.is_empty() {
            return Err("投递路径为空".to_owned());
        }
        if units.len() > MAX_PATH_UNITS {
            return Err(format!(
                "投递路径过长（{} 单元，上限 {MAX_PATH_UNITS}）",
                units.len()
            ));
        }
        let addition = 4usize
            .checked_add(units.len().checked_mul(2).ok_or("投递消息过长")?)
            .ok_or("投递消息过长")?;
        let new_len = body.len().checked_add(addition).ok_or("投递消息过长")?;
        if new_len - 4 > MAX_BODY_BYTES {
            return Err("投递路径总长度超过上限".to_owned());
        }
        body.extend_from_slice(&(units.len() as u32).to_le_bytes());
        for unit in units {
            body.extend_from_slice(&unit.to_le_bytes());
        }
    }
    Ok(body)
}

fn decode_message(message: &[u8]) -> Result<HandoffRequest, String> {
    if message.len() < HEADER_LEN {
        return Err("投递消息头部不完整".to_owned());
    }
    let magic = &message[..8];
    if magic != MAGIC && magic != MAGIC_TARGET {
        return Err("投递消息魔数无效".to_owned());
    }
    let body_len = u32::from_le_bytes(message[8..12].try_into().unwrap()) as usize;
    if body_len > MAX_BODY_BYTES {
        return Err("投递消息超过长度上限".to_owned());
    }
    if message.len() != HEADER_LEN + body_len {
        return Err("投递消息长度与声明不一致".to_owned());
    }
    decode_message_parts(magic, &message[HEADER_LEN..])
}

fn decode_message_parts(magic: &[u8], body: &[u8]) -> Result<HandoffRequest, String> {
    if magic == MAGIC {
        return Ok(HandoffRequest {
            target: None,
            paths: decode_body(body)?,
        });
    }
    if body.len() < 4 {
        return Err("投递消息缺少目标设备长度".to_owned());
    }
    let target_len = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
    if target_len == 0 || target_len > MAX_TARGET_BYTES {
        return Err("投递目标设备长度无效".to_owned());
    }
    if body.len() < 4 + target_len {
        return Err("投递目标设备数据不完整".to_owned());
    }
    let target = std::str::from_utf8(&body[4..4 + target_len])
        .map_err(|_| "投递目标设备不是有效 UTF-8".to_owned())?
        .to_string();
    if target.trim().is_empty() || target.chars().any(|ch| ch.is_control()) {
        return Err("投递目标设备无效".to_owned());
    }
    Ok(HandoffRequest {
        target: Some(target),
        paths: decode_body(&body[4 + target_len..])?,
    })
}

#[cfg(test)]
fn decode_request(message: &[u8]) -> Result<Vec<PathBuf>, String> {
    if message.len() < HEADER_LEN {
        return Err("投递消息头部不完整".to_owned());
    }
    if &message[..8] != MAGIC {
        return Err("投递消息魔数无效".to_owned());
    }
    let body_len = u32::from_le_bytes(message[8..12].try_into().unwrap()) as usize;
    if body_len > MAX_BODY_BYTES {
        return Err("投递消息超过长度上限".to_owned());
    }
    if message.len() != HEADER_LEN + body_len {
        return Err("投递消息长度与声明不一致".to_owned());
    }
    decode_body(&message[HEADER_LEN..])
}

#[cfg(test)]
fn decode_request_any(message: &[u8]) -> Result<HandoffRequest, String> {
    decode_message(message)
}

fn decode_body(body: &[u8]) -> Result<Vec<PathBuf>, String> {
    if body.len() < 4 {
        return Err("投递消息缺少路径数量".to_owned());
    }
    let count = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
    if count > MAX_ITEMS {
        return Err("投递消息的文件数量超过上限".to_owned());
    }
    let mut cursor = 4usize;
    let mut paths = Vec::with_capacity(count);
    for _ in 0..count {
        if body.len().saturating_sub(cursor) < 4 {
            return Err("投递消息中的路径长度字段不完整".to_owned());
        }
        let units = u32::from_le_bytes(body[cursor..cursor + 4].try_into().unwrap()) as usize;
        cursor += 4;
        if units == 0 {
            return Err("投递消息包含空路径".to_owned());
        }
        if units > MAX_PATH_UNITS {
            return Err("投递消息中的路径超过长度上限".to_owned());
        }
        let bytes = units.checked_mul(2).ok_or("投递消息中的路径长度溢出")?;
        if body.len().saturating_sub(cursor) < bytes {
            return Err("投递消息中的路径数据不完整".to_owned());
        }
        let mut wide_path = Vec::with_capacity(units);
        for pair in body[cursor..cursor + bytes].chunks_exact(2) {
            wide_path.push(u16::from_le_bytes([pair[0], pair[1]]));
        }
        cursor += bytes;
        paths.push(PathBuf::from(OsString::from_wide(&wide_path)));
    }
    if cursor != body.len() {
        return Err("投递消息包含尾随垃圾数据".to_owned());
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static NEXT_PIPE: AtomicU64 = AtomicU64::new(0);

    fn unique_pipe(test: &str) -> String {
        format!(
            r"\\.\pipe\HybridFileXfer-CPUI-Pilot-Handoff-Test-{}-{}-{}",
            std::process::id(),
            test,
            NEXT_PIPE.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn sample_paths() -> Vec<PathBuf> {
        vec![
            PathBuf::from(r"C:\用户\报告 一.txt"),
            PathBuf::from(r"D:\folder with spaces\二.dat"),
        ]
    }

    #[test]
    fn handoff_protocol_roundtrips_exact_paths_and_empty_focus_request() {
        let paths = sample_paths();
        let encoded = encode_request(&paths).expect("encode paths");
        assert_eq!(decode_request(&encoded).expect("decode paths"), paths);
        let empty = encode_request(&[]).expect("encode empty");
        assert_eq!(
            decode_request(&empty).expect("decode empty"),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn targeted_handoff_roundtrips_route_key_and_paths_verbatim() {
        let paths = sample_paths();
        let key = "adb-HUHES8F6TO5X69H6-B3IqnS._adb-tls-connect._tcp";
        let encoded = encode_request_with_target(Some(key), &paths).expect("encode target");
        assert_eq!(&encoded[..8], MAGIC_TARGET);
        let decoded = decode_request_any(&encoded).expect("decode target");
        assert_eq!(decoded.target.as_deref(), Some(key));
        assert_eq!(decoded.paths, paths);
        // A LAN ip:port key and zero paths still decode as an explicit target.
        let lan = encode_request_with_target(Some("192.168.3.123:5740"), &[]).unwrap();
        let decoded = decode_request_any(&lan).unwrap();
        assert_eq!(decoded.target.as_deref(), Some("192.168.3.123:5740"));
        assert!(decoded.paths.is_empty());
        // Old focus/legacy form stays target-less.
        let legacy = encode_request(&paths).unwrap();
        let decoded = decode_request_any(&legacy).unwrap();
        assert_eq!(decoded.target, None);
        assert_eq!(decoded.paths, paths);
        // Malformed target frames fail closed.
        assert!(encode_request_with_target(Some("  "), &paths).is_err());
        assert!(encode_request_with_target(Some("a\nb"), &paths).is_err());
        let mut bad = lan.clone();
        bad[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&9999u32.to_le_bytes());
        assert!(decode_request_any(&bad).is_err());
    }

    #[test]
    fn handoff_protocol_preserves_original_non_unicode_units() {
        let raw = OsString::from_wide(&[0x0041, 0xD800, 0x005C, 0x4E2D]);
        let paths = vec![PathBuf::from(raw)];
        let encoded = encode_request(&paths).expect("encode raw units");
        assert_eq!(decode_request(&encoded).expect("decode raw units"), paths);
    }

    #[test]
    fn handoff_protocol_rejects_truncation_trailing_garbage_and_bad_bounds() {
        let paths = sample_paths();
        let encoded = encode_request(&paths).expect("encode");
        assert!(decode_request(&encoded[..encoded.len() - 1]).is_err());
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(decode_request(&trailing).is_err());
        let mut bad_magic = encoded.clone();
        bad_magic[0] = b'X';
        assert!(decode_request(&bad_magic).is_err());
        let mut body = Vec::new();
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        let mut empty_item = Vec::new();
        empty_item.extend_from_slice(MAGIC);
        empty_item.extend_from_slice(&(body.len() as u32).to_le_bytes());
        empty_item.extend_from_slice(&body);
        assert!(decode_request(&empty_item).is_err());
        let too_many: Vec<PathBuf> = (0..=MAX_ITEMS)
            .map(|index| PathBuf::from(format!(r"C:\x{index}")))
            .collect();
        assert!(encode_request(&too_many).is_err());
        let long = PathBuf::from("C:\\".to_owned() + &"a".repeat(MAX_PATH_UNITS));
        assert!(encode_request(&[long]).is_err());
        let mut oversized = Vec::new();
        oversized.extend_from_slice(MAGIC);
        oversized.extend_from_slice(&((MAX_BODY_BYTES as u32) + 1).to_le_bytes());
        assert!(decode_request(&oversized).is_err());
    }

    #[test]
    fn handoff_server_roundtrips_multiple_batches_and_stops_cleanly() {
        let name = unique_pipe("roundtrip");
        let (server, receiver) = start_server_at(&name).expect("start test pipe server");
        let first = sample_paths();
        deliver_to(&name, &first).expect("first delivery");
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("first batch"),
            HandoffRequest {
                target: None,
                paths: first
            }
        );
        deliver_to(&name, &[]).expect("empty focus request");
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("empty batch"),
            HandoffRequest {
                target: None,
                paths: Vec::new()
            }
        );
        let second = vec![PathBuf::from(r"E:\照片\三 四.jpg")];
        deliver_to(&name, &second).expect("second delivery");
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("second batch"),
            HandoffRequest {
                target: None,
                paths: second
            }
        );
        let targeted = vec![PathBuf::from(r"E:\照片\目标 设备.txt")];
        deliver_target_to(&name, "a6eb08a5", &targeted).expect("targeted delivery");
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("targeted batch"),
            HandoffRequest {
                target: Some("a6eb08a5".to_owned()),
                paths: targeted
            }
        );
        assert!(
            deliver_with_budget(&name, &[PathBuf::from("C:\\x")], Duration::from_millis(100))
                .is_ok()
        );
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("third batch"),
            HandoffRequest {
                target: None,
                paths: vec![PathBuf::from("C:\\x")]
            }
        );
        let started = Instant::now();
        drop(server);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "handoff server stop must not hang"
        );
        assert!(deliver_with_budget(&name, &[], Duration::from_millis(120)).is_err());
    }
}
