//! Console + rolling file log with local timestamps.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, SyncSender, TrySendError};
use std::sync::{Mutex, OnceLock};

static LOG_FILE: Mutex<Option<File>> = Mutex::new(None);
/// 日志文件路径。panic 钩子要靠它**另开一个句柄**写日志（见 panic_emit）。
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
static VERBOSE: AtomicBool = AtomicBool::new(false);
static UI_SINK: OnceLock<Mutex<Option<Sender<String>>>> = OnceLock::new();
/// 结构化进程内日志订阅：只承接 emit 当前这一行，不读任何日志文件。
static RECORD_SINK: OnceLock<Mutex<Option<SyncSender<LogRecord>>>> = OnceLock::new();
/// 有界订阅队列满时丢弃的记录数（只统计进程内 UI 订阅，不影响文件/控制台）。
static RECORD_DROPPED: AtomicU64 = AtomicU64::new(0);

fn ui_sink() -> &'static Mutex<Option<Sender<String>>> {
    UI_SINK.get_or_init(|| Mutex::new(None))
}

fn record_sink() -> &'static Mutex<Option<SyncSender<LogRecord>>> {
    RECORD_SINK.get_or_init(|| Mutex::new(None))
}

/// 供界面按级别着色使用的进程内日志级别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    fn from_tag(tag: char) -> Self {
        match tag {
            'D' => Self::Debug,
            'W' => Self::Warn,
            'E' => Self::Error,
            _ => Self::Info,
        }
    }
}

/// 一条刚由 emit 产生的进程内日志记录（格式化后的本地时间、级别、原文）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRecord {
    pub level: LogLevel,
    pub local_time: String,
    pub message: String,
}

/// 让界面也能收到日志行（GUI 用）。
pub fn set_ui_sink(sender: Sender<String>) {
    *ui_sink().lock().unwrap() = Some(sender);
}

/// 给界面安装有界、非阻塞的结构化日志订阅（按级别着色用）。
///
/// 每条记录在同一次 emit 里用 try_send 投递：队列满时丢弃最新一条并计入
/// record_sink_dropped，绝不阻塞写日志的线程；文件和控制台两路保持原样。
/// emit 产生的行会同时尝试投递给两种界面订阅，二者互不影响。
pub fn set_record_sink(sender: SyncSender<LogRecord>) {
    *record_sink().lock().unwrap() = Some(sender);
}

/// Remove the optional structured subscription (used by tests to restore the
/// process-wide state; production normally keeps it for the process lifetime).
pub fn clear_record_sink() {
    *record_sink().lock().unwrap() = None;
}

/// 进程内结构化订阅因有界队列已满而丢弃的累计记录数。
pub fn record_sink_dropped() -> u64 {
    RECORD_DROPPED.load(Ordering::Relaxed)
}

/// 要不要同时打印到控制台（GUI 模式下不需要）。
pub fn set_console(enabled: bool) {
    CONSOLE.store(enabled, Ordering::Relaxed);
}

static CONSOLE: AtomicBool = AtomicBool::new(true);

/// 控制台写失败过一次（管道被关掉：关终端、父进程退出、os error 232）就不再试。
///
/// 为什么必须自己接住：`println!` / `eprintln!` **在写失败时 panic**，
/// 而日志是每条线程都可能调的 —— 一个关掉的 stdout 就能把传输线程/心跳线程打死，
/// 用户侧看到的是「程序自己关了，日志停在上一行」。
/// 日志写不出去不是致命错，丢掉控制台这一路就够了，文件那一路照写。
static CONSOLE_BROKEN: AtomicBool = AtomicBool::new(false);

fn console_line(to_stderr: bool, text: &str) {
    if CONSOLE_BROKEN.load(Ordering::Relaxed) {
        return;
    }
    let written = if to_stderr {
        let mut stream = std::io::stderr();
        writeln!(stream, "{}", text).and_then(|_| stream.flush())
    } else {
        let mut stream = std::io::stdout();
        writeln!(stream, "{}", text).and_then(|_| stream.flush())
    };
    if written.is_err() {
        CONSOLE_BROKEN.store(true, Ordering::Relaxed);
    }
}

pub fn init(file: Option<PathBuf>, verbose: bool) {
    VERBOSE.store(verbose, Ordering::Relaxed);
    if let Some(path) = file {
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(f) => {
                let _ = LOG_PATH.set(path.clone());
                *LOG_FILE.lock().unwrap() = Some(f);
                info(&format!(
                    "==== HybridFileXfer receiver started, log file: {} ====",
                    path.display()
                ));
            }
            Err(e) => console_line(
                true,
                &format!("cannot open log file {}: {}", path.display(), e),
            ),
        }
    }
}

pub fn info(msg: &str) {
    emit('I', msg, true);
}

