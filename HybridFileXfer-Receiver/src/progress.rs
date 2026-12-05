//! 「本端现在停在哪一行」—— 卡死现场专用的进度标记。
//!
//! 为什么需要它：真机上反复出现「两边同时静默十几秒，日志一模一样」，而日志分不出
//! 两种完全不同的情况：
//!   * 主循环在**干净地等**对端（500ms 轮询，随时能读下一帧）；
//!   * 主循环**卡在**某个读/写/锁里（连 12 秒心跳断线都判不出来）。
//!
//! 关键点：这种情况**不能靠主循环自己打日志** —— 主循环卡住时它自己也打不出来，
//! 所以「心跳行没出现」这件事本身没法区分上面两种。计时和打印必须交给**另一个线程**：
//! 主循环每个阶段留个标记（mark，走 #[track_caller] 自动带上 file:line），
//! 看门狗线程（spawn）在安静超过阈值时把标记打出来。
//!
//! 输出的样子：
//!   会话疑似卡住：已经 12.4 秒没有任何新帧 —— 本端停在「等下一个控制帧」
//!   （session.rs:897）已经 12.4 秒

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 一个「阶段」标记：人话 + 代码位置 + 进入时刻。
struct Mark {
    stage: &'static str,
    file: &'static str,
    line: u32,
    at: Instant,
}

static MARK: Mutex<Option<Mark>> = Mutex::new(None);
/// 最后一次收到对端字节的时刻（一帧都没有时为空）。
static LAST_FRAME: Mutex<Option<Instant>> = Mutex::new(None);
static START: OnceLock<Instant> = OnceLock::new();
/// 正在处理的控制帧 opcode；-1 = 没在处理任何帧。
static OPCODE: AtomicI32 = AtomicI32::new(-1);

fn start() -> Instant {
    *START.get_or_init(Instant::now)
}

fn slot() -> std::sync::MutexGuard<'static, Option<Mark>> {
    // 标记锁永远不该带病传播（它只是个调试设施），中毒了就照用里面的值。
    MARK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 记下「我现在停在哪」。stage 写人话，位置由 #[track_caller] 自动填。
///
/// 代价是三个原子写 + 一次加锁，都是纳秒级 —— 放在 500ms 的轮询循环里没有影响。
#[track_caller]
pub fn mark(stage: &'static str) {
    let loc = std::panic::Location::caller();
    *slot() = Some(Mark {
        stage,
        file: loc.file(),
        line: loc.line(),
        at: Instant::now(),
    });
}

/// 标记「正在处理 opcode 这一帧」；传 -1 表示处理完了。
pub fn opcode(id: i16) {
    OPCODE.store(id as i32, Ordering::Relaxed);
}

/// 收到对端字节：把「多久没动静」归零。
pub fn frame() {
    let mut slot = LAST_FRAME.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(Instant::now());
}

/// 从最后一帧算起安静了多久（一帧都还没收到时从会话开始时算）。
pub fn quiet() -> Duration {
    let at = *LAST_FRAME.lock().unwrap_or_else(|e| e.into_inner());
    at.unwrap_or_else(start).elapsed()
}

/// 当前阶段的描述：（人话, file, line, 在这个阶段待了多久）。
pub fn snapshot() -> (&'static str, &'static str, u32, Duration) {
    let guard = slot();
    match guard.as_ref() {
        Some(m) => (m.stage, m.file, m.line, m.at.elapsed()),
        None => ("（还没有标记）", "?", 0, Duration::ZERO),
    }
}

/// 看门狗的句柄：Drop 时叫停并等它退出，保证不会有野线程在会话结束后还写日志。
pub struct Watchdog {
    done: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// 起一个看门狗：每 tick 看一次，安静超过 limit 就记一行，同一轮里每 gap 记一次。
///
/// 用 warn 级别：它必须写进日志文件（debug 只在 --verbose 下才有），
/// 而出现这行的时候，用户/开发正需要它。
pub fn spawn(tick: Duration, limit: Duration, gap: Duration) -> Watchdog {
    let done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&done);
    let handle = std::thread::Builder::new()
        .name("hfx-watchdog".to_string())
        .spawn(move || {
            let mut reported: Option<Instant> = None;
            while !flag.load(Ordering::Relaxed) {
                std::thread::sleep(tick);
                let quiet = self::quiet();
                if quiet < limit {
                    reported = None;
                    continue;
                }
                let due = match reported {
                    None => true,
                    Some(at) => at.elapsed() >= gap,
                };
                if !due {
                    continue;
                }
                reported = Some(Instant::now());
                let (stage, file, line, stuck) = snapshot();
                let op = OPCODE.load(Ordering::Relaxed);
                let op_text = if op >= 0 {
                    format!("，正在处理的控制帧 opcode={}", op)
                } else {
                    String::new()
                };
                crate::log::warn(&format!(
                    "会话疑似卡住：已经 {:.1} 秒没有任何新帧 —— 本端停在「{}」（{}:{}）已经 {:.1} 秒{}",
                    quiet.as_secs_f64(),
                    stage,
                    file,
                    line,
                    stuck.as_secs_f64(),
                    op_text
                ));
            }
        })
        .ok();
    Watchdog { done, handle }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 标记必须自己带上「哪一行」—— 真机现场全部价值就在这个 file:line 上。
    #[test]
    fn mark_records_the_call_site() {
        mark("单元测试：故意不喂帧");
        let (stage, file, line, _) = snapshot();
        assert_eq!(stage, "单元测试：故意不喂帧");
        assert!(file.ends_with("progress.rs"), "位置必须自动填: {}", file);
        assert!(line > 0, "行号必须自动填: {}", line);
    }

    /// 看门狗必须在「安静超过阈值」时**从另一个线程**记一行。
    ///
    /// 这条用例的存在理由：这个设施唯一的职责就是在主循环卡住时还能说话 ——
    /// 它自己要是哑了，真机上就又是「两边同时静默、什么都没有」。
    #[test]
    fn watchdog_reports_after_the_quiet_limit() {
        let (tx, rx) = std::sync::mpsc::channel();
        crate::log::set_ui_sink(tx);
        frame(); // 从现在开始算「安静了多久」
        let _guard = spawn(
            Duration::from_millis(10),
            Duration::from_millis(50),
            Duration::from_secs(5),
        );
        // 注意：UI 日志通道是**进程级**的，并行跑的其它用例的行也会流进来 ——
        // 所以不能「收到第一行就断言」，只能在自己的时限里挑出属于看门狗的那一行。
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut found = None;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(line) if line.contains("会话疑似卡住") => {
                    found = Some(line);
                    break;
                }
                _ => continue,
            }
        }
        let line = found.expect("安静超过阈值后看门狗必须记一行");
        assert!(line.contains("没有任何新帧"), "{}", line);
        assert!(line.contains("progress.rs:"), "必须带上代码位置: {}", line);
    }
}