/// File/console info line that deliberately bypasses the optional structured
/// in-process terminal subscription. CPUI uses this for its own plain mirror
/// of an authoritative SendNotice (the terminal receives that notice directly
/// with its real tone), so a display-only mirror can never consume a bounded
/// UI slot, cause a false dropped-record warning or evict a real log record.
/// File, console and legacy UI-sink behaviour stay identical to `info`.
pub fn info_without_record_sink(msg: &str) {
    emit_with_record_sink('I', msg, true, false);
}

pub fn warn(msg: &str) {
    emit('W', msg, true);
}

pub fn error(msg: &str) {
    emit('E', msg, true);
}

/// Console only progress line (not written to the log file).
pub fn progress(msg: &str) {
    let (local_ts, _) = crate::util::timestamps();
    console_line(false, &format!("[{}] {}", local_ts, msg));
}

pub fn debug(msg: &str) {
    if VERBOSE.load(Ordering::Relaxed) {
        emit('D', msg, false);
    }
}

/// 装一个 panic 钩子：把 panic 的**位置、消息、线程名和栈**写进日志文件。
///
/// 为什么需要：GUI 是 Windows 子系统程序，标准错误没有控制台可去 —— 一个线程里的
/// panic 默认只往 stderr 打一行，然后静默消失。release 又是 opt-level=3 + lto + strip，
/// 连 Windows 事件日志里都不会留痕迹（那是段错误才有的），用户看到的就是「程序自己
/// 关了、什么都没有」。实测出现过「传输到一半窗口消失、日志停在上一行」正是这样。
///
/// 所以这里把 panic 记成 [E] 级日志（每行都 flush），落盘为证；再调链上原来的钩子，
/// 保持控制台调试时的默认行为不变。
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // 位置单独拼：PanicInfo 的 Display 在不同版本里变过，Location 是稳的
        let place = match info.location() {
            Some(l) => format!("{}:{}:{}", l.file(), l.line(), l.column()),
            None => "?".to_string(),
        };
        // 线程名能区分「UI 线程炸了」和「只是某个传输线程炸了」——前者进程直接没了，
        // 后者进程还在。这是排查时最先要看的一个信息。
        let who = std::thread::current()
            .name()
            .map(|n| n.to_string())
            .unwrap_or_else(|| format!("{:?}", std::thread::current().id()));
        let message = payload_text(info.payload());
        // force_capture 不依赖 RUST_BACKTRACE，用户机器上默认也能拿到
        let backtrace = std::backtrace::Backtrace::force_capture();
        panic_emit(&format!(
            "线程 {} 发生 panic：{}（{}）",
            who, message, place
        ));
        for line in format!("{backtrace}").lines() {
            panic_emit(&format!("  panic 栈：{line}"));
        }
        previous(info);
    }));
}

/// panic 时专用的日志写入：**不取 LOG_FILE 锁**。
///
/// 为什么要单独一条路：`emit()` 全程持着 `LOG_FILE` 的 `Mutex`。如果 panic 就发生在
/// 持锁的这一刻（写日志途中 panic，或者 emit 里 println 又炸了），钩子再进 `emit()`
/// 就是对同一把**不可重入**的标准库 Mutex 二次上锁 —— 当场死锁，钩子等于没有：
/// 日志里一个字都不留，进程就停在那儿（正是「窗口消失、日志停在上一行」的样子）。
///
/// 所以这里另开一个文件句柄追加（append 模式下多个句柄同时写也不会互相截断），
/// 完全绕开那把锁；stderr 也是直写，不经过任何共享状态。
fn panic_emit(msg: &str) {
    let (local_ts, utc_ts) = crate::util::timestamps();
    let mut err = std::io::stderr();
    let _ = writeln!(err, "[{}] [E] {}", local_ts, msg);
    if let Some(path) = LOG_PATH.get() {
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "[{}] [E] {}", utc_ts, msg);
            let _ = file.flush();
        }
    }
}

/// panic 的 payload 正常是 &str / String；别的一律用类型名顶上，不能在这里再 panic
fn payload_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        return s.to_string();
    }
    if let Some(s) = payload.downcast_ref::<String>() {
        return s.clone();
    }
    "<非字符串 payload>".to_string()
}

fn emit(level: char, msg: &str, console: bool) {
    emit_with_record_sink(level, msg, console, true);
}

fn emit_with_record_sink(level: char, msg: &str, console: bool, notify_records: bool) {
    let (local_ts, utc_ts) = crate::util::timestamps();
    // **先写文件，再打控制台**。顺序不是随意的：控制台写是会阻塞的 ——
    // Windows 控制台的 QuickEdit（在窗口里选中了文字）会把 stdout 冻住，
    // 而 `println!` 一旦冻住，**调用它的线程就停在那里**：日志、心跳、断线判断
    // 全部一起停，进程还活着、TCP 还 Established，从外面看就是「两边都静默」。
    // 真机上「4 分钟一条日志都没有、12 秒心跳断线也没触发」正是这个形状：
    // 那条断线日志本身就是被冻住的打印。先落盘之后，至少文件里的事实是全的。
    if let Ok(mut guard) = LOG_FILE.lock() {
        if let Some(file) = guard.as_mut() {
            let _ = writeln!(file, "[{}] [{}] {}", utc_ts, level, msg);
            let _ = file.flush();
        }
    }
    if console && CONSOLE.load(Ordering::Relaxed) {
        // 不用 println!/eprintln!：它们在写失败时 panic（关闭的管道 = os error 232）。
        console_line(level == 'E', &format!("[{}] {}", local_ts, msg));
    }
    if let Ok(guard) = ui_sink().lock() {
        if let Some(sender) = guard.as_ref() {
            let _ = sender.send(format!("[{}] {}", local_ts, msg));
        }
    }
    if notify_records {
        if let Ok(guard) = record_sink().lock() {
            if let Some(sender) = guard.as_ref() {
                let record = LogRecord {
                    level: LogLevel::from_tag(level),
                    local_time: local_ts,
                    message: msg.to_owned(),
                };
                if let Err(TrySendError::Full(_)) = sender.try_send(record) {
                    RECORD_DROPPED.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;
    use std::time::{Duration, Instant};

    /// Serialise the two tests that install the process-wide structured sink.
    static SINK_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct RestoreSink;
    impl Drop for RestoreSink {
        fn drop(&mut self) {
            clear_record_sink();
        }
    }

    #[test]
    fn record_sink_receives_real_emitted_records_with_levels_and_local_time() {
        let _guard = SINK_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _restore = RestoreSink;
        clear_record_sink();
        let (tx, rx) = sync_channel(256);
        set_record_sink(tx);
        // Unique marker so records emitted concurrently by other lib tests are
        // ignored; these three lines are really emitted by info/warn/error.
        let marker = format!("record-sink-test-{}-{}", std::process::id(), line!());
        info(&format!("{marker}:info"));
        warn(&format!("{marker}:warn"));
        error(&format!("{marker}:error"));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen: Vec<(LogLevel, String, String)> = Vec::new();
        while seen.len() < 3 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for real emitted records: {seen:?}"
            );
            let record = rx
                .recv_timeout(remaining)
                .expect("structured record arrives without reading any file");
            if let Some(kind) = record.message.strip_prefix(&format!("{marker}:")) {
                let expected = match kind {
                    "info" => LogLevel::Info,
                    "warn" => LogLevel::Warn,
                    "error" => LogLevel::Error,
                    other => panic!("unexpected marker record: {other}"),
                };
                assert_eq!(record.level, expected);
                assert_eq!(record.message, format!("{marker}:{kind}"));
                assert_eq!(
                    record.local_time.len(),
                    12,
                    "local HH:MM:SS.mmm timestamp expected: {}",
                    record.local_time
                );
                assert_eq!(record.local_time.as_bytes()[2], b':');
                assert_eq!(record.local_time.as_bytes()[5], b':');
                assert_eq!(record.local_time.as_bytes()[8], b'.');
                seen.push((record.level, kind.to_owned(), record.local_time));
            }
        }
        let order: Vec<LogLevel> = seen.iter().map(|(level, _, _)| *level).collect();
        assert_eq!(order, vec![LogLevel::Info, LogLevel::Warn, LogLevel::Error]);
        let _ = record_sink_dropped();
    }

    #[test]
    fn mirror_bypass_does_not_consume_capacity_or_report_drops() {
        let _guard = SINK_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _restore = RestoreSink;
        clear_record_sink();
        let before = record_sink_dropped();
        let (tx, rx) = sync_channel(1);
        set_record_sink(tx);
        // One real displayable record fills the only UI slot; drain it, then
        // fill it again and overflow with a second real record.
        info("synthetic-real-record");
        assert_eq!(rx.recv().unwrap().message, "synthetic-real-record");
        info("synthetic-real-one");
        info("synthetic-real-overflow");
        assert_eq!(record_sink_dropped(), before + 1);
        // Display-only authority mirrors must not enter the structured feed,
        // consume capacity or be counted as dropped terminal logs.
        for _ in 0..32 {
            info_without_record_sink("CPUI synthetic mirror kept out of terminal");
        }
        assert_eq!(record_sink_dropped(), before + 1);
        assert_eq!(rx.recv().unwrap().message, "synthetic-real-one");
        info("synthetic-real-two");
        assert_eq!(rx.recv().unwrap().message, "synthetic-real-two");
        assert!(rx.try_recv().is_err());
        clear_record_sink();
    }
}
