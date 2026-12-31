//! Native host of the explicit isolated CPUI window. Nothing starts receiving
//! until an explicit Start, pairing or scan action. Explorer SendTo delivery
//! reaches the inert CPUI send picker only through the trial's own shortcut /
//! local handoff, and login autostart hides to the private trial tray only
//! after that tray is really ready.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use cpui::{
    App, AppControl, Appearance, Color, FileDialog, FileDialogOutcome, Options, Ui, Window,
};
use hfx_receiver::{
    control, i18n, log, receive_terminal::Outcome as ReceiveOutcome, receiver, session,
};

use super::cancel::{self, CancelTheme};
use super::layout;
use super::lifecycle::{
    EngineLifecycle, LifecycleEvent, LifecyclePhase, LifecycleSnapshot, ReapOutcome,
};
use super::main_view::MainView;
use super::pair_view::{PairPhase, PairView, PAIR_TITLE};
use super::pilot_error::{self, ErrorAction, ErrorDialog, ErrorReport};
use super::pilot_handoff::{self, HandoffRequest, HandoffServer};
use super::pilot_pair::{OpenResult, PairAdapter};
use super::pilot_profile::{self, LaunchMode, PilotProfile};
use super::pilot_qr::{QrOpenError, QrPilot, QrSync};
use super::pilot_receive::ReceiveMonitor;
use super::pilot_receive_close::{
    self as pilot_receive_close, show as show_receive_close_ask, ReceiveCloseDecision,
    ReceiveCloseUi,
};
use super::pilot_receive_receipts::{terminal_snapshot, ReceiptHost, ReceiptState};
use super::pilot_send::{check_source_path, GlobalPendingSink, SendControlFacts};
use super::pilot_send_close::{self, show as show_send_close_ask, SendCloseDecision, SendCloseUi};
use super::pilot_send_history::{
    send_history_window, send_history_window_options, show_send_history, SendHistory,
    SendHistoryUiAction,
};
use super::pilot_send_host::SendHost;
use super::pilot_send_location;
use super::pilot_send_progress::{
    send_cancel_ask_window, send_close_ask_window, SendCancelIntent, SendCancelOutcome,
    SendCloseResolution, SendPauseAction, SendProgressAction, SendProgressIntent,
    SendProgressMonitor, SendProgressWindows, SendTitleCloseOutcome, SendingPauseFacts,
};
use super::pilot_send_receipts::{SendNotice, SendNoticeTone, SendReceiptHost};
use super::pilot_send_window::picker_window;
use super::pilot_sendto_menu::SendToMenuHost;
use super::pilot_terminal::{self, TerminalFeed, TerminalLevel, SEND_AUTHORITY_MIRROR_PREFIX};
use super::pilot_tick::Tick;
use super::pilot_tray_host::TrayHost;
use super::pilot_windows::{
    cancel_ask_window, receive_close_ask_window, CancelResolution, CancelTarget,
    ReceiveCloseResolution, ReceiveIntent, ReceiveTitleCloseOutcome, ReceiveWindows,
};
use super::settings::{ConnectionMode, SettingsAction, SettingsModel, ThemeMode, UpdateState};
use super::shell::{MainTab, ShellAction};
use super::{
    pilot_devices, pilot_pair_scope, pilot_pin, pilot_settings, pilot_system, pilot_trust,
    pilot_update, receive_request,
};

const TITLE: &str = super::PRODUCT_NAME;
const FOLDER_DIALOG: &str = "isolated-pilot-receive-folder";
/// Live receive cadence: the same 16 ms period as the locked Slint UI timer.
const LIVE_REFRESH: Duration = Duration::from_millis(16);
/// Idle / engine-only / tray cadence. Keeps the previous 120 ms heartbeat when
/// no receive window is on screen instead of paying 60 Hz for an idle engine.
const IDLE_REFRESH: Duration = Duration::from_millis(120);
/// Registry static verbs receive one selected path per Explorer-launched
/// process. Collect requests for the same device until this quiet window since
/// the latest arrival, then enqueue all selected paths as one owned batch.
const DIRECT_SENDTO_QUIET: Duration = Duration::from_millis(500);

/// Maximum bytes of the isolated receiver.log included in an exported error
/// report. The tail is read only when an error report is built (or explicitly
/// exported by the user), never for normal UI frames or background polling.
const ERROR_LOG_TAIL_BYTES: usize = 256 * 1024;

/// One SendTo request waiting for the UI thread (initial `--send`/`--send-to`
/// launch or a same-user handoff). Direct target requests retry briefly while
/// the freshly started receiver connects.
#[derive(Clone, Debug)]
struct PendingSendTo {
    request: HandoffRequest,
    received_at: Instant,
    auto_start_tried: bool,
}

/// Restore core pairing protection when this isolated profile already trusts a
/// device (paired by six-digit code or QR in this or an earlier run). The
/// phone-side secure-pairing switch stays on after pairing; without these
/// process-level flags a later ordinary engine start sends plaintext and is
/// rejected by the trusted phone. Never disables protection and never invents
/// a trusted record: an unreadable/empty trust table leaves the flags alone.
fn resume_pairing_protection_from_trust(exe_dir: &Path) {
    if hfx_receiver::pairing::enabled() && hfx_receiver::pairing::wire::user_requested_pairing() {
        return;
    }
    match pilot_trust::trusted_device_count(exe_dir) {
        Ok(count) if count > 0 => {
            hfx_receiver::pairing::set_enabled(true);
            hfx_receiver::pairing::wire::request_user_pairing();
            log::info(&format!(
                "CPUI 安全配对：检测到 {count} 条可信设备记录，已恢复后续连接的配对认证保护"
            ));
        }
        Ok(_) => {}
        Err(error) => log::warn(&format!(
            "CPUI 安全配对：无法读取可信设备表，未恢复配对保护：{error}"
        )),
    }
}

/// Read a bounded tail of the isolated trial log for an error report. A tail
/// that starts in the middle of a file drops its first partial line; the size
/// disclosure is kept as an explicit line. Missing/unreadable files are turned
/// into a readable diagnostic note instead of losing the rest of the report.
fn read_log_tail(path: &Path, max_bytes: usize) -> Vec<String> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return vec![format!("（隔离日志 {} 不是普通文件）", path.display())],
        Err(error) => {
            return vec![format!("（无法读取隔离日志 {}：{error}）", path.display())];
        }
    };
    let total = metadata.len();
    let budget = (max_bytes.max(1)) as u64;
    let start = total.saturating_sub(budget);
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => {
            return vec![format!("（无法打开隔离日志 {}：{error}）", path.display())];
        }
    };
    if let Err(error) = file.seek(SeekFrom::Start(start)) {
        return vec![format!("（无法定位隔离日志尾部：{error}）")];
    }
    let mut bytes = Vec::new();
    let mut limited = Read::take(&mut file, budget);
    if let Err(error) = limited.read_to_end(&mut bytes) {
        return vec![format!("（读取隔离日志尾部失败：{error}）")];
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text
        .lines()
        .map(|line| line.trim_end_matches('\r').to_owned())
        .collect();
    if start > 0 && !lines.is_empty() {
        // The first line starts mid-file and may be truncated; omit it rather
        // than presenting a partial line as complete.
        lines.remove(0);
    }
    let mut out = Vec::with_capacity(lines.len() + 1);
    if start > 0 {
        out.push(format!(
            "（隔离日志共 {total} 字节；以下仅包含最后 {} 字节，更早内容已省略）",
            bytes.len()
        ));
    }
    if lines.is_empty() {
        out.push(if start > 0 {
            "（所选尾部没有完整日志行）".to_owned()
        } else {
            "（隔离日志当前为空）".to_owned()
        });
    }
    out.extend(lines);
    out
}

/// Whether a send-entry feedback line is a real refusal/error (to be shown in
/// the error window) rather than an ordinary queue/status hint.
fn send_feedback_is_error(status: &str) -> bool {
    status.contains("未开始发送")
        || status.contains("已有进行中的发送选择")
        || status.contains("发送选择窗不可用")
        || status.starts_with("无法打开文件选择框")
        || status.contains("取消发送未执行")
        || status.contains("取消发送未获受理")
        || status.contains("加入待发送列表失败")
}

/// The tick period for the current host state. `live_panels` is true while at
/// least one non-dismissed receive window is mounted; those frames animate the
/// glow band, curve frontier and percentage at 60 Hz. Paused panels still count
/// as live so a phone-side or other-window resume is reflected on the next tick.
fn refresh_interval(needs_tick: bool, live_panels: bool) -> Option<Duration> {
    if !needs_tick {
        return None;
    }
    Some(if live_panels {
        LIVE_REFRESH
    } else {
        IDLE_REFRESH
    })
}

/// Closing the last visible receive panel while the process-wide pause flag is
/// set would hide every "继续" entry. Resume first, then let the window hide.
fn resumes_before_dismiss(paused: bool, closes_last_live_panel: bool) -> bool {
    paused && closes_last_live_panel
}

/// CPUI 0.4 `App::close_requested` contract: `true` agrees to destroy the native
/// window; `false` keeps it open. A title-bar × on a live send progress window
/// that only bound a question (or found one already pending) must therefore
/// refuse native close. Only `DismissNow` (already interrupting/cancelling or
/// no longer live) follows the old local hide and lets the native window go.
fn title_close_permits_native_close(outcome: SendTitleCloseOutcome) -> bool {
    matches!(outcome, SendTitleCloseOutcome::DismissNow)
}

/// Same CPUI contract for a receive progress window: a title-bar × that only
/// binds a question (or finds a confirmation pending) must keep the native
/// window alive. Only terminal/interrupting/non-live panels keep the old hide.
fn receive_title_close_permits_native_close(outcome: ReceiveTitleCloseOutcome) -> bool {
    matches!(outcome, ReceiveTitleCloseOutcome::DismissNow)
}

/// Native CPUI windows that must be closed programmatically after a model
/// `SendProgressWindows::dismiss`. Removing a panel from the pure model alone
/// never reaches the OS: `reconcile` emits `Close` only for panels it removes
/// itself. The host records the exact origin here when the operator chooses
/// “后台继续传输”, then `update` drains it through `AppControl::close_window`.
#[derive(Default)]
struct PendingNativeCloses {
    windows: Vec<Window>,
}

impl PendingNativeCloses {
    fn request(&mut self, window: Window) {
        if !self.windows.contains(&window) {
            self.windows.push(window);
        }
    }

    fn take(&mut self) -> Vec<Window> {
        std::mem::take(&mut self.windows)
    }
}

fn drain_pending_native_closes(queue: &mut PendingNativeCloses, mut close: impl FnMut(Window)) {
    for window in queue.take() {
        close(window);
    }
}

/// True when the existing main message area can take a neutral send line
/// without displacing another feature's feedback: it is empty, or it still
/// displays the last line this send host wrote.
fn send_message_writable(message: &str, shown: Option<&str>) -> bool {
    message.is_empty() || shown == Some(message)
}

/// Publish neutral send status into the main message area. `force` marks
/// direct entry/picker feedback: it overrides any current text and clears an
/// older deferred background line so that line can never come back over the
/// newer direct feedback. Non-force background status (for example Taken or
/// Expired from a tick) is written only while the area is writable; otherwise
/// it is retained in `pending` (a newer background state supersedes older
/// pending) until a later update can show it.
fn apply_send_status_line(
    message: &mut String,
    shown: &mut Option<String>,
    pending: &mut Option<String>,
    status: String,
    force: bool,
) {
    if status.is_empty() {
        return;
    }
    if force {
        *pending = None;
        *message = status.clone();
        *shown = Some(status);
        return;
    }
    if send_message_writable(message, shown.as_deref()) {
        *pending = None;
        *message = status.clone();
        *shown = Some(status);
    } else {
        *pending = Some(status);
    }
}

/// Show a deferred background send status once the main message area is
/// writable again. Consumes `pending` at most once: while another feature
/// still owns the area nothing changes, and after a successful write there is
/// nothing left to repeat on later ticks.
fn flush_pending_send_status_line(
    message: &mut String,
    shown: &mut Option<String>,
    pending: &mut Option<String>,
) {
    if pending.is_none() || !send_message_writable(message, shown.as_deref()) {
        return;
    }
    if let Some(status) = pending.take() {
        *message = status.clone();
        *shown = Some(status);
    }
}

/// True while the main message area still displays the exact authoritative
/// send result (`authority`). Only stale neutral queue hints are suppressed by
/// it; other features' critical background notices always write and clear it.
fn send_authority_visible(message: &str, authority: Option<&str>) -> bool {
    authority.is_some_and(|shown| !shown.is_empty() && shown == message)
}

/// Background send status (Taken/Expired from a tick). While an authoritative
/// send result is visible, these queue-only hints are older than the real
/// terminal result: ignore them without writing and without storing/replaying
/// them later. With no visible authority, ordinary task-31 durability applies
/// (write if the area is empty/still ours, otherwise defer in `pending`).
fn apply_background_send_status_line(
    message: &mut String,
    shown: &mut Option<String>,
    pending: &mut Option<String>,
    authority: Option<&str>,
    status: String,
) {
    if status.is_empty() {
        return;
    }
    if send_authority_visible(message, authority) {
        // Superseded by the authoritative result: drop this stale neutral queue
        // hint and any older deferred queue line rather than replaying either
        // after a later critical background notice replaces the authority.
        *pending = None;
        return;
    }
    apply_send_status_line(message, shown, pending, status, false);
}

/// Production send-status entry. Ordinary direct feedback (`force`, for
/// example a picker close or a fresh staging line chosen by the user) clears
/// any pinned authority and old pending background line before writing itself.
/// Background status goes through the authority-aware path above.
fn apply_send_status_with_authority(
    message: &mut String,
    shown: &mut Option<String>,
    pending: &mut Option<String>,
    authority: &mut Option<String>,
    status: String,
    force: bool,
) {
    if status.is_empty() {
        return;
    }
    if force {
        *authority = None;
        apply_send_status_line(message, shown, pending, status, true);
    } else {
        apply_background_send_status_line(message, shown, pending, authority.as_deref(), status);
    }
}

/// Publish an authoritative send terminal/uncertain notice produced by the
/// real `send_notice` projection. It is direct feedback: it overrides other
/// text, clears any deferred background line and becomes the pinned authority.
/// Only the string supplied by the projection is ever written here.
fn apply_send_authority_status_line(
    message: &mut String,
    shown: &mut Option<String>,
    pending: &mut Option<String>,
    authority: &mut Option<String>,
    status: String,
) {
    if status.is_empty() {
        return;
    }
    *authority = None;
    apply_send_status_line(message, shown, pending, status.clone(), true);
    *authority = Some(status);
}

/// Update-time flush for a deferred ordinary background send status. Pending
/// lines are only created while another (non-authority) prompt occupies the
/// area; they survive until normal writability returns or a new authority /
/// direct feedback supersedes them. While an authority is visible this flush is
/// a defensive no-op, so no older queue line can overwrite it.
fn flush_pending_send_status_line_with_authority(
    message: &mut String,
    shown: &mut Option<String>,
    pending: &mut Option<String>,
    authority: Option<&str>,
) {
    if send_authority_visible(message, authority) {
        return;
    }
    flush_pending_send_status_line(message, shown, pending);
}

/// Another feature's background notice (engine abnormal exit, legacy receiver
/// takeover, tray notice, QR/pair window loss) always writes the main message,
/// even over a displayed authoritative send result. It is never swallowed.
/// The authority pin is cleared because that result is no longer visible; the
/// new non-empty prompt is then protected from ordinary background send text
/// by the usual writable/pending rules. Any older queue-only deferred line was
/// already discarded when the authority was published (and while it remained
/// visible), so it cannot resurface over this new critical notice.
fn apply_critical_background_notice_line(
    message: &mut String,
    authority: &mut Option<String>,
    notice: String,
) {
    *authority = None;
    *message = notice;
}

/// Critical notices discovered during one engine poll are deferred here and
/// committed only after that poll's authoritative send notices have been
/// consumed. This stops a new authority write in the same poll from swallowing
/// a legacy-takeover or engine-panic prompt. Multiple notices keep their real
/// discovery order and are joined so every critical fact remains visible.
#[derive(Debug, Default)]
struct DeferredBackgroundNotices {
    pending: Vec<String>,
}

impl DeferredBackgroundNotices {
    fn defer(&mut self, notice: impl Into<String>) {
        let notice = notice.into();
        if !notice.is_empty() {
            self.pending.push(notice);
        }
    }

    /// Commit after authority consumption settled. Zero notices changes
    /// nothing; one is shown exactly; several are joined in arrival order so
    /// no critical information is dropped. The committed prompt always wins
    /// over any authority currently displayed and clears its pin.
    fn commit(&mut self, message: &mut String, authority: &mut Option<String>) {
        if self.pending.is_empty() {
            return;
        }
        let notices = std::mem::take(&mut self.pending);
        let combined = notices.join("；");
        apply_critical_background_notice_line(message, authority, combined);
    }
}

/// Maximum number of distinct result phrases spelled out in one digest. The
/// real `send_notice` projection has exactly ten static phrases (six outcomes
/// plus four uncertainty reasons), so a real poll batch never exceeds this.
const MAX_SEND_DIGEST_GROUPS: usize = 10;

/// Fixed neutral fallback used only when the bounded projection outbox dropped
/// notices and this poll therefore cannot name every concrete result. It never
/// claims success or fabricates a specific outcome.
const SEND_NOTICE_DROPPED_TEXT: &str = "部分发送结果通知未能显示，请查看试用日志";

fn send_notice_severity(tone: &SendNoticeTone) -> u8 {
    match tone {
        SendNoticeTone::Failure => 0,
        SendNoticeTone::Neutral => 1,
        SendNoticeTone::Verified => 2,
    }
}

fn send_notice_tone_label(tone: &SendNoticeTone) -> &'static str {
    match tone {
        SendNoticeTone::Verified => "verified",
        SendNoticeTone::Failure => "failure",
        SendNoticeTone::Neutral => "neutral",
    }
}

/// Aggregate one poll's newly consumed authoritative notices into a single
/// main-window line. Every result phrase is copied only from real
/// `send_notice.text`; this function never invents success wording.
///
/// * empty batch -> empty string
/// * exactly one notice -> that notice's text unchanged
/// * multiple -> `发送结果（N 条）：<text> ×count；...`, grouped by identical
///   text and ordered Failure first, then Neutral, then Verified, then text.
///   Any failure/unconfirmed wording therefore precedes and remains visible
///   alongside any success wording in the same batch.
///
/// Output is bounded to at most `MAX_SEND_DIGEST_GROUPS` distinct phrases plus
/// their counts. Real batches can never exceed that (the projection has only
/// ten static phrases); a synthetic overflow adds only a neutral count note.
fn format_send_digest(notices: &[SendNotice], header: &str) -> String {
    if notices.is_empty() {
        return String::new();
    }
    if notices.len() == 1 {
        return notices[0].text.to_owned();
    }
    let mut groups: BTreeMap<(u8, &'static str), usize> = BTreeMap::new();
    for notice in notices {
        *groups
            .entry((send_notice_severity(&notice.tone), notice.text))
            .or_insert(0) += 1;
    }
    let mut digest = format!("{header}（{} 条）：", notices.len());
    let mut emitted = 0usize;
    let mut omitted_groups = 0usize;
    let mut omitted_notices = 0usize;
    for ((_, text), count) in groups {
        if emitted < MAX_SEND_DIGEST_GROUPS {
            if emitted > 0 {
                digest.push('；');
            }
            digest.push_str(text);
            digest.push_str(" ×");
            digest.push_str(&count.to_string());
            emitted += 1;
        } else {
            omitted_groups += 1;
            omitted_notices += count;
        }
    }
    if omitted_groups > 0 {
        digest.push_str(&format!(
            "；另有{omitted_groups}种结果共{omitted_notices}条未展开"
        ));
    }
    digest
}

/// Digest every real notice in one batch (the existing full authority format
/// kept for pure-model callers and tests). The production main window uses
/// `format_send_attention_digest` so Verified success does not pop there.
fn format_send_authority_digest(notices: &[SendNotice]) -> String {
    format_send_digest(notices, "发送结果")
}

/// Only authoritative Verified success is terminal-only. Every Failure and
/// every Neutral (terminal 未确认 and non-terminal projection warnings) still
/// needs the main window so real problems are never hidden behind the log tab.
fn send_notice_requires_main_window(tone: &SendNoticeTone) -> bool {
    !matches!(tone, SendNoticeTone::Verified)
}

/// Map the real authoritative tone to its terminal display level. Only
/// Verified becomes green Success; Failure is red Error and Neutral is amber
/// Warn. This changes presentation only, never the notice's tone or text.
fn send_notice_terminal_level(tone: &SendNoticeTone) -> TerminalLevel {
    match tone {
        SendNoticeTone::Verified => TerminalLevel::Success,
        SendNoticeTone::Failure => TerminalLevel::Error,
        SendNoticeTone::Neutral => TerminalLevel::Warn,
    }
}

/// Digest of only the real notices that still need main-window attention.
/// Verified successes are omitted here (they are shown individually in the
/// Terminal tab and kept in send history); their text is never rewritten.
/// A multi-item header says these are the results needing attention, so its
/// count is never mistaken for every result in the original batch. A single
/// attention notice is still copied verbatim with no header.
fn format_send_attention_digest(notices: &[SendNotice]) -> String {
    let attention: Vec<SendNotice> = notices
        .iter()
        .filter(|notice| send_notice_requires_main_window(&notice.tone))
        .cloned()
        .collect();
    format_send_digest(&attention, "需注意的发送结果")
}

/// The only send-authority text that may still be written to the main
/// window: Failure/Neutral notices plus the existing neutral fallback when
/// real notices were dropped from the bounded outbox. Empty means every
/// received notice was Verified success and nothing was dropped.
fn format_send_main_window_text(notices: &[SendNotice], newly_dropped: u64) -> String {
    let mut text = format_send_attention_digest(notices);
    if newly_dropped > 0 {
        if text.is_empty() {
            text = SEND_NOTICE_DROPPED_TEXT.to_owned();
        } else {
            text.push('；');
            text.push_str(SEND_NOTICE_DROPPED_TEXT);
        }
    }
    text
}

/// A terminal-only authoritative batch (all Verified, nothing dropped) has
/// no new main-window wording. It supersedes older queue-only hints this host
/// was displaying, but it must NEVER erase a still-visible attention result
/// (Failure / Neutral / the real outbox-drop fallback): an unrelated later
/// success does not make an earlier real problem disappear from the main
/// window. Attention remains visible until replaced by newer authority/direct
/// feedback or a genuine critical background notice. A stale authority pin
/// whose text was already overwritten by another feature is only forgotten.
fn retire_send_status_for_terminal_only_authority(
    message: &mut String,
    shown: &mut Option<String>,
    pending: &mut Option<String>,
    authority: &mut Option<String>,
) {
    *pending = None;
    if send_authority_visible(message, authority.as_deref()) {
        // Production only pins Failure/Neutral/drop-fallback here. Keep the
        // attention text and its pin; the newer Verified result is visible in
        // the Terminal and send-history windows instead.
        return;
    }
    // No visible attention authority: it is safe to retire an ordinary queue
    // or direct send line that this host itself still displays.
    let status_matches = authority.is_none()
        && shown
            .as_deref()
            .is_some_and(|expected| !expected.is_empty() && message == expected);
    *authority = None;
    if status_matches {
        message.clear();
        *shown = None;
    }
}

#[derive(Default)]
struct SystemStyle {
    dark: bool,
    accent: Option<Color>,
    hover: Option<Color>,
    read_at: Option<Instant>,
}

impl SystemStyle {
    fn refresh(&mut self) {
        if self
            .read_at
            .is_some_and(|last| last.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        self.read_at = Some(Instant::now());
        self.dark = system_prefers_dark();
        let reading = crate::accent_win::read_system_accent();
        if let Some(reading) = reading {
            let (rgb, _, _) =
                crate::accent_win::fit_for_white_text(reading.rgb, crate::accent_win::MIN_CONTRAST);
            self.accent = Some(pack_color(rgb));
            self.hover = Some(pack_color(crate::accent_win::hover_of(rgb).0));
        } else {
            self.accent = None;
            self.hover = None;
        }
    }
}

fn pack_color((r, g, b): (u8, u8, u8)) -> Color {
    Color::hex((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b))
}

fn system_prefers_dark() -> bool {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let key: Vec<_> = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let value: Vec<_> = "AppsUseLightTheme".encode_utf16().chain(Some(0)).collect();
    let mut light = 1u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // Read-only, this is Windows' app appearance preference.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut light as *mut u32).cast(),
            &mut size,
        )
    };
    result == 0 && size == std::mem::size_of::<u32>() as u32 && light == 0
}

fn appearance(mode: ThemeMode) -> Appearance {
    match mode {
        ThemeMode::System => Appearance::System,
        ThemeMode::Light => Appearance::Light,
        ThemeMode::Dark => Appearance::Dark,
    }
}

fn detect_lang() -> i18n::Lang {
    // Follow the unchanged Slint entry: Windows UI language first, then LANG.
    extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    let chinese_windows_ui = unsafe { GetUserDefaultUILanguage() } & 0x3ff == 0x04;
    let chinese_environment =
        std::env::var("LANG").is_ok_and(|lang| lang.to_ascii_lowercase().starts_with("zh"));
    if chinese_windows_ui || chinese_environment {
        i18n::Lang::Zh
    } else {
        i18n::Lang::En
    }
}

fn open_directory(path: &Path) -> Result<(), &'static str> {
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    if !path.is_dir() {
        return Err("接收文件夹不存在");
    }
    let verb: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
    let directory: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // Open an existing directory, never run a command line built from its name.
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
        Err("无法打开接收文件夹")
    }
}

/// Options for the locked 424x172 CancelAskWindow as an independent always-on-top
/// child centred over the exact receive panel it belongs to. Closing it is the
/// dialog's Continue; it never shares the transfer window's surface.
fn cancel_dialog_options(target: &CancelTarget, theme: ThemeMode) -> Options {
    Options::new("取消接收")
        .size(cancel::WINDOW_WIDTH, cancel::WINDOW_HEIGHT)
        .min_size(cancel::WINDOW_WIDTH, cancel::WINDOW_HEIGHT)
        .max_size(cancel::WINDOW_WIDTH, cancel::WINDOW_HEIGHT)
        .resizable(false)
        .centered()
        .always_on_top(true)
        .focused(true)
        .parent(target.window)
        .appearance(appearance(theme))
}

/// Independent native confirmation options for cancelling the unique active
/// PC send. Uses its own named window and title; never reuses the receive
/// cancel window/token/auto-pause machinery.
fn send_cancel_dialog_options(origin: Window, theme: ThemeMode) -> Options {
    Options::new("取消发送")
        .size(cancel::WINDOW_WIDTH, cancel::WINDOW_HEIGHT)
        .min_size(cancel::WINDOW_WIDTH, cancel::WINDOW_HEIGHT)
        .max_size(cancel::WINDOW_WIDTH, cancel::WINDOW_HEIGHT)
        .resizable(false)
        .centered()
        .always_on_top(true)
        .focused(true)
        .parent(origin)
        .appearance(appearance(theme))
}

/// Independent native window for the title-bar × confirmation of a live
/// receive progress window. It is centred over/owned by that exact progress
/// window but uses its own name, never the send or cancel dialogs.
fn receive_close_dialog_options(origin: Window, theme: ThemeMode) -> Options {
    Options::new("关闭接收窗口")
        .size(
            pilot_receive_close::WINDOW_WIDTH,
            pilot_receive_close::WINDOW_HEIGHT,
        )
        .min_size(
            pilot_receive_close::WINDOW_WIDTH,
            pilot_receive_close::WINDOW_HEIGHT,
        )
        .max_size(
            pilot_receive_close::WINDOW_WIDTH,
            pilot_receive_close::WINDOW_HEIGHT,
        )
        .resizable(false)
        .centered()
        .always_on_top(true)
        .focused(true)
        .parent(origin)
        .appearance(appearance(theme))
}

/// Independent native window for the title-bar × confirmation of a live send
/// progress window. It is centred over and owned by that exact progress window,
/// and is distinct from the send/receive cancel dialogs and their tokens.
fn send_close_dialog_options(origin: Window, theme: ThemeMode) -> Options {
    Options::new("关闭进度窗口")
        .size(
            pilot_send_close::WINDOW_WIDTH,
            pilot_send_close::WINDOW_HEIGHT,
        )
        .min_size(
            pilot_send_close::WINDOW_WIDTH,
            pilot_send_close::WINDOW_HEIGHT,
        )
        .max_size(
            pilot_send_close::WINDOW_WIDTH,
            pilot_send_close::WINDOW_HEIGHT,
        )
        .resizable(false)
        .centered()
        .always_on_top(true)
        .focused(true)
        .parent(origin)
        .appearance(appearance(theme))
}

/// Host wrapper around the core dialog-pause hold. `control::begin_cancel_dialog_pause`
/// owns the real local-only pause source; the host owns only the dialog token
/// that decides when it may ask `control::end_cancel_dialog_pause` to release it.
///
/// * A dialog opened while already paused gets a token but `owns_pause == false`:
///   the core did not install a new hold and the original pause stays.
/// * Manual pause/resume, core/phone-driven resume, confirmation or host resets
///   clear the token so a stale dialog never asks the core to release a newer
///   pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct AutoPauseHold {
    next_token: u64,
    /// Dialog instance currently allowed to end the core's dialog pause once.
    active: Option<u64>,
    /// Result of `begin_cancel_dialog_pause`: true only when the core actually
    /// introduced the local-only pause for this dialog.
    owns_pause: bool,
}

impl AutoPauseHold {
    /// A validated cancel request is about to open its confirmation dialog.
    /// `core_owned` is the return value of `control::begin_cancel_dialog_pause`.
    /// Always records a fresh non-zero dialog token; `owns_pause` records whether
    /// the core introduced a new automatic pause for this dialog.
    fn on_cancel_requested(&mut self, core_owned: bool) -> (u64, bool) {
        self.next_token = self.next_token.wrapping_add(1);
        if self.next_token == 0 {
            self.next_token = 1;
        }
        let token = self.next_token;
        self.active = Some(token);
        self.owns_pause = core_owned;
        (token, core_owned)
    }

    /// A manual pause/resume gesture takes priority over any dialog. The host
    /// token is cleared before `control::pause(desired)` lets the core clear its
    /// dialog hold as a manual command. Returns whether an automatic pause was
    /// attributed to this dialog.
    fn manual_override(&mut self) -> bool {
        let owned = self.owns_pause;
        self.active = None;
        self.owns_pause = false;
        owned
    }

    /// Forget the host token without calling the core end API. Used when the
    /// host already issues a manual `control::pause(false)`, `cancel_receive`
    /// or a reset that makes the core clear its own dialog hold.
    fn forget(&mut self) {
        self.active = None;
        self.owns_pause = false;
    }

    /// Observes the real pause flag outside an explicit dialog decision. If our
    /// owned pause is no longer effective (P false, which also clears the core
    /// dialog hold through a manual/phone resume), drop the host token so a later
    /// dialog close can never end a newer hold or restore a phone pause. A token
    /// that never owned a hold (`owns_pause == false`) is left to its normal
    /// dismissal, which will not call the core end API.
    fn observe_paused(&mut self, now_paused: bool) -> bool {
        if self.owns_pause && !now_paused {
            self.active = None;
            self.owns_pause = false;
            true
        } else {
            false
        }
    }

    /// The dialog for `token` ended without confirming cancellation. Returns
    /// `Some(true)` exactly once for a still-active token that owns the core
    /// dialog pause: the caller must then call `control::end_cancel_dialog_pause()`
    /// once and accept its decision (Resumed/LeftPaused/Stale). Returns
    /// `Some(false)` for a still-active token opened while already paused (the
    /// core installed no hold; end must NOT be called). Returns `None` for a
    /// stale, already-consumed, manually taken over or confirmed token.
    fn restore_on_dismiss(&mut self, token: u64) -> Option<bool> {
        if self.active != Some(token) {
            return None;
        }
        let owned = self.owns_pause;
        self.active = None;
        self.owns_pause = false;
        Some(owned)
    }

    /// The dialog for `token` confirmed Keep/Discard. The host token ends
    /// without calling the core end API: the pause (if any) stays in effect and
    /// the subsequent `control::cancel_receive` lets the core cancel/reset clear
    /// its hold. Returns whether this dialog owned the automatic pause.
    fn on_confirmed(&mut self, token: u64) -> bool {
        if self.active != Some(token) {
            return false;
        }
        let owned = self.owns_pause;
        self.active = None;
        self.owns_pause = false;
        owned
    }
}

/// What offering a non-confirming dialog ending to the core did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelPauseOutcome {
    /// The active owning token called `control::end_cancel_dialog_pause()` once.
    Core(control::DialogPauseRelease),
    /// The dialog opened while already paused and owned no core hold: no end
    /// call was made and the pre-existing pause stays untouched.
    KeptOriginalPause,
    /// No active host token (old/consumed/manual/confirmed): no core call.
    StaleHostToken,
}

/// Offers a non-confirming dialog ending to the core. Only a still-active host
/// token with `owns_pause == true` calls `end` once. An active token opened
/// while already paused (`owns_pause == false`) must NEVER call end: the core
/// installed no hold for it, and end could otherwise release a different
/// dialog's hold. Host-stale callbacks never touch the core hold either.
/// The core decides the real release (Resumed/LeftPaused/Stale) from its own
/// pause source, including confirmed or still-forming phone pauses. The host
/// token is consumed before `end` is called, so `LeftPaused` (including the
/// core's Releasing watch when only an unconfirmed phone pause candidate
/// exists) is final for this dialog: the host never calls `end` again. If the
/// phone later falls back to false the core resumes on its own and host flag
/// polling simply observes P=false; no host token work is needed.
fn release_dialog_pause(
    hold: &mut AutoPauseHold,
    token: Option<u64>,
    end: impl FnOnce() -> control::DialogPauseRelease,
) -> CancelPauseOutcome {
    let Some(token) = token else {
        return CancelPauseOutcome::StaleHostToken;
    };
    match hold.restore_on_dismiss(token) {
        Some(true) => CancelPauseOutcome::Core(end()),
        Some(false) => CancelPauseOutcome::KeptOriginalPause,
        None => CancelPauseOutcome::StaleHostToken,
    }
}

struct PilotApp {
    // Keep the isolated profile/instance guard alive for the entire event loop.
    profile: PilotProfile,
    lifecycle: EngineLifecycle,
    model: MainView,
    system: SystemStyle,
    last_requested_height: f32,
    closing: bool,
    waker: Option<cpui::Waker>,
    timer: Option<Tick>,
    timer_attempted: bool,
    receive_monitor: ReceiveMonitor,
    /// Authoritative receive receipts for this real lifecycle generation.
    /// Fed only by lifecycle.poll's non-blocking drain; never from bytes.
    receipt_host: ReceiptHost,
    /// Independent authoritative computer→phone receipts. Fed only with the
    /// same poll's `send_batch`; never shares state with the receive projection.
    send_receipt_host: SendReceiptHost,
    /// Bounded in-memory read-only history of real authoritative SendNotices
    /// already taken by consume_send_authority_notices. Never fed by progress,
    /// control flags, UI actions or inferred outcomes; never persisted.
    send_history: SendHistory,
    /// Explicit user request keeps the independent history window visible.
    /// Closing it only hides locally and never clears send_history.
    send_history_open: bool,
    send_history_window_requested: bool,
    send_history_focus_requested: bool,
    /// Read-only per-round send progress telemetry for the independent send
    /// progress windows. Fed only from each poll's `send_progress_batch` plus
    /// the sampled control::paused() flag (including when batch is None).
    send_progress_monitor: SendProgressMonitor,
    /// Independent send progress windows keyed by generation+round. Pause and
    /// cancel are separately guarded typed intents; cancel only opens its own
    /// one-shot confirmation. Never shares ReceiveWindows tokens/state.
    send_progress_windows: SendProgressWindows,
    receive_windows: ReceiveWindows,
    /// A cancel-confirmation window open was requested from `update` and has
    /// not yet been observed in `AppControl::windows()`.
    cancel_dialog_requested: bool,
    /// Dialog instance token of the pending cancel confirmation, if any.
    cancel_dialog_token: Option<u64>,
    /// Whether the independent receive title-bar close confirmation open was
    /// requested and not yet observed in AppControl::windows().
    receive_close_dialog_requested: bool,
    /// Whether the independent send cancel confirmation open was requested
    /// from update and not yet observed in AppControl::windows(). Never shares
    /// state with the receive cancel dialog/token/pause ownership.
    send_cancel_dialog_requested: bool,
    /// Whether the independent title-bar close confirmation ("取消传输 / 后台继续传输")
    /// open was requested and not yet observed in AppControl::windows().
    send_close_dialog_requested: bool,
    /// Exact send progress native windows removed from the model by a confirmed
    /// “后台继续传输”. Drained to AppControl::close_window in update so the OS
    /// window really hides (the model reconcile cannot emit Close for it).
    transfer_native_closes: PendingNativeCloses,
    /// Host dialog token and whether the core installed a local-only automatic
    /// pause hold for it (`begin_cancel_dialog_pause` returned true).
    auto_pause: AutoPauseHold,
    qr: QrPilot,
    pair: Option<PairAdapter>,
    pair_generation: Option<u64>,
    pair_window_requested: bool,
    pair_focus_requested: bool,
    trust_checked_at: Option<Instant>,
    /// When ADB device candidates for the 「改用这台」 button were last queried.
    pin_probe_at: Option<Instant>,
    /// Ready ADB serials last seen while a pin is configured.
    pin_alternatives: Vec<String>,
    /// One-shot: a login autostart launch must really start receiving after
    /// the UI loop is alive (previously it only hid the window in the tray).
    autostart_receive_pending: bool,
    /// Update check runs once in the background on first UI frame; results
    /// are drained on the UI thread without blocking painting.
    update_check_started: bool,
    update_rx: Option<std::sync::mpsc::Receiver<pilot_update::UpdateOutcome>>,
    /// Isolated CPUI-only send entry and owned picker host (task-25). It is
    /// fed only by CPUI's own explicit main-window gestures; the official
    /// Slint/CLI/tray send paths never pass through it.
    send_host: SendHost,
    /// Last neutral send line this host wrote to the main message area, so a
    /// background queue-state refresh never replaces unrelated feedback.
    send_status_shown: Option<String>,
    /// Deferred ordinary background send status (Taken/Expired/etc.) that
    /// arrived while another non-authority prompt occupied the message area.
    /// Held until update sees the area writable again; direct (force) send
    /// feedback and new authority clear it. While an authoritative result is
    /// visible, newer queue-only hints are ignored instead of stored here.
    pending_send_status: Option<String>,
    /// Exact authoritative send result text currently displayed in the main
    /// message area (projected Verified/Failure/Neutral notice). It suppresses
    /// only older queue-only Taken/Expired hints. Other features' critical
    /// background notices, new authority and direct user feedback replace it.
    send_authority_shown: Option<String>,
    /// Cumulative count last observed from `send_receipt_host.dropped_notices()`.
    /// An increase means the bounded outbox discarded real notices; that is
    /// logged and surfaced neutrally rather than silently showing only success.
    last_dropped_send_notices: u64,
    /// Bounded receiver for in-process log records emitted by this process.
    /// Drained into `model.terminal` (the fourth main tab's bounded ring).
    /// This is a subscription to future emit calls only: no disk log is opened
    /// or read, and a test fixture can never be injected as a real record.
    terminal_feed: TerminalFeed,
    /// Last real `log::record_sink_dropped()` count observed, so a full bounded
    /// feed queue is disclosed in the terminal instead of hiding the loss.
    terminal_feed_dropped: u64,
    tray: TrayHost,
    /// Private single-instance SendTo named-pipe server; kept alive for the
    /// whole process lifetime while this instance owns the trial mutex.
    handoff: Option<HandoffServer>,
    handoff_rx: Option<Receiver<HandoffRequest>>,
    /// Requests admitted by this app's SendTo shortcut (initial arguments or a
    /// same-user handoff from a second launch). Target-less batches become
    /// inert picker drafts on the main UI thread; targeted batches are sent
    /// directly to their exact connected session in `process_direct_sendto`.
    pending_sendto: VecDeque<PendingSendTo>,
    /// Formal-release dynamic Explorer SendTo device submenu.
    sendto_menu: SendToMenuHost,
    /// Focus/show the main window once when a live handoff arrives while the
    /// app is hidden behind the tray, before the picker frame can be drawn.
    sendto_focus_requested: bool,
    /// Detailed error reports and the independent error window queue.
    error_dialog: ErrorDialog,
    error_window_requested: bool,
    error_window_focus_requested: bool,
    /// One-shot/tuple keys of receive receipt failures already reported so a
    /// persisted failed row cannot pop the same error on every poll.
    reported_receive_errors: BTreeSet<String>,
    /// Whether the current pairing round failure was already shown/closed.
    pair_error_reported: bool,
    /// A QR invite was accepted; once its encrypted session comes up, restore
    /// pairing protection for subsequent ordinary auto-reconnects.
    qr_pairing_resume_pending: bool,
}

impl PilotApp {
    fn new(profile: PilotProfile, terminal_feed: TerminalFeed) -> Self {
        resume_pairing_protection_from_trust(&profile.adb_search_dir);
        let startup = profile.startup.clone();
        let config = &profile.config;
        let mut tray = TrayHost::new(config.minimize_to_tray);
        if startup.mode == LaunchMode::Autostart {
            // The private tray only hides the main window after its real
            // Shell_NotifyIcon registration succeeds; failure keeps it visible.
            tray.request_startup_hidden();
        }
        let placeholder_target = startup
            .send_target
            .as_deref()
            .is_some_and(|target| target == pilot_system::SENDTO_NO_DEVICE_TARGET);
        let direct_startup = startup.mode == LaunchMode::SendTo
            && startup.send_target.is_some()
            && !placeholder_target
            && !startup.send_paths.is_empty();
        // A targeted SendTo launch (menu click while the app was closed) starts
        // receiving by itself just like --autostart, then waits briefly for the
        // chosen device to connect before enqueuing the files.
        let autostart_receive_pending = startup.mode == LaunchMode::Autostart || direct_startup;
        let pending_sendto = if startup.mode == LaunchMode::SendTo
            && !startup.send_paths.is_empty()
            && !placeholder_target
        {
            VecDeque::from([PendingSendTo {
                request: HandoffRequest {
                    target: startup.send_target.clone(),
                    paths: startup.send_paths.clone(),
                },
                received_at: Instant::now(),
                auto_start_tried: false,
            }])
        } else {
            VecDeque::new()
        };
        let (handoff, handoff_rx) = match pilot_handoff::start_server() {
            Ok((server, receiver)) => (Some(server), Some(receiver)),
            Err(error) => {
                log::warn(&format!("CPUI 发送到：单实例投递服务不可用：{error}"));
                (None, None)
            }
        };
        let mut model = MainView::default();
        model.shell.dir_text = config.receive_dir.to_string_lossy().into_owned();
        let exe_dir = profile.adb_search_dir.clone();
        let lifecycle = EngineLifecycle::new_with_saver(
            config.clone(),
            &profile.config_path,
            &profile.adb_search_dir,
            move |config, path| pilot_profile::save_isolated_config(&exe_dir, path, config),
        );
        let mut system = SystemStyle::default();
        system.refresh();
        pilot_settings::hydrate_settings(
            &lifecycle,
            &mut model.settings,
            &mut model.shell,
            system.dark,
            system.accent,
        );
        let mut app = Self {
            profile,
            lifecycle,
            model,
            system,
            last_requested_height: layout::MIN_HEIGHT,
            closing: false,
            waker: None,
            timer: None,
            timer_attempted: false,
            receive_monitor: ReceiveMonitor::new(),
            receipt_host: ReceiptHost::new(),
            send_receipt_host: SendReceiptHost::new(),
            send_history: SendHistory::new(),
            send_history_open: false,
            send_history_window_requested: false,
            send_history_focus_requested: false,
            send_progress_monitor: SendProgressMonitor::new(),
            send_progress_windows: SendProgressWindows::new(),
            receive_windows: ReceiveWindows::default(),
            cancel_dialog_requested: false,
            cancel_dialog_token: None,
            receive_close_dialog_requested: false,
            send_cancel_dialog_requested: false,
            send_close_dialog_requested: false,
            transfer_native_closes: PendingNativeCloses::default(),
            auto_pause: AutoPauseHold::default(),
            qr: QrPilot::new(),
            pair: None,
            pair_generation: None,
            pair_window_requested: false,
            pair_focus_requested: false,
            trust_checked_at: None,
            pin_probe_at: None,
            pin_alternatives: Vec::new(),
            autostart_receive_pending,
            update_check_started: false,
            update_rx: None,
            send_host: SendHost::new(),
            send_status_shown: None,
            pending_send_status: None,
            send_authority_shown: None,
            last_dropped_send_notices: 0,
            terminal_feed,
            terminal_feed_dropped: 0,
            tray,
            handoff,
            handoff_rx,
            pending_sendto,
            sendto_menu: SendToMenuHost::new(),
            sendto_focus_requested: false,
            error_dialog: ErrorDialog::new(),
            error_window_requested: false,
            error_window_focus_requested: false,
            reported_receive_errors: BTreeSet::new(),
            pair_error_reported: false,
            qr_pairing_resume_pending: false,
        };
        app.sync_palette();
        app
    }

    fn sync_palette(&mut self) {
        self.system.refresh();
        let dark = match self.model.settings.theme {
            ThemeMode::System => self.system.dark,
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
        };
        let custom = self
            .model
            .settings
            .use_system_accent
            .then_some(self.system.accent)
            .flatten();
        self.model.shell.dark = dark;
        self.model.shell.accent = custom.unwrap_or_else(|| SettingsModel::brand_accent(dark));
        self.model.shell.accent_hover = custom.and(self.system.hover);
        self.model.shell.on_accent = custom.map(|_| Color::hex(0xffffff));
    }

    /// Publish a detailed error to the independent error window and its export
    /// diagnostics. This is the only runtime error-feedback path: it logs the
    /// full category/summary/details first (so the log tail contains them),
    /// drains the in-process log feed, captures app/runtime context plus the
    /// bounded isolated-log tail, queues an untruncated ErrorReport, and clears
    /// the old brief inline error/status pins so no short error message remains.
    fn report_error(&mut self, category: &str, summary: impl Into<String>, details: Vec<String>) {
        let category = category.to_owned();
        let summary = summary.into();
        log::error(&format!("[CPUI 错误] 类别={category} 摘要={summary}"));
        for line in &details {
            log::error(&format!("[CPUI 错误详情] {line}"));
        }
        let _ = self.drain_terminal_logs();
        let recent_logs: Vec<String> = self
            .model
            .terminal
            .entries()
            .map(|entry| format!("{} [{}] {}", entry.time, entry.level.label(), entry.text))
            .collect();
        let log_file_excerpt = read_log_tail(&self.profile.log_path, ERROR_LOG_TAIL_BYTES);
        let app_info = self.error_app_info();
        let runtime_state = self.error_runtime_state();
        let report = ErrorReport::new(category, summary, details).with_context(
            app_info,
            runtime_state,
            recent_logs,
            log_file_excerpt,
        );
        self.error_dialog.enqueue(report);
        self.error_window_focus_requested = true;
        // The error window owns the detailed error; never leave a short inline
        // error or stale authority/queue pin behind.
        self.model.shell.message.clear();
        self.send_status_shown = None;
        self.pending_send_status = None;
        self.send_authority_shown = None;
        if let Some(waker) = &self.waker {
            waker.wake();
        }
    }

    fn error_app_info(&self) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push(format!(
            "应用: {} / HybridFileXfer receiver {}",
            super::PRODUCT_NAME,
            env!("CARGO_PKG_VERSION")
        ));
        if let Ok(exe) = std::env::current_exe() {
            lines.push(format!("可执行文件: {}", exe.display()));
            if let Ok(meta) = std::fs::metadata(&exe) {
                lines.push(format!(
                    "可执行文件元数据: {} 字节 / 修改时间 {:?}",
                    meta.len(),
                    meta.modified().ok()
                ));
            }
        }
        lines.push(format!("进程 ID: {}", std::process::id()));
        lines.push(format!(
            "系统/架构: {} / {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
        if let Ok(cwd) = std::env::current_dir() {
            lines.push(format!("工作目录: {}", cwd.display()));
        }
        lines.push(format!("启动模式: {:?}", self.profile.startup.mode));
        lines.push(format!("隔离数据目录: {}", self.profile.data_dir.display()));
        lines.push(format!(
            "隔离配置路径: {}",
            self.profile.config_path.display()
        ));
        lines.push(format!("隔离日志路径: {}", self.profile.log_path.display()));
        lines.push(format!(
            "命令行参数: {:?}",
            std::env::args_os().skip(1).collect::<Vec<_>>()
        ));
        lines
    }

    fn error_runtime_state(&self) -> Vec<String> {
        let snapshot = self.lifecycle.snapshot();
        let config = self.lifecycle.config();
        let mut lines = Vec::new();
        lines.push(format!(
            "生命周期: phase={:?}, generation={:?}",
            snapshot.phase, snapshot.generation
        ));
        if snapshot.sessions.is_empty() {
            lines.push("会话: （当前无会话）".to_owned());
        } else {
            for (key, state) in &snapshot.sessions {
                lines.push(format!("会话 {key}: {state:?}"));
            }
        }
        lines.push(format!(
            "引擎最近失败(receiver::last_failure): {:?}",
            receiver::last_failure()
        ));
        lines.push(format!(
            "引擎失败进度(receiver::failure_percent): {:?}",
            receiver::failure_percent()
        ));
        lines.push(format!(
            "控制标志: receiving={} sending={} paused={} cancel_requested={}",
            control::receiving(),
            control::sending(),
            control::paused(),
            control::cancel_requested()
        ));
        lines.push(format!(
            "配对阶段: {:?}, 本轮失败已报告={}",
            self.pair.as_ref().and_then(PairAdapter::phase),
            self.pair_error_reported
        ));
        lines.push(format!("扫码窗口占用: {}", self.qr.is_open()));
        lines.push(format!("发送选择状态: {}", self.send_host.status_text()));
        lines.push(format!("托盘状态(实际可用): {}", self.model.settings.tray));
        lines.push(format!("接收回执帧: {:#?}", self.receipt_host.frame()));
        lines.push(format!("发送回执帧: {:#?}", self.send_receipt_host.frame()));
        let active_send = self.send_progress_monitor.active_snapshots();
        lines.push(format!("活动发送进度快照数: {}", active_send.len()));
        for (index, snapshot) in active_send.iter().enumerate() {
            lines.push(format!("活动发送进度快照[{index}]: {snapshot:#?}"));
        }
        lines.push(format!(
            "配置: port={} receive_dir={:?} adb_path={:?} device={:?} service_component={:?} secure_pairing={} max_devices={} minimize_to_tray={} sendto={} theme_mode={} use_system_accent={} speed_limit_mb={} device_speed_limits={:?}",
            config.port,
            config.receive_dir,
            config.adb_path,
            config.device,
            config.service_component,
            config.secure_pairing,
            config.max_devices,
            config.minimize_to_tray,
            config.sendto,
            config.theme_mode,
            config.use_system_accent,
            config.speed_limit_mb,
            config.device_speed_limits,
        ));
        lines.push(format!(
            "主界面状态: message={:?} notice={:?} pin_hint={:?} tab={:?}",
            self.model.shell.message,
            self.model.shell.notice_text,
            self.model.shell.pin_hint,
            self.model.shell.tab,
        ));
        lines
    }

    /// Detect newly projected failed/interrupted/unconfirmed receive receipts.
    /// Completed, InProgress and explicit user Cancelled outcomes never pop an
    /// error window. Each exact (generation, device, operation, state) tuple is
    /// reported once while it remains visible in the projection.
    fn report_new_receive_failures(&mut self) {
        let frame = self.receipt_host.frame().clone();
        let mut pending: Vec<(&'static str, String, Vec<String>)> = Vec::new();
        for receipt in &frame.receipts {
            match receipt.state {
                ReceiptState::InProgress
                | ReceiptState::Finished(ReceiveOutcome::Completed)
                | ReceiptState::Finished(ReceiveOutcome::Cancelled(_)) => continue,
                _ => {}
            }
            let key = format!(
                "{}:{}:{}:{:?}",
                receipt.generation, receipt.device, receipt.operation, receipt.state
            );
            if !self.reported_receive_errors.insert(key) {
                continue;
            }
            let view = terminal_snapshot(receipt, None);
            let note = view
                .as_ref()
                .map(|snapshot| snapshot.summary_text.clone())
                .unwrap_or_default();
            let mut details = vec![format!(
                "接收回执: generation={} operation={} device={:?} state={:?}",
                receipt.generation, receipt.operation, receipt.device, receipt.state
            )];
            if let Some(snapshot) = &view {
                details.push(format!(
                    "窗口终态: done={} failed={} interrupted={} unconfirmed={} ended_by_cancel={}",
                    snapshot.done,
                    snapshot.failed,
                    snapshot.interrupted,
                    snapshot.unconfirmed,
                    snapshot.ended_by_cancel
                ));
                for op in &snapshot.ops {
                    details.push(format!(
                        "操作: id={:?} action={:?} detail={:?} fail={:?} percent={} speed={:?} file={:?}",
                        op.id, op.action_text, op.detail_text, op.fail_text, op.percent, op.speed_text, op.file_name
                    ));
                }
            }
            if let Some(reason) = receiver::last_failure() {
                details.push(format!("receiver::last_failure(): {reason}"));
                details.push(format!(
                    "receiver::failure_percent(): {:?}",
                    receiver::failure_percent()
                ));
            } else {
                details.push(
                    "receiver::last_failure(): 核心未记录额外原因（底层连接/校验错误请查看隔离日志尾部）".to_owned(),
                );
            }
            details.push(format!("窗口提示原文: {note}"));
            let (category, summary) = match receipt.state {
                ReceiptState::Finished(ReceiveOutcome::LocalFailure) => (
                    "接收失败",
                    receiver::last_failure().unwrap_or_else(|| {
                        format!("本机接收失败：{note}（底层原因见导出日志与运行状态）")
                    }),
                ),
                ReceiptState::Finished(ReceiveOutcome::PeerRejected) => (
                    "接收失败",
                    format!("手机报告接收或校验失败：{note}（底层原因见导出日志与运行状态）"),
                ),
                ReceiptState::Finished(ReceiveOutcome::Interrupted) => (
                    "接收已中断",
                    format!("接收已中断：{note}（通道断开/超时等详细原因见日志尾部）"),
                ),
                ReceiptState::Finished(ReceiveOutcome::Unconfirmed) => {
                    ("接收结果未确认", format!("接收结果未确认：{note}"))
                }
                ReceiptState::Uncertain(reason) => (
                    "接收结果未确认（回执异常）",
                    format!("接收回执异常（{reason:?}）：{note}"),
                ),
                _ => continue,
            };
            pending.push((category, summary, details));
        }
        for (category, summary, details) in pending {
            self.report_error(category, summary, details);
        }
    }

    /// Open/focus the independent error window while reports are queued, and
    /// close it once all reports have been dismissed or the app is quitting.
    fn sync_error_dialog(&mut self, app: &mut AppControl<'_>) {
        let window = pilot_error::error_window();
        let present = app.windows().contains(&window);
        if self.closing || !self.error_dialog.has_active() {
            self.error_window_requested = false;
            self.error_window_focus_requested = false;
            if present {
                app.close_window(window);
            }
        } else if present {
            self.error_window_requested = false;
            if std::mem::take(&mut self.error_window_focus_requested) {
                app.focus_window(window);
            }
        } else if self.error_window_requested {
            // The OS refused to create the error window. Do not spin retrying:
            // preserve a fallback line in the main window and keep the full
            // report available in the isolated log.
            self.error_window_requested = false;
            self.error_window_focus_requested = false;
            if let Some(report) = self.error_dialog.active() {
                log::error(&format!(
                    "[CPUI 错误] 独立错误窗口不可用，摘要={}；详情={}",
                    report.summary, report.category
                ));
                self.model.shell.message = report.summary.clone();
            }
        } else {
            let (width, height) = pilot_error::ERROR_WINDOW_SIZE;
            self.error_window_requested = true;
            self.error_window_focus_requested = true;
            app.open_window(
                window,
                Options::new(pilot_error::ERROR_WINDOW_TITLE)
                    .size(width, height)
                    .min_size(width, height)
                    .appearance(appearance(self.model.settings.theme)),
            );
        }
    }

    fn refresh_interval(&self) -> Option<Duration> {
        refresh_interval(
            self.lifecycle.phase() != LifecyclePhase::Stopped
                || self.tray.needs_pulse()
                || self.send_history_open,
            self.receive_windows.has_live_panels() || self.send_progress_windows.has_live_panels(),
        )
    }

    /// The pause/resume chip is only drawn while the host can route it to a
    /// real, attributable receive. Visibility and click both use these guards.
    fn pause_controls_open(&self) -> bool {
        !self.closing
            && self
                .receive_windows
                .pause_available(&self.lifecycle.snapshot())
    }

    /// Release a process-wide pause flag that outlived its live receive or
    /// engine generation. ReceivingGuard::drop also resets it; this closes the
    /// stop/end interval on the UI thread before the next frame is projected.
    fn reconcile_receive_pause(&mut self, engine: &LifecycleSnapshot) {
        if self.receive_windows.pause_facts(engine).needs_release() {
            // Host cleanup owns this clear; an old cancel dialog token must not
            // later restore/unpause anything on top of it.
            self.auto_pause.forget();
            control::pause(false);
            log::info("CPUI 接收已结束或引擎已停止：清除残留的暂停标志");
        }
    }

    /// Forgets any cancel dialog and its host token without calling the core
    /// end API. Used only when another host action already issues a manual
    /// `control::pause(false)`/cancel/reset that clears the core dialog hold:
    /// quit, Stop, legacy-receiver takeover or pair-engine stop. The old
    /// dialog/token can never touch a later hold.
    fn discard_cancel_dialog(&mut self) {
        self.receive_windows.abandon_cancel_ask();
        self.cancel_dialog_token = None;
        self.auto_pause.forget();
        self.cancel_dialog_requested = false;
        self.receive_windows.abandon_close_ask();
        self.receive_close_dialog_requested = false;
    }

    /// Forget only the independent PC-send cancel confirmation. Never touches
    /// the receive AutoPauseHold/tokens or any control flag.
    fn abandon_send_cancel(&mut self) {
        self.send_progress_windows.abandon_cancel_ask();
        self.send_cancel_dialog_requested = false;
    }

    /// Forget only the title-bar close confirmation of a send progress window.
    /// It hides nothing and touches no control flag, pause ownership or token.
    fn abandon_send_close(&mut self) {
        self.send_progress_windows.abandon_close_ask();
        self.send_close_dialog_requested = false;
    }

    /// Forget only the title-bar close confirmation of a receive progress window.
    fn abandon_receive_close(&mut self) {
        self.receive_windows.abandon_close_ask();
        self.receive_close_dialog_requested = false;
    }

    /// Ends a non-confirming confirmation (Continue/Escape/title close/expiry/
    /// window failure). Only a still-active host token that owns the automatic
    /// pause (`begin_cancel_dialog_pause` returned true) asks the core once via
    /// `control::end_cancel_dialog_pause`; a dialog opened while already paused
    /// owns no hold and never calls end. The host never reads `paused()` to
    /// decide a resume and never calls `control::pause(false)` here. The core
    /// keeps a confirmed/forming phone pause or manual pause and reports
    /// Resumed/LeftPaused/Stale; stale host tokens never touch the core hold.
    fn restore_cancel_auto_pause(&mut self, token: Option<u64>, why: &str) -> CancelPauseOutcome {
        let outcome = release_dialog_pause(
            &mut self.auto_pause,
            token,
            control::end_cancel_dialog_pause,
        );
        match outcome {
            CancelPauseOutcome::Core(control::DialogPauseRelease::Resumed) => {
                log::info(&format!(
                    "CPUI 取消确认框：{why}，已恢复取消前的运行状态（核心释放对话框自动暂停）"
                ));
            }
            CancelPauseOutcome::Core(control::DialogPauseRelease::LeftPaused) => {
                log::info(&format!(
                    "CPUI 取消确认框：{why}，保持暂停（手机暂停/正在确认或手动接管；已交核心按后续状态决定，不重复释放）"
                ));
            }
            CancelPauseOutcome::Core(control::DialogPauseRelease::Stale) => {
                log::info(&format!(
                    "CPUI 取消确认框：{why}，核心已无本对话框的自动暂停（已由手动/核心/新一轮接管，不写暂停位）"
                ));
            }
            CancelPauseOutcome::KeptOriginalPause => {
                log::info(&format!(
                    "CPUI 取消确认框：{why}，不解除暂停（打开前已暂停或已由手动/核心接管；本框未安装自动暂停，不调用核心释放）"
                ));
            }
            CancelPauseOutcome::StaleHostToken => {
                // An old dialog, manual override, confirmation handoff or
                // core/phone resume already finalized this token.
            }
        }
        outcome
    }

    /// Keeps the independent confirmation window in sync with the one-shot
    /// target held by `ReceiveWindows`. It opens only for a validated pending
    /// target, closes as soon as the real core/round no longer matches, and
    /// never commits any cancel itself. Non-confirming closures only ask the
    /// core (for that exact owning dialog token) to release its dialog pause.
    fn sync_cancel_dialog(&mut self, app: &mut AppControl<'_>, engine: &LifecycleSnapshot) {
        let window = cancel_ask_window();
        let present = app.windows().contains(&window);
        if self.closing {
            // begin_quit already cleared the real pause; never restore here.
            self.discard_cancel_dialog();
        } else if let Some(refusal) = self.receive_windows.expire_cancel_ask(engine) {
            log::warn(&format!(
                "CPUI 取消确认框已自动关闭（未取消本轮）：{refusal:?}"
            ));
            self.cancel_dialog_requested = false;
            let token = self.cancel_dialog_token.take();
            self.restore_cancel_auto_pause(token, "目标已失效");
        }
        let pending = self.receive_windows.pending_cancel().cloned();
        match pending {
            None => {
                self.cancel_dialog_requested = false;
                // Pending may have been cleared by panel dismissal/retirement or
                // a close path that did not run dialog UI: never leave the
                // transient auto pause stuck. A stale/confirmed token is a no-op.
                let token = self.cancel_dialog_token.take();
                self.restore_cancel_auto_pause(token, "确认已结束");
                if present {
                    app.close_window(window);
                }
            }
            Some(_) if present => {
                self.cancel_dialog_requested = true;
            }
            Some(target) => {
                if self.cancel_dialog_requested {
                    // Either the native dialog disappeared (its own title-bar ×)
                    // or CPUI accepted the open but no window appeared. Both are
                    // non-confirming closures: consume the ask as Continue and
                    // release only an auto pause still owned by this dialog token.
                    log::info("CPUI 取消确认窗已关闭或不可用：已撤回本次取消确认（不取消本轮）");
                    self.receive_windows.abandon_cancel_ask();
                    self.cancel_dialog_requested = false;
                    let token = self.cancel_dialog_token.take();
                    self.restore_cancel_auto_pause(token, "确认窗关闭或不可用");
                    app.waker().wake();
                } else {
                    self.cancel_dialog_requested = true;
                    let options = cancel_dialog_options(&target, self.model.settings.theme);
                    app.open_window(window, options);
                    app.focus_window(window);
                }
            }
        }
    }

    /// Keeps the independent PC-send cancel confirmation synchronized with its
    /// one-shot pending target. It opens only for the exact validated round,
    /// closes on Continue/expiry/panel loss/retirement/quit, and never touches
    /// any control flag, pause hold, receive token or PC source file.
    fn sync_send_cancel_dialog(&mut self, app: &mut AppControl<'_>, engine: &LifecycleSnapshot) {
        let window = send_cancel_ask_window();
        let present = app.windows().contains(&window);
        if self.closing {
            self.abandon_send_cancel();
            if present {
                app.close_window(window);
            }
            return;
        }
        let facts = SendingPauseFacts::capture(engine);
        let active = self.send_progress_monitor.active_snapshots();
        if let Some(refusal) = self
            .send_progress_windows
            .expire_cancel_ask(&facts, &active)
        {
            log::warn(&format!(
                "CPUI 发送取消确认框已自动关闭（未取消发送）：{refusal:?}"
            ));
            self.send_cancel_dialog_requested = false;
        }
        let pending = self.send_progress_windows.pending_cancel().cloned();
        match pending {
            None => {
                self.send_cancel_dialog_requested = false;
                if present {
                    app.close_window(window);
                }
            }
            Some(_) if present => {
                self.send_cancel_dialog_requested = true;
            }
            Some(pending) => {
                if self.send_cancel_dialog_requested {
                    log::info("CPUI 发送取消确认窗已关闭或不可用：撤回本次取消确认（未取消发送、未改变暂停状态）");
                    self.send_progress_windows.abandon_cancel_ask();
                    self.send_cancel_dialog_requested = false;
                    app.waker().wake();
                } else {
                    self.send_cancel_dialog_requested = true;
                    let options =
                        send_cancel_dialog_options(pending.origin, self.model.settings.theme);
                    app.open_window(window, options);
                    app.focus_window(window);
                }
            }
        }
    }

    /// Resolve the PC-send cancel confirmation. Continue/Escape/title close
    /// only consumes the ask: no control call, no pause change. Keep/Discard
    /// re-fetch fresh lifecycle facts + active rounds, then the pure one-shot
    /// resolver invokes the real control::cancel_send closure at most once.
    fn resolve_send_cancel_choice(&mut self, choice: cancel::Choice) {
        self.send_cancel_dialog_requested = false;
        if choice == cancel::Choice::Continue {
            if self.send_progress_windows.abandon_cancel_ask() {
                log::info("CPUI 发送取消确认框：继续发送（不取消、不改变暂停状态）");
            }
            return;
        }
        let lifecycle = self.lifecycle.snapshot();
        let facts = SendingPauseFacts::capture(&lifecycle);
        let active = self.send_progress_monitor.active_snapshots();
        let outcome =
            self.send_progress_windows
                .resolve_cancel_ask(choice, &facts, &active, |discard| {
                    let control_choice = if discard {
                        control::CancelChoice::Discard
                    } else {
                        control::CancelChoice::Keep
                    };
                    control::cancel_send(control_choice)
                });
        match outcome {
            SendCancelOutcome::Continue => {
                log::info("CPUI 发送取消确认框：继续发送（不取消、不改变暂停状态）");
            }
            SendCancelOutcome::Stale(refusal) => {
                log::warn(&format!("CPUI 发送取消确认已过期，未提交：{refusal:?}"));
                self.apply_send_status(
                    "取消发送未执行：发送状态已变化，请以实际结果为准".to_owned(),
                    false,
                );
            }
            SendCancelOutcome::RejectedByCore { target, discard } => {
                log::warn(&format!(
                    "CPUI 取消发送未被核心受理（discard={discard} round={}）：不重试、不二次调用",
                    target.round_id
                ));
                self.apply_send_status(
                    "取消发送未获受理，未重复提交；请以实际结果为准".to_owned(),
                    false,
                );
            }
            SendCancelOutcome::Accepted { target, discard } => {
                if discard {
                    log::info(&format!(
                        "CPUI 取消发送已受理（round={}）：仅请求手机删除本轮已接收文件及续传记录（可能含已写完文件）；手机未确认前不代表已删除，PC 源文件不受影响",
                        target.round_id
                    ));
                } else {
                    log::info(&format!(
                        "CPUI 取消发送已受理（round={}）：仅请求手机尽量保留已收部分/续传记录以便续传，不保证保留；PC 源文件不受影响",
                        target.round_id
                    ));
                }
            }
        }
    }

    /// Keep the independent “关闭进度窗口？” confirmation in sync with its
    /// one-shot pending ask. It opens only for a validated title-bar close of a
    /// live unique send panel, closes on Return/Escape/title-bar close/expiry/
    /// origin retirement/quit, and by itself neither hides the panel nor changes
    /// any pause/cancel flag or receive token.
    fn sync_send_close_dialog(&mut self, app: &mut AppControl<'_>, engine: &LifecycleSnapshot) {
        let window = send_close_ask_window();
        let present = app.windows().contains(&window);
        if self.closing {
            self.abandon_send_close();
            if present {
                app.close_window(window);
            }
            return;
        }
        let facts = SendingPauseFacts::capture(engine);
        let active = self.send_progress_monitor.active_snapshots();
        if let Some(refusal) = self.send_progress_windows.expire_close_ask(&facts, &active) {
            log::warn(&format!(
                "CPUI 关闭发送进度窗确认已自动撤回（未隐藏、未取消发送）：{refusal:?}"
            ));
            self.send_close_dialog_requested = false;
        }
        let pending = self.send_progress_windows.close_pending().cloned();
        match pending {
            None => {
                self.send_close_dialog_requested = false;
                if present {
                    app.close_window(window);
                }
            }
            Some(_) if present => {
                self.send_close_dialog_requested = true;
            }
            Some(pending) => {
                if self.send_close_dialog_requested {
                    log::info("CPUI 关闭发送进度窗确认窗已关闭或不可用：撤回本次关闭询问（进度窗保持显示，未隐藏、未取消、未改变暂停状态）");
                    self.abandon_send_close();
                    app.waker().wake();
                } else {
                    self.send_close_dialog_requested = true;
                    app.open_window(
                        window,
                        send_close_dialog_options(pending.origin, self.model.settings.theme),
                    );
                    app.focus_window(window);
                }
            }
        }
    }

    /// Hide one send progress panel locally, preserving the pre-existing safety
    /// rule for this window’s own pause: only an exact, still-unique, still-owned
    /// pause of this very window is restored via control::pause(false) before
    /// hiding; a phone/remote pause or a stale/foreign/multi-round ownership is
    /// only hidden and never auto-resumed. Never cancels or clears terminal state.
    fn hide_send_progress_window(&mut self, window: Window) -> bool {
        let lifecycle = self.lifecycle.snapshot();
        let facts = SendingPauseFacts::capture(&lifecycle);
        let active = self.send_progress_monitor.active_snapshots();
        if self
            .send_progress_windows
            .dismiss_requires_resume(window, &facts, &active)
        {
            control::pause(false);
            self.send_progress_windows.clear_owned_pause();
            log::info("CPUI 关闭本窗发起的暂停发送进度窗：先恢复发送再隐藏");
        }
        let dismissed = self.send_progress_windows.dismiss(window);
        if dismissed {
            // Model removal is not an OS close: request the real native window
            // close (drained by update) so “后台继续” never leaves a ghost window.
            self.transfer_native_closes.request(window);
            if let Some(waker) = &self.waker {
                waker.wake();
            }
        }
        dismissed
    }

    /// Resolve the title-bar close question once. ContinueInBackground only
    /// hides the origin panel through the existing owned-pause rule above.
    /// CancelTransfer only hands over to the existing independent cancel
    /// confirmation (which still needs Keep/Discard); the core is never called
    /// here and no PC source file is ever touched.
    fn resolve_send_close_choice(&mut self, decision: SendCloseDecision) {
        self.send_close_dialog_requested = false;
        let lifecycle = self.lifecycle.snapshot();
        let facts = SendingPauseFacts::capture(&lifecycle);
        let active = self.send_progress_monitor.active_snapshots();
        match self
            .send_progress_windows
            .resolve_close_ask(decision, &facts, &active)
        {
            SendCloseResolution::DismissInBackground { origin } => {
                if self.hide_send_progress_window(origin) {
                    log::info("CPUI 关闭发送进度窗确认：后台继续传输，仅隐藏进度窗（未取消发送）");
                }
            }
            SendCloseResolution::CancelConfirmationOpened { target } => {
                self.send_cancel_dialog_requested = false;
                log::info(&format!(
                    "CPUI 关闭发送进度窗确认：选择取消传输（round={}），转入独立取消确认；尚未取消，电脑源文件不受影响",
                    target.round_id
                ));
            }
            SendCloseResolution::CancelUnavailable(refusal) => {
                log::warn(&format!(
                    "CPUI 关闭发送进度窗确认：取消传输当前不可用（未取消、进度窗保持显示）：{refusal:?}"
                ));
                if decision == SendCloseDecision::CancelTransfer {
                    self.apply_send_status(
                        "取消发送未执行：发送状态已变化，请以实际结果为准".to_owned(),
                        false,
                    );
                }
            }
            SendCloseResolution::Stale(refusal) => {
                log::warn(&format!(
                    "CPUI 关闭发送进度窗确认已过期（未提交取消；进度窗仅随真实状态收尾）：{refusal:?}"
                ));
                if decision == SendCloseDecision::CancelTransfer {
                    self.apply_send_status(
                        "取消发送未执行：发送状态已变化，请以实际结果为准".to_owned(),
                        false,
                    );
                }
            }
        }
    }

    /// Draw the independent title-bar close confirmation of a live send
    /// progress window. Return/Escape/title-bar close only consumes the ask.
    /// ContinueInBackground hides only on the model’s validated resolution;
    /// CancelTransfer only opens the existing Keep/Discard confirmation.
    fn send_close_dialog_ui(&mut self, ui: &mut Ui<'_>) {
        if self.closing {
            self.abandon_send_close();
            ui.close_window();
            return;
        }
        let lifecycle = self.lifecycle.snapshot();
        let facts = SendingPauseFacts::capture(&lifecycle);
        let active = self.send_progress_monitor.active_snapshots();
        if let Some(refusal) = self.send_progress_windows.expire_close_ask(&facts, &active) {
            log::warn(&format!(
                "CPUI 关闭发送进度窗确认已失效并返回（未隐藏、未取消发送）：{refusal:?}"
            ));
            self.send_close_dialog_requested = false;
            ui.close_window();
            ui.waker().wake();
            return;
        }
        let Some(view) = self.send_progress_windows.close_ask_view(&facts, &active) else {
            self.send_close_dialog_requested = false;
            ui.close_window();
            return;
        };
        ui.set_appearance(appearance(self.model.settings.theme));
        let theme = CancelTheme::from_dark(self.model.shell.dark);
        let Some(choice) = show_send_close_ask(ui, &theme, view.background, view.cancel_available)
        else {
            return;
        };
        match choice {
            SendCloseUi::ReturnToProgress => {
                self.send_close_dialog_requested = false;
                if self.send_progress_windows.abandon_close_ask() {
                    log::info(
                        "CPUI 关闭发送进度窗确认：返回进度窗（未隐藏、未取消、未改变暂停状态）",
                    );
                }
            }
            SendCloseUi::CancelTransfer => {
                log::info("CPUI 关闭发送进度窗确认：选择取消传输（仅转入独立取消确认）");
                self.resolve_send_close_choice(SendCloseDecision::CancelTransfer);
            }
            SendCloseUi::ContinueInBackground => {
                log::info("CPUI 关闭发送进度窗确认：选择后台继续传输");
                self.resolve_send_close_choice(SendCloseDecision::ContinueInBackground);
            }
        }
        ui.close_window();
        ui.waker().wake();
    }

    /// Keep the receive “关闭接收窗口？” confirmation in sync with its one-shot
    /// pending ask. It opens only for a validated title-bar close of a live
    /// receive panel, closes on Return/Escape/title-bar close/expiry/retirement/
    /// quit, and never hides or changes any pause/cancel flag by itself.
    fn sync_receive_close_dialog(&mut self, app: &mut AppControl<'_>, engine: &LifecycleSnapshot) {
        let window = receive_close_ask_window();
        let present = app.windows().contains(&window);
        if self.closing {
            self.abandon_receive_close();
            if present {
                app.close_window(window);
            }
            return;
        }
        if let Some(refusal) = self.receive_windows.expire_close_ask(engine) {
            log::info(&format!(
                "CPUI 关闭接收进度窗确认已自动撤回（进度窗保持显示，未隐藏、未取消接收）：{refusal:?}"
            ));
            self.receive_close_dialog_requested = false;
        }
        let pending = self.receive_windows.pending_close().cloned();
        match pending {
            None => {
                self.receive_close_dialog_requested = false;
                if present {
                    app.close_window(window);
                }
            }
            Some(_) if present => {
                self.receive_close_dialog_requested = true;
            }
            Some(pending) => {
                if self.receive_close_dialog_requested {
                    log::info("CPUI 关闭接收进度窗确认窗已关闭或不可用：撤回本次关闭询问（进度窗保持显示，接收未受影响）");
                    self.abandon_receive_close();
                    app.waker().wake();
                } else {
                    self.receive_close_dialog_requested = true;
                    app.open_window(
                        window,
                        receive_close_dialog_options(pending.origin, self.model.settings.theme),
                    );
                    app.focus_window(window);
                }
            }
        }
    }

    /// Old local-only hide of one receive progress panel, now also closing the
    /// exact native window after a confirmed background choice. Preserves the
    /// existing safety rule: if process pause is active and this is the last
    /// live receive panel, resume first so no invisible paused transfer remains
    /// with no visible continue entry. Never cancels, deletes or acknowledges.
    fn hide_receive_window(&mut self, window: Window) -> bool {
        let last_live_panel = self.receive_windows.is_last_live_panel(window);
        let resume_first = resumes_before_dismiss(control::paused(), last_live_panel);
        if resume_first {
            // Manual window close takes priority over any pending cancel
            // confirmation's automatic pause.
            self.auto_pause.manual_override();
            control::pause(false);
            self.model.shell.message =
                "关闭暂停中的接收窗口：已恢复接收（隐藏窗口不会让传输停在后台）".to_owned();
            log::info("CPUI 关闭暂停中的接收窗口：先恢复接收再隐藏窗口");
        }
        let dismissed = self.receive_windows.dismiss_with_identity(window);
        if let Some((key, op)) = &dismissed {
            // Hide only the exact current receipt operation. Late finishes
            // and raw-complete telemetry cannot reopen this same round; a
            // genuinely newer Started operation may open a new one.
            let _ = self.receipt_host.note_window_dismissed(key, op);
        }
        let hidden = dismissed.is_some();
        if hidden {
            // Model removal alone never reaches CPUI; update drains this exact
            // origin through AppControl::close_window.
            self.transfer_native_closes.request(window);
        }
        if (resume_first || hidden) && !self.closing {
            if let Some(waker) = &self.waker {
                waker.wake();
            }
        }
        hidden
    }

    /// Resolve the receive title-bar close question once. Background only hides
    /// through the preserved last-paused-window rule. CancelReceive only binds
    /// the existing independent Keep/Discard receive confirmation and installs
    /// the same core-owned dialog pause as its × chip; the core is never called
    /// to cancel/delete here and phone source files are never touched.
    fn resolve_receive_close_choice(&mut self, decision: ReceiveCloseDecision) {
        self.receive_close_dialog_requested = false;
        let engine = self.lifecycle.snapshot();
        match self.receive_windows.resolve_close_ask(decision, &engine) {
            ReceiveCloseResolution::DismissInBackground { origin } => {
                if self.hide_receive_window(origin) {
                    log::info("CPUI 关闭接收进度窗确认：后台继续接收，仅隐藏进度窗（未取消接收）");
                }
            }
            ReceiveCloseResolution::CancelConfirmationOpened { target: _target } => {
                let core_owned = control::begin_cancel_dialog_pause();
                let (token, owns_pause) = self.auto_pause.on_cancel_requested(core_owned);
                self.cancel_dialog_token = Some(token);
                self.cancel_dialog_requested = false;
                if owns_pause {
                    log::info("CPUI 关闭接收进度窗确认：选择取消接收，已立即自动暂停并打开独立取消确认框；尚未取消");
                } else {
                    log::info("CPUI 关闭接收进度窗确认：选择取消接收，打开独立取消确认框；此前已暂停则保持，尚未取消");
                }
            }
            ReceiveCloseResolution::CancelUnavailable(refusal) => {
                log::warn(&format!(
                    "CPUI 关闭接收进度窗确认：取消接收当前不可用（未取消、进度窗保持显示）：{refusal:?}"
                ));
            }
            ReceiveCloseResolution::Stale(refusal) => {
                log::warn(&format!(
                    "CPUI 关闭接收进度窗确认已过期（未取消；进度窗仅随真实状态收尾）：{refusal:?}"
                ));
            }
        }
    }

    /// Draw the independent title-bar close confirmation of a live receive
    /// progress window. Return/Escape/confirmation title-bar close only consumes
    /// the ask; CancelReceive only opens the existing Keep/Discard dialog and
    /// ContinueInBackground only hides after model validation.
    fn receive_close_dialog_ui(&mut self, ui: &mut Ui<'_>) {
        if self.closing {
            self.abandon_receive_close();
            ui.close_window();
            return;
        }
        let engine = self.lifecycle.snapshot();
        if let Some(refusal) = self.receive_windows.expire_close_ask(&engine) {
            log::warn(&format!(
                "CPUI 关闭接收进度窗确认已失效并返回（未隐藏、未取消接收）：{refusal:?}"
            ));
            self.receive_close_dialog_requested = false;
            ui.close_window();
            ui.waker().wake();
            return;
        }
        let Some(view) = self
            .receive_windows
            .close_ask_view(&engine, control::paused())
        else {
            self.receive_close_dialog_requested = false;
            ui.close_window();
            return;
        };
        ui.set_appearance(appearance(self.model.settings.theme));
        let theme = CancelTheme::from_dark(self.model.shell.dark);
        let Some(choice) =
            show_receive_close_ask(ui, &theme, view.background, view.cancel_available)
        else {
            return;
        };
        match choice {
            ReceiveCloseUi::ReturnToProgress => {
                self.receive_close_dialog_requested = false;
                if self.receive_windows.abandon_close_ask() {
                    log::info(
                        "CPUI 关闭接收进度窗确认：返回进度窗（未隐藏、未取消接收、未改变暂停状态）",
                    );
                }
            }
            ReceiveCloseUi::CancelReceive => {
                log::info("CPUI 关闭接收进度窗确认：选择取消接收（仅转入独立取消确认）");
                self.resolve_receive_close_choice(ReceiveCloseDecision::CancelReceive);
            }
            ReceiveCloseUi::ContinueInBackground => {
                log::info("CPUI 关闭接收进度窗确认：选择后台继续接收");
                self.resolve_receive_close_choice(ReceiveCloseDecision::ContinueInBackground);
            }
        }
        ui.close_window();
        ui.waker().wake();
    }

    /// Draw the independent PC-send cancel confirmation using Direction::Send.
    /// It never auto-pauses, never calls begin/end_cancel_dialog_pause and never
    /// touches receive tokens. Any completed choice closes the dialog; only the
    /// pure resolver's valid Keep/Discard can reach control::cancel_send once.
    fn send_cancel_dialog_ui(&mut self, ui: &mut Ui<'_>) {
        if self.closing {
            self.abandon_send_cancel();
            ui.close_window();
            return;
        }
        let lifecycle = self.lifecycle.snapshot();
        let facts = SendingPauseFacts::capture(&lifecycle);
        let active = self.send_progress_monitor.active_snapshots();
        if let Some(refusal) = self
            .send_progress_windows
            .expire_cancel_ask(&facts, &active)
        {
            log::warn(&format!(
                "CPUI 发送取消确认框已失效并关闭（未取消发送）：{refusal:?}"
            ));
            self.send_cancel_dialog_requested = false;
            ui.close_window();
            ui.waker().wake();
            return;
        }
        if self.send_progress_windows.pending_cancel().is_none() {
            self.send_cancel_dialog_requested = false;
            ui.close_window();
            return;
        }
        ui.set_appearance(appearance(self.model.settings.theme));
        let theme = CancelTheme::from_dark(self.model.shell.dark);
        let Some(choice) = cancel::show(ui, cancel::Direction::Send, &theme) else {
            return;
        };
        self.resolve_send_cancel_choice(choice);
        ui.close_window();
        ui.waker().wake();
    }

    /// Draws the separate cancel-confirmation window and turns its view choice
    /// into at most one real `control::cancel_receive`. Continue/Escape/title
    /// close never submit a cancel; they may only restore the real pause flag
    /// owned by this dialog token. Keep/Discard revalidate the exact target
    /// against fresh state, consume the one-shot receipt first, keep the pause
    /// for the core to unwind, and only then submit once; the core's bool and
    /// `note_cancel_accepted` keep the round from being submitted twice.
    fn cancel_dialog_ui(&mut self, ui: &mut Ui<'_>) {
        if self.closing {
            self.discard_cancel_dialog();
            ui.close_window();
            return;
        }
        if self.receive_windows.pending_cancel().is_none() {
            // Never paint a stale confirmation for a target that is already gone.
            // If its dialog had owned the transient pause, restore it here too.
            let token = self.cancel_dialog_token.take();
            self.restore_cancel_auto_pause(token, "确认已结束");
            ui.close_window();
            return;
        }
        let engine = self.lifecycle.snapshot();
        if let Some(refusal) = self.receive_windows.cancel_ask_refusal(&engine) {
            log::warn(&format!(
                "CPUI 取消确认框已失效并关闭（未取消本轮）：{refusal:?}"
            ));
            self.receive_windows.abandon_cancel_ask();
            self.cancel_dialog_requested = false;
            let token = self.cancel_dialog_token.take();
            self.restore_cancel_auto_pause(token, "目标已失效");
            ui.close_window();
            ui.waker().wake();
            return;
        }
        ui.set_appearance(appearance(self.model.settings.theme));
        let theme = CancelTheme::from_dark(self.model.shell.dark);
        let Some(choice) = cancel::show(ui, cancel::Direction::Receive, &theme) else {
            return;
        };
        // Any completed choice consumes the confirmation and closes the window.
        self.cancel_dialog_requested = false;
        let token = self.cancel_dialog_token.take();
        match choice {
            cancel::Choice::Continue => {
                self.receive_windows.abandon_cancel_ask();
                log::info("CPUI 取消确认框：继续（不取消本轮）");
                self.restore_cancel_auto_pause(token, "继续");
            }
            cancel::Choice::KeepProgress | cancel::Choice::DiscardPartial => {
                // Re-read the lifecycle generation at submit time, then let
                // resolve_cancel_ask re-read the real control flags as well.
                let engine = self.lifecycle.snapshot();
                match self.receive_windows.resolve_cancel_ask(choice, &engine) {
                    CancelResolution::Commit { target, choice } => {
                        // Confirmed cancellation keeps the pause for the core to
                        // unwind. Drop ownership first: never resume here, and
                        // never let a later stale close undo the next round.
                        let owned = match token {
                            Some(token) => self.auto_pause.on_confirmed(token),
                            None => {
                                self.auto_pause.forget();
                                false
                            }
                        };
                        if owned {
                            log::info(
                                "CPUI 取消确认框：已确认取消，保持暂停交给核心收尾（不提前恢复）",
                            );
                        }
                        if control::cancel_receive(choice) {
                            self.receive_windows.note_cancel_accepted(&target);
                            log::info(if choice == control::CancelChoice::Keep {
                                "CPUI 取消接收已受理：保留已收到的部分（可续传）"
                            } else {
                                "CPUI 取消接收已受理：电脑本地不保留，收尾时删除电脑上未传完的文件和续传记录；并通知手机端未保留已收到部分（CANCEL_DISCARD，不删除手机源文件；旧版手机 App 可能仍显示保留文案）"
                            });
                        } else {
                            log::warn("CPUI 取消接收未被核心受理（当前未在接收或这次取消已受理过），不重复提交");
                        }
                    }
                    CancelResolution::Continue => {
                        self.restore_cancel_auto_pause(token, "继续");
                    }
                    CancelResolution::Stale(refusal) => {
                        log::warn(&format!("CPUI 取消确认已过期，未提交：{refusal:?}"));
                        // Nothing was submitted: this dialog did not cancel, so
                        // restore its automatic pause like any other dismissal.
                        self.restore_cancel_auto_pause(token, "确认已过期");
                    }
                }
            }
        }
        ui.close_window();
        ui.waker().wake();
    }

    /// Applies a pause/resume intent from a receive window only after
    /// revalidating the live engine generation, the exact operation id and
    /// the real `control::receiving()/sending()/cancel*` guards. The view never
    /// writes control flags itself; `control::pause` is the only switch used.
    fn handle_receive_intent(&mut self, intent: ReceiveIntent, ui: &mut Ui<'_>) {
        match intent {
            ReceiveIntent::TogglePause { window, op } => {
                if self.closing {
                    log::warn("CPUI 暂停/继续被忽略：应用正在退出");
                    return;
                }
                let engine = self.lifecycle.snapshot();
                match self.receive_windows.pause_target(window, &op, &engine) {
                    Ok(desired) => {
                        // Manual pause/resume always wins over a pending cancel
                        // dialog's transient pause. Invalidate its ownership
                        // before writing the real flag so a later Continue/Esc/
                        // expiry cannot resume (or unpause a re-pause) for it.
                        let took_auto_pause = self.auto_pause.manual_override();
                        control::pause(desired);
                        log::info(if desired {
                            "CPUI 按钮：暂停"
                        } else {
                            "CPUI 按钮：继续"
                        });
                        if took_auto_pause {
                            log::info("CPUI 手动暂停/继续优先：取消确认框不再自动恢复暂停");
                        }
                    }
                    Err(refusal) => {
                        log::warn(&format!("CPUI 暂停/继续被忽略：{refusal:?}"));
                    }
                }
                // Either way sample again: an accepted toggle is projected from
                // control::paused() by the receive monitor, and a refused click
                // must not leave a stale chip on screen.
                ui.waker().wake();
            }
            ReceiveIntent::RequestCancel {
                window,
                op,
                sending,
            } => {
                if self.closing {
                    log::warn("CPUI 取消确认被忽略：应用正在退出");
                    return;
                }
                let engine = self.lifecycle.snapshot();
                match self
                    .receive_windows
                    .request_cancel(window, &op, sending, &engine)
                {
                    Ok(_target) => {
                        // Only a validated RequestCancel reaches here (real
                        // receive, live op, direction, generation, sole target).
                        // The core owns the local-only dialog pause source: begin
                        // immediately pauses a running receive without broadcasting
                        // to the phone and preserves manual/phone/remote-candidate
                        // sources. False means it was already paused (or another
                        // dialog hold exists): record the token but own nothing.
                        let core_owned = control::begin_cancel_dialog_pause();
                        let (token, owns_pause) = self.auto_pause.on_cancel_requested(core_owned);
                        self.cancel_dialog_token = Some(token);
                        self.cancel_dialog_requested = false;
                        if owns_pause {
                            log::info(
                                "CPUI 按钮：取消接收（已立即自动暂停并打开确认框；等用户选择）",
                            );
                        } else {
                            log::info(
                                "CPUI 按钮：取消接收（打开确认框；此前已暂停，保持暂停等用户选择）",
                            );
                        }
                    }
                    Err(refusal) => {
                        log::warn(&format!("CPUI 取消确认被忽略：{refusal:?}"));
                    }
                }
                // Wake so update opens the confirmation (or redraws without a
                // stale chip after a refused request).
                ui.waker().wake();
            }
            ReceiveIntent::Dismissed { key, op } => {
                // The view already hid its failed/interrupted/uncertain panel.
                // Tombstone only the matching receipt locally; never send a
                // cancellation, acknowledgement or deletion to the engine.
                if self.receipt_host.note_window_dismissed(&key, &op) {
                    log::info("CPUI 接收结果窗关闭：仅本地隐藏对应回执，不确认也不取消传输");
                }
                ui.waker().wake();
            }
        }
    }

    fn poll_engine(&mut self) -> LifecycleSnapshot {
        // The terminal ring is FIFO by real production order. Drain records
        // emitted before this poll BEFORE pushing any direct host notice or
        // authoritative send result below; otherwise an older backlog could be
        // appended behind a just-pushed result and evict it from the 512-line
        // ring. This only moves already-emitted records into memory.
        let _ = self.drain_terminal_logs();
        if self.lifecycle.phase() == LifecyclePhase::Running
            && pilot_profile::legacy_receiver_running()
        {
            // Stopping because another receiver took over: never restore an
            // old dialog's automatic pause onto that state.
            self.discard_cancel_dialog();
            self.abandon_send_cancel();
            control::pause(false);
            let _ = self.lifecycle.request_stop();
            self.report_error(
                "接收被其他实例接管",
                "检测到正式版 Slint 接收器已启动，正在停止 CPUI 试用接收",
                vec![
                    "原因: 正式版接收器与隔离 CPUI 试用不能同时运行；CPUI 已请求停止自身接收。"
                        .to_owned(),
                ],
            );
        }
        let update = self.lifecycle.poll();
        if self.qr_pairing_resume_pending
            && update.snapshot.is_running()
            && update
                .snapshot
                .sessions
                .values()
                .any(|state| matches!(state, hfx_receiver::engine::EngineState::Connected(_)))
        {
            // QR handshake has succeeded and persisted its trusted device;
            // keep PAIR authentication on for ADB/LAN auto-reconnects too.
            self.qr_pairing_resume_pending = false;
            resume_pairing_protection_from_trust(&self.profile.adb_search_dir);
        }
        for event in update.events {
            match event {
                LifecycleEvent::Stopped {
                    outcome: ReapOutcome::Panicked,
                    ..
                } => {
                    // The full panic message/location/backtrace is written by
                    // the installed panic hook into receiver.log; the report
                    // reads that tail and the complete lifecycle state.
                    self.report_error(
                        "接收引擎异常退出",
                        "接收引擎工作线程发生 panic 或未捕获崩溃，已异常停止",
                        vec![
                            "下一步: 在错误报告“隔离日志文件尾部”中搜索“发生 panic”“panic 栈”获取完整线程、位置和堆栈。".to_owned(),
                            "本次异常来自引擎线程 join 失败的权威 ReapOutcome::Panicked 事件（不是普通断开或用户停止）。".to_owned(),
                        ],
                    );
                }
                _ => {}
            }
        }
        // Bind only the real Running lifecycle generation, then ingest this
        // tick's non-blocking batch from that generation's unique Subscription.
        // Stopping/Stopped immediately retire the projection; late Completed
        // can never become a green terminal.
        self.receipt_host
            .apply_poll(&update.snapshot, update.receipt_batch);
        // 用户要求：传输完毕自动关闭接收进度/完成窗。只有这一代实时回执里
        // 明确 `Finished(Completed)` 的窗口会被本地收起并抑制旧遥测重开；
        // 失败/取消/未确认窗口仍按原设计保留提示，新一轮 Started 会正常再开窗。
        let completed_windows = self.receipt_host.auto_close_completed();
        if completed_windows > 0 {
            log::info(&format!(
                "CPUI 接收完成：已自动关闭 {} 个接收窗口",
                completed_windows
            ));
        }
        // The send direction has its own independent projection/channel. Feed
        // it only this poll's real `send_batch`; never route it to receive.
        let _ = self
            .send_receipt_host
            .apply_poll(&update.snapshot, update.send_batch);
        // Read-only per-round send progress: feed only this poll's real drained
        // telemetry batch and inject paused on every poll (also when batch is
        // None) so pause/resume baselines stay observable. Round lifetime is
        // per-round (real Stopped / GenerationEnded / matching authority
        // terminal below), never the process-global control::sending() flag:
        // a concurrent send finishing first must not retire another live round.
        let send_progress_paused = control::paused();
        let send_progress_frame = self.send_progress_monitor.apply_poll(
            &update.snapshot,
            update.send_progress_batch,
            send_progress_paused,
        );
        // Send-history records only carry the opaque round identity. Remember
        // the real local source roots from the matching CPUI-only plan so each
        // record can offer its local "open file location" button.
        for round in &send_progress_frame.rounds {
            self.send_history.observe_source_paths(
                round.generation,
                round.round_id,
                &round.device,
                &round.plan.source_paths,
            );
        }
        // Consume the authoritative notice outbox in the same poll. Waiting
        // for update would lose notices when main_ui's poll already took them.
        self.consume_send_authority_notices();
        self.report_new_receive_failures();
        pilot_devices::refresh(&mut self.model, &update.snapshot);
        let uses_auto = self.model.settings.mode == ConnectionMode::Auto;
        self.refresh_pin_candidates(uses_auto);
        pilot_pin::refresh(
            &mut self.model.shell,
            &update.snapshot,
            self.lifecycle.config().device.as_deref(),
            uses_auto,
        );
        let switch_candidate = pilot_pin::switch_candidate(
            &update.snapshot,
            self.lifecycle.config().device.as_deref(),
            uses_auto,
            &self.pin_alternatives,
        );
        pilot_pin::apply_switch_candidate(&mut self.model.shell, switch_candidate.as_deref());
        if update.snapshot.is_stopping() {
            self.model.shell.status_title = "正在停止接收…".to_owned();
            self.model.shell.status_sub.clear();
        }
        update.snapshot
    }

    fn prepare_start(&mut self, secure_requested: bool) -> Option<receive_request::StartRequest> {
        if self.closing || self.lifecycle.phase() != LifecyclePhase::Stopped {
            return None;
        }
        // A preceding QR round in this same process may have just added the
        // trusted phone after startup; pick that up before launching an engine.
        resume_pairing_protection_from_trust(&self.profile.adb_search_dir);
        if !self.no_pinned_start() {
            return None;
        }
        if pilot_profile::legacy_receiver_running() {
            self.report_error(
                "启动接收失败",
                "无法开始接收：检测到正式版 Slint 接收器正在运行",
                vec![
                    "原因: 正式版接收器与隔离 CPUI 试用不能同时运行。".to_owned(),
                    "处理: 请先完全退出正式版接收器，再回到 CPUI 点击开始接收。".to_owned(),
                ],
            );
            return None;
        }
        if let Err(error) = pilot_pair_scope::check_receive_directory(&self.profile.adb_search_dir)
        {
            self.report_error(
                "启动接收失败（隔离目录检查）",
                error.to_string(),
                vec![format!(
                    "程序/数据目录: {}",
                    self.profile.adb_search_dir.display()
                )],
            );
            return None;
        }
        if !secure_requested && !self.allow_ordinary_mode() {
            return None;
        }
        let specified_ip = (self.model.settings.mode == ConnectionMode::SpecifiedIp)
            .then_some(self.model.settings.ip.as_str());
        let parsed = receive_request::prepare(
            self.model.settings.port_text(),
            specified_ip,
            &self.model.shell.dir_text,
            |dir| std::fs::create_dir_all(dir),
        );
        match parsed {
            Ok(params) => Some(params),
            Err(error) => {
                let message = error.message();
                if matches!(error, receive_request::InvalidStart::Directory(_)) {
                    self.report_error(
                        "接收目录不可用",
                        message,
                        vec![
                            format!("接收目录: {}", self.model.shell.dir_text.trim()),
                            format!("端口草稿: {}", self.model.settings.port_text()),
                            "原因: 尝试创建接收文件夹失败；请检查路径、权限和磁盘状态。".to_owned(),
                        ],
                    );
                } else {
                    // Port / IP / empty-folder validation remains a short inline hint.
                    self.model.shell.message = message;
                }
                None
            }
        }
    }

    /// Process `--send-to <key>` requests without opening the picker. Only the
    /// exact Connected session named by the menu verb is accepted. Explorer
    /// launches legacy static verbs once per selected item, so requests for
    /// the same target are debounced and merged into one owned batch before
    /// enqueueing. If the receiver was just started, wait briefly for connect.
    fn process_direct_sendto(&mut self, snapshot: &LifecycleSnapshot) {
        if self.pending_sendto.is_empty() {
            return;
        }
        let mut waiting = VecDeque::new();
        let mut direct: BTreeMap<String, Vec<PendingSendTo>> = BTreeMap::new();
        while let Some(pending) = self.pending_sendto.pop_front() {
            match pending.request.target.clone() {
                None => waiting.push_back(pending),
                Some(_) if pending.request.paths.is_empty() => {
                    self.sendto_focus_requested = true;
                }
                Some(target) => direct.entry(target).or_default().push(pending),
            }
        }
        for (target, mut items) in direct {
            items.sort_by_key(|pending| pending.received_at);
            let Some(first) = items.first().map(|pending| pending.received_at) else {
                continue;
            };
            let latest = items
                .last()
                .map(|pending| pending.received_at)
                .unwrap_or(first);
            let total_paths: usize = items.iter().map(|p| p.request.paths.len()).sum();
            let connected = snapshot.is_running()
                && matches!(
                    snapshot.sessions.get(&target),
                    Some(hfx_receiver::engine::EngineState::Connected(_))
                );
            if !connected {
                if snapshot.phase == LifecyclePhase::Stopped
                    && items.iter().any(|pending| !pending.auto_start_tried)
                {
                    for pending in &mut items {
                        pending.auto_start_tried = true;
                    }
                    log::info(&format!(
                        "CPUI 发送到：目标设备 {target} 尚未连接，自动开始接收后等待连接"
                    ));
                    self.start_receiving();
                }
                if first.elapsed() < Duration::from_secs(20) {
                    waiting.extend(items);
                } else {
                    log::warn(&format!(
                        "CPUI 发送到：等待目标设备 {target} 连接超时，未入队"
                    ));
                    self.report_error(
                        "发送到",
                        format!("目标设备当前未连接：{target}（尚未入队）"),
                        vec![
                            format!("本次投递路径数量: {total_paths}"),
                            "来源: 右键菜单 → 多轨快传 → 设备子菜单。".to_owned(),
                            "请确认该手机/平板仍已连接，或重新右键选择当前设备。".to_owned(),
                        ],
                    );
                }
                continue;
            }
            if latest.elapsed() < DIRECT_SENDTO_QUIET {
                waiting.extend(items);
                continue;
            }
            let mut paths = Vec::new();
            let mut seen = BTreeSet::new();
            for pending in &items {
                for path in &pending.request.paths {
                    if seen.insert(path.clone()) {
                        paths.push(path.clone());
                    }
                }
            }
            if paths.is_empty() {
                continue;
            }
            let control = SendControlFacts::read();
            let mut sink = GlobalPendingSink;
            match self.send_host.offer_sendto_target(
                paths.clone(),
                &target,
                snapshot,
                control,
                &mut sink,
            ) {
                Ok(status) => {
                    log::info(&format!(
                        "CPUI 发送到：已按设备子菜单直接发往 {target}（{} 项，加入待发送队列）",
                        paths.len()
                    ));
                    self.apply_send_status(status, true);
                }
                Err(message) => {
                    log::warn(&format!("CPUI 发送到：直接发往 {target} 被拒绝：{message}"));
                    self.report_error(
                        "发送到",
                        message,
                        vec![
                            format!("目标设备: {target}"),
                            format!("本次投递路径数量: {}", paths.len()),
                            "来源: 右键菜单 → 多轨快传 → 设备子菜单；未入队，旧批次/草稿保持不变。"
                                .to_owned(),
                        ],
                    );
                }
            }
        }
        self.pending_sendto = waiting;
    }

    fn start_receiving(&mut self) {
        if let Some(params) = self.prepare_start(false) {
            self.start_prepared(params, false);
        }
    }

    fn allow_ordinary_mode(&mut self) -> bool {
        // Six-digit pairing intentionally keeps the core pairing backend
        // enabled for this process. QR uses its own secret handshake and
        // ordinary sessions stay behind that backend; neither requires a
        // restart, and we must not clear pairing protection to allow them.
        if let Some(text) =
            receive_request::ordinary_mode_refusal(self.lifecycle.config().secure_pairing)
        {
            self.model.shell.message = text.to_owned();
            return false;
        }
        true
    }

    fn no_pinned_start(&mut self) -> bool {
        if pilot_pin::configured_pin(self.lifecycle.config().device.as_deref()).is_some() {
            // The shared multi-device engine may fall back to LAN when ADB
            // is unavailable, or ignore an ADB pin for IP/QR. Never treat it
            // as a guarantee or fall back to a different target in the pilot.
            self.model.shell.message =
                "试用版不会绕过已指定的 ADB 设备；请先清除指定，或用原版接收器".to_owned();
            return false;
        }
        true
    }

    fn start_prepared(&mut self, params: receive_request::StartRequest, six_digit: bool) -> bool {
        // A new round starts from a clean confirmation/auto-pause history.
        // Restore an old dialog-owned pause before abandoning it; the start
        // callback below also clears the pause for this new round.
        self.receive_windows.abandon_cancel_ask();
        self.cancel_dialog_requested = false;
        let token = self.cancel_dialog_token.take();
        self.restore_cancel_auto_pause(token, "启动新接收");
        self.auto_pause.forget();
        self.model.shell.message.clear();
        self.model.shell.notice_text.clear();
        let requested_port = params.port;
        let requested_directory = params.directory.clone();
        let pair = &mut self.pair;
        let start = self.lifecycle.start_after_save(
            params.mode,
            params.port,
            params.directory,
            |lifecycle| {
                if six_digit {
                    let Some(pair) = pair else {
                        return false;
                    };
                    if pair.open_round(true) != OpenResult::Started {
                        return false;
                    }
                }
                // Reset only this process's previous operation state, as Slint Start does.
                control::pause(false);
                receiver::PROGRESS.reset();
                receiver::clear_failure();
                session::reset_send_segments();
                pilot_settings::apply_start_limits(lifecycle);
                true
            },
        );
        match start {
            Ok(_) => {
                self.model.settings.accept_port(params.port);
                true
            }
            Err(error) => {
                self.report_error(
                    "启动接收失败",
                    format!("无法开始接收：{error}"),
                    vec![
                        format!("请求端口: {requested_port}, 接收目录: {requested_directory:?}"),
                        format!("生命周期状态: {:?}", self.lifecycle.snapshot()),
                        "错误来自 EngineLifecycle::start_after_save（可能为隔离配置保存失败或引擎工作线程启动失败）。".to_owned(),
                    ],
                );
                false
            }
        }
    }

    fn pair_window() -> Window {
        Window::named("isolated-pilot-six-digit-pair")
    }

    fn pair_waiting(&self) -> bool {
        self.pair.as_ref().and_then(PairAdapter::phase) == Some(PairPhase::Waiting)
    }

    fn stop_unfinished_pair_engine(&mut self) {
        if let Some(generation) = self.pair_generation.take() {
            if self.lifecycle.snapshot().generation == Some(generation) {
                // Host stop owns this pause clear; an old cancel dialog must
                // not later resume/unpause a new state.
                self.auto_pause.forget();
                control::pause(false);
                let _ = self.lifecycle.request_stop();
            }
        }
    }

    fn close_pair(&mut self) {
        if let Some(pair) = &mut self.pair {
            pair.shutdown();
        }
        self.stop_unfinished_pair_engine();
        self.pair_window_requested = false;
        self.pair_focus_requested = false;
        if let Some(waker) = &self.waker {
            waker.wake();
        }
    }

    fn open_pair(&mut self, ui: &mut Ui<'_>) {
        if self.pair_waiting() {
            self.pair_focus_requested = true;
            ui.waker().wake();
            return;
        }
        if self.qr.is_open() || self.lifecycle.phase() != LifecyclePhase::Stopped {
            self.model.shell.message = "请先关闭扫码窗口并停止接收，再开始六位码配对".to_owned();
            return;
        }
        if let Err(error) = pilot_pair_scope::check_pairing_directory(&self.profile.adb_search_dir)
        {
            self.report_error(
                "六位码配对目录检查失败",
                error.to_string(),
                vec![format!(
                    "程序/数据目录: {}",
                    self.profile.adb_search_dir.display()
                )],
            );
            return;
        }
        let Some(params) = self.prepare_start(true) else {
            return;
        };
        self.pair_error_reported = false;
        let pair = self
            .pair
            .get_or_insert_with(|| PairAdapter::new(ui.waker()));
        pair.observe(&self.lifecycle.snapshot());
        if !self.start_prepared(params, true) {
            self.close_pair();
            return;
        }
        let Some(generation) = self.lifecycle.snapshot().generation else {
            self.close_pair();
            return;
        };
        self.pair_generation = Some(generation);
        if let Some(pair) = &mut self.pair {
            pair.bind_started_generation(generation);
        }
        self.pair_focus_requested = true;
        ui.waker().wake();
    }

    fn sync_pair(&mut self, app: &mut AppControl<'_>, snapshot: &LifecycleSnapshot) {
        if self.pair.is_none() {
            return;
        }
        if let Some(pair) = self.pair.as_mut() {
            pair.observe(snapshot);
        }
        let phase = self.pair.as_ref().and_then(PairAdapter::phase);
        if phase == Some(PairPhase::Failed) && !self.pair_error_reported {
            self.pair_error_reported = true;
            self.stop_unfinished_pair_engine();
            let status_text = self
                .pair
                .as_ref()
                .and_then(|pair| pair.view(self.model.shell.dark, self.model.shell.accent))
                .map(|view| view.status_text)
                .unwrap_or_default();
            let mut details = vec![
                "配对阶段: PairPhase::Failed（已关闭配对窗口并停止本轮配对引擎）".to_owned(),
                format!("失败时接收会话（完整引擎状态）: {:#?}", snapshot.sessions),
                format!("失败时生命周期: phase={:?}, generation={:?}", snapshot.phase, snapshot.generation),
                "排查建议: 检查手机端「配对与加密」是否开启、两端协议版本是否一致（电脑端版本见应用信息/日志）、手机是否拒绝或超时；完整握手与连接日志见隔离日志尾部。".to_owned(),
            ];
            if let Some(reason) = receiver::last_failure() {
                details.push(format!("receiver::last_failure(): {reason}"));
            }
            let summary = if status_text.trim().is_empty() {
                "六位码配对失败：未取得具体失败句子，请查看会话状态与隔离日志尾部".to_owned()
            } else {
                status_text
            };
            self.report_error("六位码配对失败", summary, details);
            self.close_pair();
            let window = Self::pair_window();
            if app.windows().contains(&window) {
                app.close_window(window);
            }
            return;
        }
        let Some(pair) = &self.pair else {
            return;
        };
        let visible = pair.is_visible();
        let window = Self::pair_window();
        let present = app.windows().contains(&window);
        if !visible {
            if present {
                app.close_window(window);
            }
        } else if present {
            match phase {
                Some(PairPhase::ConnectedUnverified) => self.pair_generation = None,
                Some(PairPhase::Failed | PairPhase::Cancelled) => {
                    self.stop_unfinished_pair_engine()
                }
                _ => {}
            }
            if std::mem::take(&mut self.pair_focus_requested) {
                app.focus_window(window);
            }
        } else if self.pair_window_requested {
            self.close_pair();
            self.report_error(
                "配对窗口不可用",
                "六位码配对窗口未能创建，已撤回本轮配对",
                vec![
                    "系统未能创建独立配对窗口；本轮配对权限已撤回、配对引擎已请求停止。".to_owned(),
                ],
            );
        } else {
            self.pair_window_requested = true;
            self.pair_focus_requested = false;
            let (width, height) = PairView::WINDOW_SIZE;
            app.open_window(
                window,
                Options::new(PAIR_TITLE)
                    .size(width, height)
                    .min_size(width, height),
            );
        }
    }

    fn pair_ui(&mut self, ui: &mut Ui<'_>) {
        let Some(pair) = &mut self.pair else {
            return;
        };
        let Some(intent) = pair
            .view(self.model.shell.dark, self.model.shell.accent)
            .and_then(|view| view.show(ui))
        else {
            return;
        };
        if pair.handle_intent(intent) {
            self.close_pair();
            ui.close_window();
        } else if pair.phase() == Some(PairPhase::Cancelled) {
            self.stop_unfinished_pair_engine();
        }
        ui.waker().wake();
    }

    fn open_qr(&mut self, ui: &mut Ui<'_>) {
        if !self.no_pinned_start() || !self.allow_ordinary_mode() {
            return;
        }
        if self.pair_waiting() {
            self.model.shell.message = "请先完成或取消六位码配对".to_owned();
            return;
        }
        if let Err(error) = pilot_pair_scope::check_pairing_directory(&self.profile.adb_search_dir)
        {
            self.report_error(
                "扫码连接目录检查失败",
                error.to_string(),
                vec![format!(
                    "程序/数据目录: {}",
                    self.profile.adb_search_dir.display()
                )],
            );
            return;
        }
        if self.lifecycle.phase() == LifecyclePhase::Stopped {
            let Some(params) = self.prepare_start(false) else {
                return;
            };
            if !self.start_prepared(params, false) {
                return;
            }
        }
        let ready = !self.closing
            && self.lifecycle.phase() == LifecyclePhase::Running
            && !pilot_profile::legacy_receiver_running();
        match self.qr.open(ui, ready, self.model.shell.dark) {
            Ok(()) => {
                // A fresh invitation supersedes only the failure sentence
                // left by a previous QR attempt on the same running engine
                // (for example "no LAN" before the network came up). Other
                // host warnings share shell.message and are never cleared.
                // When this click started the engine, start_prepared already
                // cleared the field above.
                let message = self.model.shell.message.as_str();
                if [
                    QrOpenError::NotReady.status_text(),
                    QrOpenError::NoLanAddress.status_text(),
                    QrOpenError::RenderFailed.status_text(),
                ]
                .contains(&message)
                {
                    self.model.shell.message.clear();
                }
            }
            Err(error) => {
                if matches!(error, QrOpenError::NoLanAddress | QrOpenError::RenderFailed) {
                    self.report_error(
                        "扫码连接失败",
                        error.to_string(),
                        vec![
                            format!("错误类型: {error:?}"),
                            "扫码邀请/渲染的详细底层原因见隔离日志尾部；NotReady 状态提示仍保留在主窗。".to_owned(),
                        ],
                    );
                } else {
                    self.model.shell.message = error.to_string();
                }
            }
        }
        ui.waker().wake();
    }

    /// Start the background update check once and publish its result to the
    /// settings card (Available shows the update notice + download button).
    fn poll_update_check(&mut self) {
        if !self.update_check_started {
            self.update_check_started = true;
            let (tx, rx) = std::sync::mpsc::channel();
            self.update_rx = Some(rx);
            pilot_update::spawn_check(tx);
        }
        let mut latest = None;
        if let Some(rx) = &self.update_rx {
            while let Ok(outcome) = rx.try_recv() {
                latest = Some(outcome);
            }
        }
        if let Some(outcome) = latest {
            match outcome {
                pilot_update::UpdateOutcome::Available(text) => {
                    self.model.settings.set_update(UpdateState::Available, text);
                }
                pilot_update::UpdateOutcome::UpToDate => {
                    self.model.settings.set_update(UpdateState::UpToDate, "");
                }
                pilot_update::UpdateOutcome::Failed(text) => {
                    self.model.settings.set_update(UpdateState::Failed, text);
                }
            }
        }
    }

    /// 「下载更新」在正式接收器里本来也只是打开发布页，不替换可执行文件。
    fn open_update_page(&mut self) {
        self.model
            .settings
            .set_update(UpdateState::Downloading, "正在打开发布页面…");
        match pilot_update::open_release_page() {
            Ok(()) => {
                self.model
                    .settings
                    .set_update(UpdateState::Succeeded, "已打开发布页面");
            }
            Err(error) => {
                self.model
                    .settings
                    .set_update(UpdateState::Failed, format!("更新失败：{error}"));
                self.report_error(
                    "打开更新页面失败",
                    "无法打开 GitHub Releases 页面",
                    vec![format!("底层错误: {error}")],
                );
            }
        }
    }

    /// Ready ADB serials, sorted and deduplicated. Only called from the
    /// explicit pin switch path or the throttled pin candidate probe.
    fn query_adb_ready_serials(&self) -> Vec<String> {
        let config = self.lifecycle.config();
        let Some(adb) = hfx_receiver::adb::Adb::detect(
            &self.profile.adb_search_dir,
            config.adb_path.as_deref(),
        ) else {
            return Vec::new();
        };
        let mut serials: Vec<String> = adb
            .list_devices()
            .map(|devices| {
                devices
                    .into_iter()
                    .filter(|device| device.state == "device")
                    .map(|device| device.serial)
                    .collect()
            })
            .unwrap_or_default();
        serials.sort();
        serials.dedup();
        serials
    }

    /// Probe ADB devices at most every 2 seconds while a pin is configured in
    /// Auto mode, so the shell can offer 「改用这台」 only for one real candidate.
    fn refresh_pin_candidates(&mut self, uses_auto: bool) {
        let pinned = pilot_pin::configured_pin(self.lifecycle.config().device.as_deref()).is_some();
        if !uses_auto || !pinned {
            self.pin_probe_at = None;
            self.pin_alternatives.clear();
            return;
        }
        if self
            .pin_probe_at
            .is_some_and(|last| last.elapsed() < Duration::from_secs(2))
        {
            return;
        }
        self.pin_probe_at = Some(Instant::now());
        self.pin_alternatives = self.query_adb_ready_serials();
    }

    fn refresh_trust_if_visible(&mut self) {
        if self.model.shell.tab != MainTab::Devices {
            self.trust_checked_at = None;
            return;
        }
        if self
            .trust_checked_at
            .is_some_and(|last| last.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        self.trust_checked_at = Some(Instant::now());
        if let Err(error) =
            pilot_trust::refresh(&mut self.model.devices, &self.profile.adb_search_dir)
        {
            if error.kind() == std::io::ErrorKind::InvalidData {
                let message = "试用信任表格式无效，文件未更改".to_owned();
                let new_notice = self.model.devices.trust_notice != message;
                self.model.devices.set_trust_notice(message.clone());
                if new_notice {
                    self.report_error(
                        "读取可信设备失败",
                        message,
                        vec![
                            format!("底层错误: {error}"),
                            format!("程序/数据目录: {}", self.profile.adb_search_dir.display()),
                        ],
                    );
                }
            } else {
                log::warn(&format!("CPUI 信任表刷新失败：{error}"));
            }
        }
    }

    /// Real 「移除」 action: mutate `pairing/trusted.json` through pilot_trust,
    /// refresh the projected list, and surface failures through the error window.
    fn remove_trusted_device(&mut self, fingerprint: &str) {
        self.trust_checked_at = None;
        self.model.devices.cancel_cleanup();
        match pilot_trust::remove(&self.profile.adb_search_dir, fingerprint) {
            Ok(true) => {
                self.refresh_trust_now();
                self.model.devices.set_trust_notice("已移除可信设备");
                log::info("CPUI 已移除 1 台可信设备");
            }
            Ok(false) => {
                self.refresh_trust_now();
                self.model
                    .devices
                    .set_trust_notice("该可信设备已不在列表中");
            }
            Err(error) => {
                self.model
                    .devices
                    .set_trust_notice("移除可信设备失败，文件未更改");
                self.report_error(
                    "移除可信设备失败",
                    "无法从可信设备表移除该设备，文件未更改",
                    vec![
                        format!("底层错误: {error}"),
                        format!("程序/数据目录: {}", self.profile.adb_search_dir.display()),
                    ],
                );
            }
        }
    }

    /// Real 「确认清理」 action: delete only the same-name stale identities,
    /// then reload the trusted list so removed rows disappear immediately.
    fn cleanup_stale_trusted_devices(&mut self) {
        self.trust_checked_at = None;
        match pilot_trust::cleanup_stale(&self.profile.adb_search_dir) {
            Ok(removed) => {
                self.refresh_trust_now();
                if removed > 0 {
                    self.model
                        .devices
                        .set_trust_notice(format!("已清理 {removed} 条同名旧记录"));
                    log::info(&format!("CPUI 已清理 {removed} 条同名旧信任记录"));
                } else {
                    self.model
                        .devices
                        .set_trust_notice("没有需要清理的同名旧记录");
                }
            }
            Err(error) => {
                self.model
                    .devices
                    .set_trust_notice("清理同名旧记录失败，文件未更改");
                self.report_error(
                    "清理同名旧记录失败",
                    "无法清理同名旧信任记录，文件未更改",
                    vec![
                        format!("底层错误: {error}"),
                        format!("程序/数据目录: {}", self.profile.adb_search_dir.display()),
                    ],
                );
            }
        }
    }

    fn refresh_trust_now(&mut self) {
        if let Err(error) =
            pilot_trust::refresh(&mut self.model.devices, &self.profile.adb_search_dir)
        {
            log::warn(&format!("CPUI 信任表刷新失败：{error}"));
        }
        self.trust_checked_at = Some(Instant::now());
    }

    fn main_ui(&mut self, ui: &mut Ui<'_>) {
        self.poll_engine();
        // Bring in whatever this process really logged since the last frame
        // before drawing the Terminal tab. This drains memory only.
        let _ = self.drain_terminal_logs();
        self.sync_palette();
        self.refresh_trust_if_visible();
        ui.set_appearance(appearance(self.model.settings.theme));
        if !self.closing {
            // task-25 private CPUI send entry: this main window's own OLE
            // drop, local shortcut and file-dialog result, plus the separately
            // admitted CPUI SendTo shortcut/handoff batches below. Production
            // tray and WM_COPYDATA paths never reach this host.
            let send_lifecycle = self.lifecycle.snapshot();
            let send_feedback = self.send_host.observe_main(ui, &send_lifecycle);
            if let Some(status) = send_feedback.status {
                if send_feedback_is_error(&status) {
                    self.report_error(
                        "发送选择",
                        status,
                        vec![
                            "来源: CPUI 发送文件选择器/主窗拖放/发送准入；尚未入队或发送。"
                                .to_owned(),
                        ],
                    );
                } else {
                    self.apply_send_status(status, true);
                }
            }
            if send_feedback.changed {
                ui.request_repaint();
                ui.waker().wake();
            }
            // Explorer SendTo / startup `--send` / same-user handoff paths.
            // Every batch goes through the same inert send-draft admission:
            // the picker opens, but no target is auto-selected and nothing is
            // enqueued until the user explicitly confirms on the picker.
            let mut sendto_changed = false;
            // Only target-less `--send` / legacy picker batches are staged here.
            // Targeted device-submenu batches are handled directly in update()
            // without ever opening the picker window.
            while matches!(
                self.pending_sendto.front(),
                Some(pending) if pending.request.target.is_none()
            ) {
                let pending = self.pending_sendto.pop_front().expect("front checked");
                let paths = pending.request.paths;
                let count = paths.len();
                match self.send_host.offer_sendto(paths, &send_lifecycle) {
                    Ok(_) => {
                        self.model.shell.message = self.send_host.status_text().to_owned();
                        log::info(&format!(
                            "CPUI 发送到：已暂存 {count} 个文件，等待用户选择设备（不自动发送）"
                        ));
                    }
                    Err(message) => {
                        self.report_error(
                            "发送到",
                            message,
                            vec![
                                format!("本次投递路径数量: {count}"),
                                "来源: Explorer 发送到快捷方式 / --send 启动参数 / 单实例交接；未自动发送，旧草稿保持不变。".to_owned(),
                            ],
                        );
                    }
                }
                sendto_changed = true;
            }
            if sendto_changed {
                ui.request_repaint();
                ui.waker().wake();
            }
        }
        match ui.file_dialog_outcome(FOLDER_DIALOG) {
            Some(FileDialogOutcome::Chosen([path])) => {
                if let Some(text) = path.to_str() {
                    self.model.shell.dir_text = text.to_owned();
                    // A folder picked with Browse is already a confirmed manual
                    // choice: keep it for later resumed receives too, without
                    // requiring Start in this session.
                    self.commit_receive_directory(text);
                } else {
                    self.report_error(
                        "接收目录选择失败",
                        "无法显示所选接收目录的名称（路径不是有效 Unicode）",
                        vec![format!("所选路径原始值: {:?}", path)],
                    );
                }
            }
            Some(FileDialogOutcome::Unavailable) => {
                self.report_error(
                    "接收目录选择失败",
                    "无法打开用于选择接收文件夹的系统对话框",
                    vec!["系统文件对话框不可用；可直接在“接收文件夹”输入框中填写路径。".to_owned()],
                );
            }
            _ => {}
        }
        let intents = self.model.show(ui);
        // Do not let the legacy title-based Show action target this window.
        ui.set_title(TITLE);
        if !self.closing {
            let changed = !intents.settings.is_empty() || !intents.devices.is_empty();
            for action in intents.settings {
                if let SettingsAction::Tray(wanted) = action {
                    self.tray.set_requested(wanted);
                    ui.waker().wake();
                    continue;
                }
                if let SettingsAction::OpenUpdate = action {
                    self.open_update_page();
                    ui.waker().wake();
                    continue;
                }
                let description = format!("{action:?}");
                pilot_settings::handle_settings(
                    action,
                    &mut self.lifecycle,
                    &mut self.model.settings,
                    &mut self.model.shell,
                    self.system.dark,
                    self.system.accent,
                );
                let message = self.model.shell.message.clone();
                if !message.is_empty() && !message.starts_with("试用版暂不") {
                    self.report_error(
                        "设置操作",
                        message,
                        vec![
                            format!("触发动作: {description}"),
                            "来源: 隔离设置适配器（配置保存、系统开关或输入校验失败）；未擅自更改设置。".to_owned(),
                        ],
                    );
                }
            }
            for action in intents.devices {
                let description = format!("{action:?}");
                match action {
                    super::devices::DevicesAction::RemoveTrusted { fingerprint } => {
                        self.remove_trusted_device(&fingerprint);
                    }
                    super::devices::DevicesAction::ConfirmCleanup => {
                        self.cleanup_stale_trusted_devices();
                    }
                    action => {
                        let before_notice = self.model.devices.trust_notice.clone();
                        pilot_settings::handle_device(
                            action,
                            &mut self.lifecycle,
                            &mut self.model.devices,
                        );
                        let shell_message = self.model.shell.message.clone();
                        if !shell_message.is_empty() {
                            self.report_error(
                                "设备设置失败",
                                shell_message,
                                vec![format!("触发动作: {description}")],
                            );
                        }
                        let after_notice = self.model.devices.trust_notice.clone();
                        if !after_notice.is_empty()
                            && after_notice != before_notice
                            && !after_notice.starts_with("试用版暂未接入")
                        {
                            self.report_error(
                                "设备操作",
                                after_notice,
                                vec![format!("触发动作: {description}")],
                            );
                        }
                    }
                }
            }
            if changed {
                ui.request_repaint();
            }
            if let Some(action) = intents.shell {
                self.handle_shell(action, ui);
                ui.request_repaint();
            }
        }
        let height = self
            .model
            .heights()
            .window
            .clamp(layout::MIN_HEIGHT, layout::MAX_HEIGHT);
        if (height - self.last_requested_height).abs() > 0.5 {
            self.last_requested_height = height;
            ui.set_window_size(layout::width_to_preserve(ui.window_size().0), height);
        }
        if self.timer.is_none() {
            // Visible-window fallback if the OS refused the wake thread, at the
            // same cadence the wake thread would have used.
            if let Some(interval) = self.refresh_interval() {
                ui.request_repaint_after(interval);
            }
        }
        if self.closing
            && self.lifecycle.phase() == LifecyclePhase::Stopped
            && !self.tray.needs_pulse()
        {
            ui.quit();
        }
    }

    fn handle_shell(&mut self, action: ShellAction, ui: &mut Ui<'_>) {
        match action {
            ShellAction::ChooseTab(_) | ShellAction::SetDirectory(_) => {}
            ShellAction::CommitDirectory(text) => self.commit_receive_directory(&text),
            ShellAction::Browse => {
                let path = PathBuf::from(self.model.shell.dir_text.trim());
                let dialog = FileDialog::open_folder().title("选择接收文件夹");
                let dialog = if path.is_dir() {
                    dialog.directory(path)
                } else {
                    dialog
                };
                ui.show_file_dialog(FOLDER_DIALOG, dialog);
            }
            ShellAction::OpenDirectory => {
                if let Err(error) = open_directory(Path::new(self.model.shell.dir_text.trim())) {
                    self.report_error(
                        "打开接收目录失败",
                        error.to_owned(),
                        vec![format!("接收目录: {}", self.model.shell.dir_text.trim())],
                    );
                }
            }
            ShellAction::Start => {
                self.start_receiving();
                ui.waker().wake();
            }
            ShellAction::Stop => {
                self.qr.close();
                self.close_pair();
                // Stop is not a pause: clear the process-wide flag first, like
                // the locked Slint stop handler, so nothing stays paused behind a
                // later state or a new generation. Any pending confirmation and
                // its automatic-pause ownership are invalidated with it.
                self.discard_cancel_dialog();
                self.abandon_send_cancel();
                control::pause(false);
                let _ = self.lifecycle.request_stop();
                ui.waker().wake();
            }
            ShellAction::Qr => self.open_qr(ui),
            ShellAction::Pair => self.open_pair(ui),
            ShellAction::SendFiles => {
                // The visible "发送文件…" footer entry opens CPUI's own
                // native multi-file dialog. Any resulting files still go
                // through the private admission/staging picker and are never
                // auto-confirmed or enqueued here.
                if !self.closing {
                    self.send_host.request_file_dialog(ui);
                    ui.waker().wake();
                }
            }
            ShellAction::SendHistory => {
                // Explicit read-only history entry: only a typed local intent.
                // Never auto-opens, never changes send/receive/control state.
                if !self.closing {
                    self.send_history_open = true;
                    self.send_history_window_requested = false;
                    self.send_history_focus_requested = true;
                    ui.waker().wake();
                }
            }
            ShellAction::SwitchPinned => {
                let uses_auto = self.model.settings.mode == ConnectionMode::Auto;
                let candidates = self.query_adb_ready_serials();
                self.pin_alternatives = candidates.clone();
                self.pin_probe_at = Some(Instant::now());
                pilot_pin::switch_to(
                    &mut self.lifecycle,
                    &mut self.model.shell,
                    &candidates,
                    uses_auto,
                );
                // Re-project the switch button after the pin may have changed.
                let snapshot = self.lifecycle.snapshot();
                let candidate = pilot_pin::switch_candidate(
                    &snapshot,
                    self.lifecycle.config().device.as_deref(),
                    uses_auto,
                    &candidates,
                );
                pilot_pin::apply_switch_candidate(&mut self.model.shell, candidate.as_deref());
            }
            ShellAction::ClearPinned => {
                if self.pair_waiting() || self.qr.is_open() {
                    self.model.shell.message = "请先关闭配对或扫码窗口，再清除指定设备".to_owned();
                } else {
                    pilot_pin::clear(
                        &mut self.lifecycle,
                        &mut self.model.shell,
                        self.model.settings.mode == ConnectionMode::Auto,
                    );
                    if !self.model.shell.message.is_empty() {
                        let message = self.model.shell.message.clone();
                        self.report_error(
                            "指定设备操作失败",
                            message,
                            vec!["操作: 清除指定 ADB 设备；未修改原指定设备。".to_owned()],
                        );
                    }
                }
                ui.waker().wake();
            }
        }
    }

    /// Surface only neutral send/queue wording in the existing main message
    /// area. Direct entry/picker events always win; background queue refreshes
    /// never overwrite feedback written by another host feature and are kept
    /// pending for a later update when that feature currently owns the line.
    fn apply_send_status(&mut self, status: String, force: bool) {
        if send_feedback_is_error(&status) {
            self.report_error(
                "发送操作",
                status,
                vec![
                    "来源: CPUI 发送选择/取消/入队宿主反馈；未确认的操作不会伪装成成功。"
                        .to_owned(),
                ],
            );
            return;
        }
        apply_send_status_with_authority(
            &mut self.model.shell.message,
            &mut self.send_status_shown,
            &mut self.pending_send_status,
            &mut self.send_authority_shown,
            status,
            force,
        );
    }

    /// Show a real projected send terminal/uncertain notice as direct feedback.
    /// The text comes only from `send_notice`; this pins it against background
    /// queue hints until a newer authority or direct user feedback replaces it.
    fn apply_send_authority_status(&mut self, status: String) {
        apply_send_authority_status_line(
            &mut self.model.shell.message,
            &mut self.send_status_shown,
            &mut self.pending_send_status,
            &mut self.send_authority_shown,
            status,
        );
    }

    /// Drain the bounded non-blocking in-process log subscription into the
    /// Terminal ring. Never opens/reads a log file and never touches control,
    /// pending, protocol or receipt state. If the bounded feed queue really
    /// overflowed, disclose the real drop count as an amber terminal warning.
    fn drain_terminal_logs(&mut self) -> usize {
        let appended = self.terminal_feed.drain(&mut self.model.terminal);
        let dropped = log::record_sink_dropped();
        if dropped > self.terminal_feed_dropped {
            let newly_dropped = dropped - self.terminal_feed_dropped;
            self.terminal_feed_dropped = dropped;
            self.model.terminal.push_event(
                TerminalLevel::Warn,
                format!("日志队列已满：丢弃 {newly_dropped} 条进程内日志（磁盘日志不受影响）"),
            );
        }
        appended
    }

    /// Writer for other features' background notices (engine abnormal exit,
    /// legacy receiver takeover, tray notice, QR/pair window loss). It always
    /// writes: these critical hints override any displayed authoritative send
    /// result and are never swallowed by the send status pin. The authority
    /// marker is cleared because that result is no longer visible; ordinary
    /// user actions also write the message directly.
    fn show_background_notice(&mut self, notice: String) {
        if notice.is_empty() {
            return;
        }
        self.report_error(
            "后台错误",
            notice,
            vec!["来源: CPUI 后台状态/窗口/托盘通知；完整状态与日志见本报告。".to_owned()],
        );
    }

    /// Update-time flush for a deferred ordinary background send status. Queue
    /// hints that arrive while an authority is visible are ignored (never put
    /// in pending); pending only exists behind another non-authority prompt.
    /// Flush runs when no authority is pinned and the area is empty or still
    /// shows the send line, so other features' prompts are not overwritten and
    /// the deferred notice is shown once.
    fn flush_pending_send_status(&mut self) {
        flush_pending_send_status_line_with_authority(
            &mut self.model.shell.message,
            &mut self.send_status_shown,
            &mut self.pending_send_status,
            self.send_authority_shown.as_deref(),
        );
    }

    /// Immediately consume every authoritative send notice queued by the real
    /// projection outbox. Called from `poll_engine` right after `apply_poll`, so
    /// a second poll in the same UI frame (main_ui also polls) cannot lose or
    /// duplicate notices. The outbox is FIFO and each notice is taken once;
    /// this includes terminal results for operations overwritten by a later
    /// Started, lossy corrections and generation-ended neutral notices.
    ///
    /// Every notice is logged with its full identity/tone/text (never a file
    /// path), kept in read-only send history and shown individually in the
    /// Terminal tab using its real tone color and verbatim text. Only notices
    /// needing attention (Failure / Neutral) plus the fixed neutral fallback
    /// for really dropped outbox notices still write the main-window prompt;
    /// Verified-only success no longer pops there and instead retires only an
    /// older send line this host was still displaying.
    fn consume_send_authority_notices(&mut self) {
        let notices = self.send_receipt_host.take_notices();
        let dropped = self.send_receipt_host.dropped_notices();
        let newly_dropped = dropped.saturating_sub(self.last_dropped_send_notices);
        if dropped > self.last_dropped_send_notices {
            self.last_dropped_send_notices = dropped;
        }
        if newly_dropped > 0 {
            // Real positive outbox drop increment only; sticky neutral warning.
            self.send_history.note_outbox_dropped(newly_dropped);
            log::warn(&format!(
                "CPUI 发送结果通知 outbox 丢弃 {newly_dropped} 条（累计 {dropped} 条），请查看试用日志"
            ));
        }
        // Make sure records emitted before these notices are already in the
        // ring (and report any real feed overflow) before appending the direct
        // authoritative notice lines. Concurrent emitters after this point
        // produce newer records and correctly append after the notice.
        let _ = self.drain_terminal_logs();
        let active_send_before = self.send_progress_monitor.active_snapshots();
        let history_observed_at = Instant::now();
        // One local timestamp for this real batch's terminal notice lines.
        let terminal_observed_at = pilot_terminal::local_hms();
        for notice in &notices {
            // Feed the read-only history exactly the real notice already taken
            // above. This loop runs once per take; duplicates are model no-ops.
            let _ = self
                .send_history
                .observe_notice(notice, history_observed_at);
            // Feed the Terminal tab directly from the same real authoritative
            // notice: verbatim text, true tone mapped only to a display color.
            // (The plain file/console mirror logged below bypasses the
            // structured feed entirely so it cannot duplicate, occupy or
            // overflow terminal slots.)
            self.model.terminal.push_at(
                terminal_observed_at.as_str(),
                send_notice_terminal_level(&notice.tone),
                notice.text,
            );
            // Only a real end-of-operation notice retires this exact progress
            // round (exact Finished outcomes and GenerationEnded; for example
            // Interrupted is committed before a long rebuild while telemetry
            // Stopped waits for handle_send to return). StreamLoss /
            // StreamIntegrity / CapacityExceeded are warnings about the receipt
            // projection, not proof the still-running Session ended: keep its
            // progress window and any owned paused Resume entry alive. Other
            // concurrent rounds are never touched; this is local view
            // retirement only and never fabricates or changes an outcome.
            if notice.ends_send_round() {
                let _ = self.send_progress_monitor.retire_round(
                    notice.generation,
                    notice.operation,
                    &notice.device,
                );
            }
            log::info_without_record_sink(&format!(
                "{SEND_AUTHORITY_MIRROR_PREFIX}generation={} operation={} device={:?} tone={} text={}",
                notice.generation,
                notice.operation,
                notice.device,
                send_notice_tone_label(&notice.tone),
                notice.text
            ));
        }
        // Any send notice needing attention becomes a detailed error report
        // (failure / unconfirmed / dropped outbox). Verified-only success stays
        // terminal-only and never pops an error window or a short inline prompt.
        let attention_text = format_send_main_window_text(&notices, newly_dropped);
        if !attention_text.is_empty() {
            let mut details = Vec::new();
            for notice in &notices {
                if matches!(notice.tone, SendNoticeTone::Verified) {
                    continue;
                }
                details.push(format!(
                    "发送通知: generation={} operation={} device={:?} tone={} text={}",
                    notice.generation,
                    notice.operation,
                    notice.device,
                    send_notice_tone_label(&notice.tone),
                    notice.text
                ));
                if let Some(receipt) =
                    self.send_receipt_host
                        .frame()
                        .receipts
                        .iter()
                        .find(|receipt| {
                            receipt.generation == notice.generation
                                && receipt.operation == notice.operation
                                && receipt.device == notice.device
                        })
                {
                    details.push(format!("对应发送回执: state={:?}", receipt.state));
                }
            }
            if !active_send_before.is_empty() {
                details.push(format!("通知到达时活动发送进度: {active_send_before:#?}"));
            }
            if newly_dropped > 0 {
                details.push(format!(
                    "发送结果通知 outbox 丢弃: 新增 {newly_dropped} 条，累计 {} 条",
                    self.send_receipt_host.dropped_notices()
                ));
            }
            details.push(
                "发送失败的详细底层原因（通道错误、校验指纹、手机拒绝/返回内容、RESULT 读取等）记录在隔离日志尾部；请同时查看“运行状态”中的会话与回执帧。".to_owned(),
            );
            let category = if notices
                .iter()
                .any(|notice| matches!(notice.tone, SendNoticeTone::Failure))
            {
                "发送失败"
            } else if notices
                .iter()
                .any(|notice| matches!(notice.tone, SendNoticeTone::Neutral))
            {
                "发送结果未确认"
            } else {
                "发送结果通知异常"
            };
            self.report_error(category, attention_text, details);
        } else if !notices.is_empty() || newly_dropped > 0 {
            self.model.shell.message.clear();
            self.send_status_shown = None;
            self.pending_send_status = None;
            self.send_authority_shown = None;
        }
    }

    /// Controlled handling of the only actionable send-progress control: pause
    /// or resume the unique owned active send. Re-capture the latest facts and
    /// monitor snapshots and require the exact typed intent to still be allowed.
    /// Only then call the existing control::pause(desired) once. After a real
    /// Pause call this window records itself as the exact in-memory pause owner;
    /// after a real explicit Resume (which may override a phone/remote pause)
    /// ownership is cleared. Never opens cancel, never touches receive windows/
    /// dialog pause tokens or protocols; a rejected/stale click is only logged
    /// as a warning with no side effect.
    fn handle_send_progress_intent(&mut self, intent: SendProgressIntent, ui: &mut Ui<'_>) {
        let lifecycle = self.lifecycle.snapshot();
        let facts = SendingPauseFacts::capture(&lifecycle);
        let active = self.send_progress_monitor.active_snapshots();
        self.send_progress_windows
            .observe_pause_facts(&facts, &active);
        let Some(action) = self
            .send_progress_windows
            .authorize_pause(&intent, &facts, &active)
        else {
            log::warn("CPUI 发送进度窗按钮被拒绝：当前不满足唯一活动发送或窗口归属已变化");
            return;
        };
        let desired = action.desired_paused();
        control::pause(desired);
        match action {
            SendPauseAction::Pause => {
                self.send_progress_windows.note_owned_pause(&intent);
                log::info("CPUI 按钮：暂停发送");
            }
            SendPauseAction::Resume => {
                self.send_progress_windows.clear_owned_pause();
                log::info("CPUI 按钮：继续发送");
            }
        }
        ui.request_repaint();
        ui.waker().wake();
    }

    /// First cancel click on a send progress window: only revalidate the typed
    /// request against fresh facts/active state and open the independent
    /// confirmation. Never calls control::cancel_send/control::pause or touches
    /// receive cancel/pause state. Repeated/stale/foreign/ambiguous clicks are
    /// refused with a warning and no side effect.
    fn handle_send_cancel_intent(&mut self, intent: SendCancelIntent, ui: &mut Ui<'_>) {
        if self.closing {
            log::warn("CPUI 取消发送请求被忽略：应用正在退出");
            return;
        }
        let lifecycle = self.lifecycle.snapshot();
        let facts = SendingPauseFacts::capture(&lifecycle);
        let active = self.send_progress_monitor.active_snapshots();
        match self
            .send_progress_windows
            .request_cancel(&intent, &facts, &active)
        {
            Ok(()) => {
                self.send_cancel_dialog_requested = false;
                log::info("CPUI 按钮：取消发送（仅打开独立确认框；不暂停、不直接取消发送）");
            }
            Err(refusal) => {
                log::warn(&format!(
                    "CPUI 取消发送请求被拒绝（未打开确认框、未调用任何控制）：{refusal:?}"
                ));
            }
        }
        ui.request_repaint();
        ui.waker().wake();
    }

    /// Frame of the owned CPUI send picker child window. Reuses the existing
    /// PickerView projection; every returned intent goes through PilotSend's
    /// guarded handoff to the real CPUI-owned pending sink only when Confirmed.
    fn send_picker_ui(&mut self, ui: &mut Ui<'_>) {
        if self.closing {
            ui.close_window();
            return;
        }
        let lifecycle = self.lifecycle.snapshot();
        let control = SendControlFacts::read();
        let dark = self.model.shell.dark;
        let mut sink = GlobalPendingSink;
        let mut admit = |path: &Path| check_source_path(path);
        if let Some(status) = self
            .send_host
            .show_picker(ui, &lifecycle, control, dark, &mut sink, &mut admit)
        {
            self.apply_send_status(status, true);
            ui.waker().wake();
        }
    }

    /// Local hide request only: never clears the in-memory history and never
    /// touches any send/receive/control state.
    fn close_send_history_local(&mut self) {
        self.send_history_open = false;
        self.send_history_window_requested = false;
        self.send_history_focus_requested = false;
    }

    /// Open/focus/close the independent read-only history window. It opens
    /// only after the explicit ShellAction::SendHistory intent set open=true;
    /// never auto-pops and never touches engine/control/pending state.
    fn sync_send_history_window(&mut self, app: &mut AppControl<'_>) {
        let window = send_history_window();
        let present = app.windows().contains(&window);
        if self.closing || !self.send_history_open {
            self.close_send_history_local();
            if present {
                app.close_window(window);
            }
            return;
        }
        if !present {
            if self.send_history_window_requested {
                log::warn("CPUI 发送记录窗口不可用，已撤回本次打开请求（历史仍保留在内存）");
                self.close_send_history_local();
                app.waker().wake();
            } else {
                self.send_history_window_requested = true;
                app.open_window(window, send_history_window_options());
                app.focus_window(window);
                self.send_history_focus_requested = false;
            }
        } else {
            self.send_history_window_requested = false;
            if self.send_history_focus_requested {
                app.focus_window(window);
                self.send_history_focus_requested = false;
            }
        }
    }

    /// Frame of the independent read-only send history window. Only a local
    /// Close button/Escape (or closing) hides it; history is never cleared and
    /// no send/receive/control/protocol action can be produced here.
    fn send_history_ui(&mut self, ui: &mut Ui<'_>) {
        if self.closing {
            self.close_send_history_local();
            ui.close_window();
            return;
        }
        let dark = self.model.shell.dark;
        match show_send_history(ui, &self.send_history, dark) {
            Some(SendHistoryUiAction::Close) => {
                self.close_send_history_local();
                ui.close_window();
                ui.waker().wake();
            }
            Some(SendHistoryUiAction::OpenLocation { seq }) => {
                let paths = self
                    .send_history
                    .source_paths_for_seq(seq)
                    .map(<[String]>::to_vec)
                    .unwrap_or_default();
                self.open_history_source_location(seq, &paths);
                ui.waker().wake();
            }
            None => {}
        }
    }

    /// Local-only reveal for one retained send record. Never sends, stops,
    /// deletes or modifies files and never changes the record itself.
    fn open_history_source_location(&mut self, seq: u64, paths: &[String]) {
        match pilot_send_location::resolve_target(paths) {
            Ok(target) => match pilot_send_location::reveal(&target) {
                Ok(()) => log::info(&format!(
                    "CPUI 发送记录 #{seq}：已在资源管理器中打开源文件位置"
                )),
                Err(message) => {
                    let mut details = vec![format!("发送记录序号: #{seq}")];
                    for raw in paths {
                        details.push(format!("记录的源路径: {raw}"));
                    }
                    self.report_error("打开文件位置失败", message, details);
                }
            },
            Err(error) => {
                let mut details = vec![format!("发送记录序号: #{seq}")];
                details.extend(error.details);
                self.report_error("打开文件位置失败", error.summary, details);
            }
        }
    }

    /// Persist a manually entered or Browse-chosen receive folder before the
    /// next Start, so kept partials resumed later use this exact directory.
    /// Never touches a currently running engine; Start still applies the
    /// saved value to the next engine session. Empty drafts are left for the
    /// existing Start validation instead of overwriting a working setting.
    fn commit_receive_directory(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let candidate = PathBuf::from(trimmed);
        if self.lifecycle.config().receive_dir == candidate {
            return;
        }
        match self
            .lifecycle
            .edit_config(|config| config.receive_dir = candidate.clone())
        {
            Ok(()) => log::info(&format!(
                "CPUI 接收/续传文件夹已保存：{}",
                candidate.display()
            )),
            Err(error) => {
                let previous = self
                    .lifecycle
                    .config()
                    .receive_dir
                    .to_string_lossy()
                    .into_owned();
                self.model.shell.dir_text = previous;
                self.report_error(
                    "保存接收/续传文件夹失败",
                    format!("无法保存手动指定的接收/续传文件夹：{error}"),
                    vec![format!("指定目录: {trimmed}")],
                );
            }
        }
    }

    /// Frame of the independent error-info window. The full report/export UI
    /// lives in pilot_error; this host only routes the close intent and keeps
    /// queued errors visible in sequence.
    fn error_window_ui(&mut self, ui: &mut Ui<'_>) {
        if self.closing {
            self.error_dialog.clear();
            self.error_window_requested = false;
            self.error_window_focus_requested = false;
            ui.close_window();
            return;
        }
        let dark = self.model.shell.dark;
        let feedback_before = self.error_dialog.feedback_text().map(str::to_owned);
        let action = self.error_dialog.show(ui, dark);
        if feedback_before.as_deref() != self.error_dialog.feedback_text() {
            // Export success/failure feedback arrives after the OS save dialog
            // outcome; force a redraw so the new status line is immediately visible.
            ui.request_repaint();
            ui.waker().wake();
        }
        if let Some(ErrorAction::Close) = action {
            self.error_dialog.close_active();
            if self.error_dialog.has_active() {
                self.error_window_focus_requested = true;
                ui.waker().wake();
            } else {
                self.error_window_requested = false;
                self.error_window_focus_requested = false;
                ui.close_window();
                ui.waker().wake();
            }
        }
    }

    fn begin_quit(&mut self) {
        self.closing = true;
        self.error_dialog.clear();
        self.error_window_requested = false;
        self.error_window_focus_requested = false;
        // Local hide only: the in-memory history remains valid for this process.
        self.close_send_history_local();
        // Quitting is never a cancel choice: forget any pending confirmation
        // and its automatic-pause ownership; the explicit pause(false) below
        // owns the reset, so no old dialog token can later touch a new round.
        self.discard_cancel_dialog();
        self.abandon_send_cancel();
        self.abandon_send_close();
        self.abandon_receive_close();
        self.qr.close();
        self.close_pair();
        // Drop only the UI send draft; an already-confirmed owned pending
        // batch is core-owned and is not withdrawn or cleared here.
        self.send_host.abort();
        self.tray.clear();
        control::pause(false);
        let _ = self.lifecycle.request_stop();
        if let Some(waker) = &self.waker {
            waker.wake();
        }
    }
}

impl App for PilotApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if ui.window() == Window::MAIN {
            self.main_ui(ui);
        } else if ui.window() == pilot_error::error_window() {
            self.error_window_ui(ui);
        } else if ui.window() == Self::pair_window() {
            self.pair_ui(ui);
        } else if QrPilot::is_window(ui.window()) {
            self.qr
                .show(ui, self.model.shell.dark, self.model.shell.accent);
        } else if ui.window() == cancel_ask_window() {
            self.cancel_dialog_ui(ui);
        } else if ui.window() == send_cancel_ask_window() {
            self.send_cancel_dialog_ui(ui);
        } else if ui.window() == send_close_ask_window() {
            self.send_close_dialog_ui(ui);
        } else if ui.window() == receive_close_ask_window() {
            self.receive_close_dialog_ui(ui);
        } else if ui.window() == send_history_window() {
            self.send_history_ui(ui);
        } else if self.send_progress_windows.contains_window(ui.window()) {
            // Independent send progress window. Pause and cancel chips are
            // offered only when their separate pure guards allow the unique
            // active send round; after cancel is accepted all controls vanish
            // and only neutral interrupting status is drawn. Both clicks are
            // typed intents revalidated by the controlled host handlers below.
            let lifecycle = self.lifecycle.snapshot();
            let facts = SendingPauseFacts::capture(&lifecycle);
            let active = self.send_progress_monitor.active_snapshots();
            let dark = self.model.shell.dark;
            if let Some(action) = self
                .send_progress_windows
                .show_with_cancel(ui, dark, &facts, &active)
            {
                match action {
                    SendProgressAction::Pause(intent) => {
                        self.handle_send_progress_intent(intent, ui);
                    }
                    SendProgressAction::Cancel(intent) => {
                        self.handle_send_cancel_intent(intent, ui);
                    }
                }
            }
        } else if ui.window() == picker_window() {
            // Owned CPUI send picker child: render only the existing Choose
            // snapshot and route explicit intents through PilotSend.
            self.send_picker_ui(ui);
        } else {
            let dark = self.model.shell.dark;
            let pause_available = self.pause_controls_open();
            let window = ui.window();
            let cancel_available = if self.closing {
                false
            } else {
                let engine = self.lifecycle.snapshot();
                let facts = self.receive_windows.cancel_facts(&engine);
                self.receive_windows.cancel_visible_for(window, facts)
            };
            if let Some(intent) =
                self.receive_windows
                    .show(ui, dark, pause_available, cancel_available)
            {
                self.handle_receive_intent(intent, ui);
            }
        }
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        if let Some(timer) = &self.timer {
            timer.acknowledge();
        }
        if self.waker.is_none() {
            let waker = app.waker();
            if let Some(server) = &self.handoff {
                server.set_waker(waker.clone());
            }
            self.waker = Some(waker.clone());
            self.lifecycle.set_notifier(move || {
                waker.wake();
            });
        }
        let tray = self.tray.update(app, &mut self.lifecycle, self.closing);
        self.model.settings.tray = tray.enabled;
        if self.autostart_receive_pending && !self.closing {
            self.autostart_receive_pending = false;
            log::info("CPUI 开机自启动：自动开始接收");
            self.start_receiving();
            app.waker().wake();
        }
        // Hold a tray notice until poll_engine has finished ingesting receipts
        // and showing any authoritative send notice for this update. Submitting
        // the critical tray notice afterwards keeps it as the final visible
        // prompt; tray.quit continues to take effect immediately as before.
        let tray_notice = tray.notice;
        if tray.quit && !self.closing {
            self.begin_quit();
        }
        // Live SendTo handoff: drain requests delivered by the private
        // named-pipe server. Legacy target-less batches open the inert picker;
        // targeted device-submenu batches are queued for direct processing
        // after poll_engine below and never focus the main window.
        if !self.closing {
            let mut incoming = Vec::new();
            if let Some(receiver) = &self.handoff_rx {
                while let Ok(request) = receiver.try_recv() {
                    incoming.push(request);
                }
            }
            if !incoming.is_empty() {
                let mut focus_only = 0usize;
                let mut picker_requests = 0usize;
                let mut direct_requests = 0usize;
                for request in incoming {
                    let is_placeholder = request
                        .target
                        .as_deref()
                        .is_some_and(|target| target == pilot_system::SENDTO_NO_DEVICE_TARGET);
                    if is_placeholder {
                        self.sendto_focus_requested = true;
                        self.model.shell.message =
                            "未发现已连接的设备（请先连接手机并开始接收）".to_owned();
                        focus_only += 1;
                    } else if request.target.is_some() {
                        if request.paths.is_empty() {
                            self.sendto_focus_requested = true;
                            focus_only += 1;
                        } else {
                            self.pending_sendto.push_back(PendingSendTo {
                                request,
                                received_at: Instant::now(),
                                auto_start_tried: false,
                            });
                            direct_requests += 1;
                        }
                    } else if request.paths.is_empty() {
                        // Empty handoff: only bring the running app forward.
                        self.sendto_focus_requested = true;
                        focus_only += 1;
                    } else {
                        self.pending_sendto.push_back(PendingSendTo {
                            request,
                            received_at: Instant::now(),
                            auto_start_tried: false,
                        });
                        self.sendto_focus_requested = true;
                        picker_requests += 1;
                    }
                }
                if picker_requests > 0 {
                    log::info(&format!(
                        "CPUI 发送到：收到 {picker_requests} 个投递请求，准备打开发送选择（不自动发送）"
                    ));
                }
                if direct_requests > 0 {
                    log::info(&format!(
                        "CPUI 发送到：收到 {direct_requests} 个指定设备发送请求，直接发往所选设备"
                    ));
                }
                if focus_only > 0 {
                    log::info("CPUI 发送到：未连接设备或空投递，仅显示主窗口");
                }
            }
            if self.sendto_focus_requested {
                self.sendto_focus_requested = false;
                app.focus_window(Window::MAIN);
                app.waker().wake();
            }
        }
        self.poll_update_check();
        let snapshot = self.poll_engine();
        if !self.closing {
            self.process_direct_sendto(&snapshot);
            #[cfg(feature = "formal-release")]
            {
                let adb_configured = self.lifecycle.config().adb_path.clone();
                self.sendto_menu.sync(
                    self.model.settings.sendto,
                    &snapshot,
                    &self.profile.adb_search_dir,
                    adb_configured.as_deref(),
                );
            }
        }
        // Drain real in-process log records into the bounded terminal ring in
        // the background update too, so the tab is current when next painted.
        let _ = self.drain_terminal_logs();
        if let Some(notice) = tray_notice {
            self.show_background_notice(notice);
        }
        // Reconcile independent read-only send progress windows from this
        // poll's real active snapshots. They open once per active round, update
        // in place, close only locally on Stopped/Retired/GenerationEnded and
        // never pause/cancel or emit a terminal result. A hidden main window
        // (tray, closing=false) leaves sending and these windows alone; app
        // quit only closes our local windows.
        // Observe real pause facts every update so the in-memory pause
        // provenance is cleared as soon as paused becomes false (including a
        // phone/remote/terminal recovery) or the owned round is no longer the
        // unique live active send. A cleared ownership never auto-resumes.
        let pause_facts = SendingPauseFacts::capture(&snapshot);
        let active_send_progress = self.send_progress_monitor.active_snapshots();
        self.send_progress_windows
            .observe_pause_facts(&pause_facts, &active_send_progress);
        // Programmatic hides confirmed from the title-bar × dialog (and any
        // local DismissNow hide) must close the exact native windows. AppControl
        // requests are applied after update returns; close_window never asks
        // close_requested again and ignores an already-closed window.
        drain_pending_native_closes(&mut self.transfer_native_closes, |window| {
            app.close_window(window);
        });
        if self.closing {
            self.abandon_send_cancel();
            self.abandon_send_close();
            self.abandon_receive_close();
            self.send_progress_windows.close_all_local(app);
        } else {
            self.send_progress_windows
                .update(app, &active_send_progress);
        }
        // Independent PC-send cancel confirmation: open only for a pending
        // validated target, close on Continue/expiry/retirement/quit. Never
        // touches receive dialog tokens, AutoPauseHold or control::pause.
        self.sync_send_cancel_dialog(app, &snapshot);
        // Title-bar × confirmation of a live send progress window: only asks
        // "取消传输 / 后台继续传输"; it never hides or changes control by itself.
        self.sync_send_close_dialog(app, &snapshot);
        // Independent read-only history window: only an explicit user intent
        // opens it; local close/quit hides it without clearing stored history.
        self.sync_send_history_window(app);
        // Manual/phone/core changes win over a dialog's transient pause. If the
        // real flag was resumed outside our restore path, drop ownership now so
        // a later Continue/Esc/close cannot unpause a newer pause.
        if self.auto_pause.observe_paused(control::paused()) {
            log::info("CPUI 取消确认框的自动暂停已被手动或核心恢复；旧确认框不再解除暂停");
        }
        self.reconcile_receive_pause(&snapshot);
        self.sync_palette();
        match self.qr.sync(app, snapshot.is_running() && !self.closing) {
            QrSync::Accepted => self.qr_pairing_resume_pending = true,
            QrSync::WindowLost => {
                self.show_background_notice("扫码窗口不可用，已撤回本轮邀请".to_owned());
            }
            _ => {}
        }
        self.sync_pair(app, &snapshot);
        // Open/focus/retire the owned send picker child and track only the
        // queue state of an owned batch already confirmed through PilotSend.
        // Before confirmation this is read-only and never touches pending.
        let mut send_sink = GlobalPendingSink;
        if let Some(status) = self
            .send_host
            .tick(app, &snapshot, self.closing, &mut send_sink)
        {
            self.apply_send_status(status, false);
        }
        // A Taken/Expired notice that arrived while another non-authority
        // prompt occupied message was deferred by the background apply above;
        // flush it once the area is writable again, never repeatedly. Hints
        // superseded by a visible authoritative result were ignored instead.
        self.flush_pending_send_status();
        // Authoritative send notices were already taken and shown immediately
        // inside poll_engine (main_ui also polls); tick/flush above only handle
        // queue-only hints, which the visible authority ignored or deferred.
        // `control::paused()` is the only pause source: it includes local clicks
        // and the phone's PAUSE_STATE (session.rs apply_pause_state). The monitor
        // projects OpState::Paused/Running with the same round and operation id.
        let receive =
            self.receive_monitor
                .sample_at_paused(&snapshot, Instant::now(), control::paused());
        let mut active: std::collections::BTreeMap<_, _> = receive
            .active
            .into_iter()
            .map(|entry| (entry.session_key, entry.snapshot))
            .collect();
        // Authoritative projected receipts overlay/terminalize telemetry only
        // for the current live generation. InProgress leaves running telemetry
        // untouched; only explicit Completed becomes Done/100, failures become
        // red terminal, interruption/unknown become neutral warning terminals.
        self.receipt_host.present(&mut active);
        // Real core state only: a cancel counts as in progress while the receive
        // guard is held and the one-shot request gate says it was accepted. The
        // panel layer combines it with the exact round the core accepted.
        let real_cancelling = control::receiving() && control::cancel_requested();
        self.receive_windows
            .update(app, active, snapshot.generation, real_cancelling);
        // Open, refocus or safely retire the confirmation dialog for this frame.
        self.sync_cancel_dialog(app, &snapshot);
        // Title-bar × confirmation of a live receive progress window: only asks
        // “取消接收 / 后台继续接收”, never hides or changes control by itself.
        self.sync_receive_close_dialog(app, &snapshot);
        // Error reports from this poll/update (pairing, engine, receipts,
        // settings, tray/background) are presented in one independent window.
        self.sync_error_dialog(app);
        match self.refresh_interval() {
            None => {
                self.timer = None;
                self.timer_attempted = false;
            }
            Some(interval) => {
                if let Some(timer) = &self.timer {
                    // Raise to 16 ms as soon as a receive panel is mounted and
                    // fall back to 120 ms when the last panel is closed/dismissed.
                    timer.set_interval(interval);
                } else if !self.timer_attempted {
                    self.timer_attempted = true;
                    match Tick::start(interval, app.waker()) {
                        Ok(timer) => self.timer = Some(timer),
                        Err(error) => log::warn(&format!("CPUI 后台刷新不可用：{error}")),
                    }
                }
            }
        }
        if (self.closing || app.windows().is_empty())
            && self.lifecycle.phase() == LifecyclePhase::Stopped
            && !self.tray.needs_pulse()
        {
            app.quit();
        }
    }

    fn close_requested(&mut self, window: Window) -> bool {
        if window == send_history_window() {
            // Title-bar close only hides the local read-only view. History stays
            // in memory and the next explicit entry click reopens it. No control,
            // pause, cancel, pending or receive path is touched.
            self.close_send_history_local();
            if let Some(waker) = &self.waker {
                waker.wake();
            }
            return true;
        }
        if window == send_cancel_ask_window() {
            // Title-bar close of the PC-send confirmation alone is Continue, but
            // CPUI asks children BEFORE their parent when the progress window is
            // being closed: the same callback is also this dialog’s cascade probe.
            // Mutating the pending ask here would consume it even though the
            // parent then refuses to close. So only agree to native close now;
            // leave every bit of state intact for the parent handler to observe.
            // If this child really closes, the runner removes only this window and
            // calls update; sync_send_cancel_dialog then sees the still-pending ask
            // with no native window and consumes it as Continue without any
            // control::pause/cancel call. A parent × instead gets AlreadyPending.
            if let Some(waker) = &self.waker {
                waker.wake();
            }
            return true;
        }
        if window == send_close_ask_window() {
            // Same child-first cascade contract for “取消传输 / 后台继续传输”的
            // 确认窗. Do not abandon the ask in this probe: a real close of this
            // dialog alone is reconciled by sync_send_close_dialog once update
            // observes that the native window is gone (returns to the progress
            // window, nothing hidden/paused/cancelled). When the parent progress
            // window is being closed, the parent handler still sees close_pending
            // and refuses native close, so the confirmation remains untouched.
            if let Some(waker) = &self.waker {
                waker.wake();
            }
            return true;
        }
        if self.send_progress_windows.contains_window(window) {
            // Title-bar × on a live send progress window never hides or cancels
            // directly. Bind a one-shot question first: the operator explicitly
            // chooses “取消传输…” (which only opens the existing independent
            // Keep/Discard confirmation) or “后台继续传输” (hide only; an owned
            // pause of this very window is restored by the existing safety rule,
            // a phone/remote pause stays paused). Repeated clicks or a concurrently
            // open cancel confirmation change nothing. Already interrupting/ended
            // local views keep the old local-only hide.
            if self.closing {
                // App is already quitting: only local cleanup, no question.
                self.hide_send_progress_window(window);
                return true;
            }
            let lifecycle = self.lifecycle.snapshot();
            let facts = SendingPauseFacts::capture(&lifecycle);
            let active = self.send_progress_monitor.active_snapshots();
            let outcome = self
                .send_progress_windows
                .request_title_close(window, &facts, &active);
            match outcome {
                SendTitleCloseOutcome::Ask => {
                    log::info("CPUI 发送进度窗标题栏关闭：等待确认取消传输还是后台继续（尚未隐藏、暂停或取消）");
                    if let Some(waker) = &self.waker {
                        waker.wake();
                    }
                }
                SendTitleCloseOutcome::AlreadyPending => {
                    log::info(
                        "CPUI 发送进度窗标题栏关闭被忽略：已有确认待处理（未隐藏、未改变状态）",
                    );
                    if let Some(waker) = &self.waker {
                        waker.wake();
                    }
                }
                SendTitleCloseOutcome::DismissNow => {
                    self.hide_send_progress_window(window);
                }
            }
            // CPUI contract: false keeps the native progress window (and its
            // open confirmation child) alive. Ask/AlreadyPending must refuse
            // native close; only DismissNow agrees, matching the old local hide.
            return title_close_permits_native_close(outcome);
        }
        if window == picker_window() {
            // Title-bar close of the send picker dismisses only this draft. It
            // is never CancelSend, never withdraws an owned pending batch and
            // never deletes or moves a staged file.
            if self.closing {
                self.send_host.abort();
            } else {
                let lifecycle = self.lifecycle.snapshot();
                let mut sink = GlobalPendingSink;
                if let Some(status) = self.send_host.dismiss_titlebar(&lifecycle, &mut sink) {
                    self.apply_send_status(status, true);
                }
                if let Some(waker) = &self.waker {
                    waker.wake();
                }
            }
            return true;
        }
        if window == pilot_error::error_window() {
            self.error_dialog.close_active();
            if self.error_dialog.has_active() {
                self.error_window_focus_requested = true;
            } else {
                self.error_window_requested = false;
                self.error_window_focus_requested = false;
            }
            if let Some(waker) = &self.waker {
                waker.wake();
            }
            return true;
        }
        if window == Self::pair_window() {
            self.close_pair();
            return true;
        }
        if self.qr.dismiss(window) {
            return true;
        }
        if window == cancel_ask_window() {
            // CPUI asks children before a parent progress window. Do not consume
            // the pending ask or release its auto pause in this callback: that
            // would make a parent title-bar × probe mutate state even though the
            // parent then refuses to close. Just agree to native close here.
            // A real close of this dialog alone removes only this window and
            // calls update; sync_cancel_dialog then sees the still-pending ask with
            // no native window, consumes it as Continue and restores only the auto
            // pause owned by its token. A parent × sees AlreadyPending and keeps
            // both the dialog and its pending ask untouched.
            if let Some(waker) = &self.waker {
                waker.wake();
            }
            return true;
        }
        if window == receive_close_ask_window() {
            // Same child-first cascade contract as the send close confirm. The
            // real own-titlebar close is reconciled by sync_receive_close_dialog
            // once update observes the native confirm window gone (returns to the
            // progress window, no hide/pause/cancel). A parent progress × still sees
            // close_pending and refuses native close, leaving everything intact.
            if let Some(waker) = &self.waker {
                waker.wake();
            }
            return true;
        }
        if self.receive_windows.contains_window(window) {
            // Title-bar × on a live receive progress window never hides or
            // cancels directly. Bind a one-shot question first: the operator
            // explicitly chooses “取消接收…” (which only opens the existing
            // independent Keep/Discard confirmation and its core-owned auto
            // pause) or “后台继续接收” (hide only; the preserved rule resumes
            // first only when paused and this was the last live receive panel).
            // Repeated × or a concurrently open cancel dialog changes nothing.
            // Terminal/interrupting/non-live panels keep the old local hide.
            if self.closing {
                self.hide_receive_window(window);
                return true;
            }
            let engine = self.lifecycle.snapshot();
            let outcome = self.receive_windows.request_title_close(window, &engine);
            match outcome {
                ReceiveTitleCloseOutcome::Ask => {
                    log::info("CPUI 接收进度窗标题栏关闭：等待确认取消接收还是后台继续（尚未隐藏、暂停或取消）");
                    if let Some(waker) = &self.waker {
                        waker.wake();
                    }
                }
                ReceiveTitleCloseOutcome::AlreadyPending => {
                    log::info(
                        "CPUI 接收进度窗标题栏关闭被忽略：已有确认待处理（未隐藏、未改变状态）",
                    );
                    if let Some(waker) = &self.waker {
                        waker.wake();
                    }
                }
                ReceiveTitleCloseOutcome::DismissNow => {
                    self.hide_receive_window(window);
                }
            }
            // CPUI false keeps the native receive window alive while asking or
            // when a confirmation is already open; only DismissNow agrees to close.
            return receive_title_close_permits_native_close(outcome);
        }
        if window != Window::MAIN {
            // Any remaining owned transient child keeps the old local-only hide.
            self.hide_receive_window(window);
            return true;
        }
        self.qr.close();
        self.close_pair();
        // Closing/hiding CPUI's main window discards only an unconfirmed send
        // draft; an owned batch already confirmed into pending is untouched.
        self.send_host.abort();
        if self.tray.request_close(self.closing) {
            if let Some(waker) = &self.waker {
                waker.wake();
            }
        } else if !self.closing {
            self.begin_quit();
        }
        false
    }
}

pub(super) fn launch(args: Vec<OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    let startup = pilot_profile::parse_args(args.iter().cloned())?;
    let profile = match pilot_profile::open(args, &exe) {
        Ok(profile) => profile,
        Err(pilot_profile::PilotOpenError::AlreadyRunning) => {
            match startup.mode {
                LaunchMode::SendTo => {
                    return match pilot_handoff::deliver_request(
                        startup.send_target.as_deref(),
                        &startup.send_paths,
                    ) {
                        Ok(()) => Ok(()),
                        Err(error) => Err(Box::new(std::io::Error::new(
                            std::io::ErrorKind::Other,
                            format!("无法把文件交给已运行的 {}：{error}", super::PRODUCT_NAME),
                        ))),
                    };
                }
                // A second login launch is already running: keep it quiet.
                LaunchMode::Autostart => return Ok(()),
                LaunchMode::Normal => {
                    // Double-clicking while the trial is already running asks
                    // the live instance to show its main window instead of
                    // popping an "already running" error.
                    return match pilot_handoff::deliver(&[]) {
                        Ok(()) => Ok(()),
                        Err(error) => Err(Box::new(std::io::Error::new(
                            std::io::ErrorKind::Other,
                            format!("无法显示已运行的 CPUI 试用窗口：{error}"),
                        ))),
                    };
                }
            }
        }
        Err(error) => return Err(Box::new(error)),
    };
    log::init(Some(profile.log_path.clone()), false);
    log::set_console(false);
    log::install_panic_hook();
    if profile.startup.mode == LaunchMode::Autostart {
        log::info("CPUI 开机自启动：等待试用托盘就绪后隐藏主窗口（失败时保持主窗可见）");
    }
    // Terminal tab: subscribe to records emitted by this process after this
    // point. Installed after log::init so the startup line with the log path
    // is not mirrored into the UI. The terminal never opens or reads any log
    // file; it only displays these in-process records and real host events.
    let (terminal_sink, terminal_receiver) =
        std::sync::mpsc::sync_channel(pilot_terminal::TERMINAL_FEED_CAPACITY);
    log::set_record_sink(terminal_sink);
    i18n::set_lang(profile.config.lang.unwrap_or_else(detect_lang));
    let app = PilotApp::new(profile, TerminalFeed::new(terminal_receiver));
    let options = Options::new(TITLE)
        .size(layout::MIN_WIDTH, layout::MIN_HEIGHT)
        .min_size(layout::MIN_WIDTH, layout::MIN_HEIGHT)
        .max_size(layout::MAX_WIDTH, layout::MAX_HEIGHT)
        .appearance(appearance(app.model.settings.theme));
    let options =
        if let Ok(icon) = cpui::Bitmap::from_png(include_bytes!("../../../ui/logo-accent.png")) {
            options.icon(icon)
        } else {
            options
        };
    cpui::run(options, app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::pilot_send_receipts::{
        send_notice, ProjectedSendReceipt, SendNotice, SendNoticeTone, SendReceiptState,
        SendUncertainReason,
    };
    use super::super::pilot_terminal::{TerminalLevel, TerminalModel};
    use super::{
        apply_background_send_status_line, apply_critical_background_notice_line,
        apply_send_authority_status_line, apply_send_status_line, apply_send_status_with_authority,
        cancel_dialog_options, drain_pending_native_closes, flush_pending_send_status_line,
        flush_pending_send_status_line_with_authority, format_send_attention_digest,
        format_send_authority_digest, format_send_main_window_text, receive_close_dialog_options,
        receive_title_close_permits_native_close, refresh_interval, release_dialog_pause,
        resumes_before_dismiss, retire_send_status_for_terminal_only_authority,
        send_authority_visible, send_close_dialog_options, send_message_writable,
        send_notice_requires_main_window, send_notice_terminal_level, send_notice_tone_label,
        title_close_permits_native_close, AutoPauseHold, CancelPauseOutcome,
        DeferredBackgroundNotices, PendingNativeCloses, IDLE_REFRESH, LIVE_REFRESH,
        MAX_SEND_DIGEST_GROUPS, SEND_NOTICE_DROPPED_TEXT,
    };
    use hfx_receiver::control::DialogPauseRelease;
    use hfx_receiver::send_terminal::Outcome;
    use std::cell::Cell;
    use std::time::Duration;

    #[test]
    fn live_receive_panels_refresh_at_slint_16ms_while_idle_stays_at_120ms() {
        assert_eq!(LIVE_REFRESH, Duration::from_millis(16));
        assert_eq!(IDLE_REFRESH, Duration::from_millis(120));
        // Active receive window(s): 60 Hz like the locked Slint timer.
        assert_eq!(refresh_interval(true, true), Some(LIVE_REFRESH));
        // Engine running with no live receive panel (waiting/connecting) or
        // only tray pulses: keep the previous slow heartbeat.
        assert_eq!(refresh_interval(true, false), Some(IDLE_REFRESH));
        // Stopped engine without tray work needs no timer at all, even if a
        // stale panel flag were ever passed; update clears the timer.
        assert_eq!(refresh_interval(false, false), None);
        assert_eq!(refresh_interval(false, true), None);
    }

    #[test]
    fn hiding_the_last_live_receive_panel_resumes_first_only_while_paused() {
        // Paused + last visible panel: resume before dismiss so no invisible
        // pause is left behind.
        assert!(resumes_before_dismiss(true, true));
        // Paused with another live panel still showing 继续: keep the shared
        // pause and let only this window hide.
        assert!(!resumes_before_dismiss(true, false));
        // Not paused: ordinary dismissal never writes the control flag.
        assert!(!resumes_before_dismiss(false, true));
        assert!(!resumes_before_dismiss(false, false));
    }

    #[test]
    fn cancel_dialog_is_fixed_size_topmost_child_centered_on_exact_receive_panel() {
        use super::super::pilot_windows::CancelTarget;
        use super::super::settings::ThemeMode;
        use super::super::transfer::OperationId;
        use super::cancel::{WINDOW_HEIGHT, WINDOW_WIDTH};
        use cpui::{Appearance, Window};

        let parent = Window::named(("cpui-live-receive", "serial-a"));
        let target = CancelTarget {
            window: parent,
            session: "serial-a".to_owned(),
            op: OperationId::from_parts("serial-a", 3),
            generation: 7,
        };
        assert_ne!(parent, Window::MAIN);
        assert_ne!(parent, super::cancel_ask_window());

        let options = cancel_dialog_options(&target, ThemeMode::Dark);
        assert_eq!(options.title, "取消接收");
        assert_eq!(options.size, (WINDOW_WIDTH, WINDOW_HEIGHT));
        assert_eq!(options.size, (424.0, 172.0));
        assert_eq!(options.min_size, Some((424.0, 172.0)));
        assert_eq!(options.max_size, Some((424.0, 172.0)));
        assert!(
            !options.resizable,
            "the locked dialog is a fixed 424x172 window"
        );
        assert!(
            options.always_on_top,
            "independent on-top over the transfer window"
        );
        assert!(
            options.focused,
            "the confirmation takes the keyboard for Tab/Esc/Enter"
        );
        assert!(options.centered, "centred over its parent receive panel");
        assert_eq!(options.position, None);
        assert_eq!(options.parent, Some(parent));
        assert_eq!(options.appearance, Appearance::Dark);

        let light = cancel_dialog_options(&target, ThemeMode::Light);
        assert_eq!(light.appearance, Appearance::Light);
        assert_eq!(light.parent, Some(parent));
        assert_eq!(light.size, (424.0, 172.0));
        assert!(light.always_on_top);
    }

    #[test]
    fn send_cancel_dialog_is_independent_fixed_424x172_owned_by_send_progress_window() {
        use super::super::settings::ThemeMode;
        use super::cancel::{WINDOW_HEIGHT, WINDOW_WIDTH};
        use cpui::{Appearance, Window};

        let origin = Window::named(("cpui-send-progress", 41u64, 2u64));
        let send_dialog = super::send_cancel_ask_window();
        assert_ne!(send_dialog, super::cancel_ask_window());
        assert_ne!(send_dialog, origin);
        assert_ne!(send_dialog, Window::MAIN);

        let dark = super::send_cancel_dialog_options(origin, ThemeMode::Dark);
        assert_eq!(dark.title, "取消发送");
        assert_eq!(dark.size, (WINDOW_WIDTH, WINDOW_HEIGHT));
        assert_eq!(dark.size, (424.0, 172.0));
        assert_eq!(dark.min_size, Some((424.0, 172.0)));
        assert_eq!(dark.max_size, Some((424.0, 172.0)));
        assert!(!dark.resizable);
        assert!(dark.always_on_top);
        assert!(dark.focused);
        assert!(dark.centered);
        assert_eq!(dark.position, None);
        assert_eq!(dark.parent, Some(origin));
        assert_eq!(dark.appearance, Appearance::Dark);
        let light = super::send_cancel_dialog_options(origin, ThemeMode::Light);
        assert_eq!(light.title, "取消发送");
        assert_eq!(light.parent, Some(origin));
        assert_eq!(light.appearance, Appearance::Light);
        assert!(light.always_on_top);
        assert_eq!(light.size, (424.0, 172.0));
    }

    #[test]
    fn send_close_dialog_is_independent_fixed_424x172_owned_by_send_progress_window() {
        use super::super::pilot_send_progress::send_cancel_ask_window;
        use super::super::settings::ThemeMode;
        use super::cancel::{WINDOW_HEIGHT, WINDOW_WIDTH};
        use super::send_close_ask_window;
        use cpui::{Appearance, Window};

        let origin = Window::named(("cpui-send-progress", 71u64, 1u64));
        let dialog = send_close_ask_window();
        assert_ne!(dialog, origin);
        assert_ne!(dialog, Window::MAIN);
        assert_ne!(dialog, super::cancel_ask_window());
        assert_ne!(
            dialog,
            send_cancel_ask_window(),
            "never aliases the cancel confirm"
        );

        let dark = send_close_dialog_options(origin, ThemeMode::Dark);
        assert_eq!(dark.title, "关闭进度窗口");
        assert_eq!(dark.size, (WINDOW_WIDTH, WINDOW_HEIGHT));
        assert_eq!(dark.size, (424.0, 172.0));
        assert_eq!(dark.min_size, Some((424.0, 172.0)));
        assert_eq!(dark.max_size, Some((424.0, 172.0)));
        assert!(!dark.resizable);
        assert!(dark.always_on_top);
        assert!(dark.focused);
        assert!(dark.centered);
        assert_eq!(dark.position, None);
        assert_eq!(dark.parent, Some(origin));
        assert_eq!(dark.appearance, Appearance::Dark);
        let light = send_close_dialog_options(origin, ThemeMode::Light);
        assert_eq!(light.title, "关闭进度窗口");
        assert_eq!(light.parent, Some(origin));
        assert_eq!(light.appearance, Appearance::Light);
        assert!(light.always_on_top);
        assert_eq!(light.size, (424.0, 172.0));
    }

    #[test]
    fn r25_native_title_close_contract_only_permits_dismiss_now_and_background_queues_native_close()
    {
        use super::super::pilot_send_progress::SendTitleCloseOutcome;
        use cpui::Window;

        // CPUI App::close_requested: true agrees to destroy the native window.
        // Asking (or an already pending confirmation) must keep it open; only
        // the old local-only DismissNow path lets the native window go.
        assert!(!title_close_permits_native_close(
            SendTitleCloseOutcome::Ask
        ));
        assert!(!title_close_permits_native_close(
            SendTitleCloseOutcome::AlreadyPending
        ));
        assert!(title_close_permits_native_close(
            SendTitleCloseOutcome::DismissNow
        ));

        // “后台继续传输” removes the panel from the pure model; the host must
        // also request the exact native origin close or CPUI leaves a ghost.
        let origin = Window::named(("cpui-send-progress", 72u64, 1u64));
        let other = Window::named(("cpui-send-progress", 72u64, 2u64));
        let confirm = super::send_close_ask_window();
        let mut queue = PendingNativeCloses::default();
        queue.request(origin);
        queue.request(origin);
        queue.request(other);
        assert!(
            !queue.windows.contains(&confirm),
            "only the exact origin is hidden"
        );
        let mut closed = Vec::new();
        drain_pending_native_closes(&mut queue, |window| closed.push(window));
        assert_eq!(closed, vec![origin, other], "once each, in request order");
        assert!(queue.take().is_empty(), "drained requests never replay");
        drain_pending_native_closes(&mut queue, |window| closed.push(window));
        assert_eq!(closed, vec![origin, other]);
    }

    #[test]
    fn receive_close_dialog_is_independent_fixed_424x172_owned_by_receive_progress_window() {
        use super::super::pilot_receive_close::{WINDOW_HEIGHT, WINDOW_WIDTH};
        use super::super::settings::ThemeMode;
        use cpui::{Appearance, Window};

        let origin = Window::named(("cpui-live-receive", "serial-a"));
        let dialog = super::receive_close_ask_window();
        assert_ne!(dialog, origin);
        assert_ne!(dialog, Window::MAIN);
        assert_ne!(dialog, super::cancel_ask_window());
        assert_ne!(dialog, super::send_cancel_ask_window());
        assert_ne!(dialog, super::send_close_ask_window());
        let dark = receive_close_dialog_options(origin, ThemeMode::Dark);
        assert_eq!(dark.title, "关闭接收窗口");
        assert_eq!(dark.size, (WINDOW_WIDTH, WINDOW_HEIGHT));
        assert_eq!(dark.size, (424.0, 172.0));
        assert_eq!(dark.min_size, Some((424.0, 172.0)));
        assert_eq!(dark.max_size, Some((424.0, 172.0)));
        assert!(!dark.resizable && dark.always_on_top && dark.focused && dark.centered);
        assert_eq!(dark.position, None);
        assert_eq!(dark.parent, Some(origin));
        assert_eq!(dark.appearance, Appearance::Dark);
        let light = receive_close_dialog_options(origin, ThemeMode::Light);
        assert_eq!(light.title, "关闭接收窗口");
        assert_eq!(light.parent, Some(origin));
        assert_eq!(light.appearance, Appearance::Light);
        assert_eq!(light.size, (424.0, 172.0));
    }

    #[test]
    fn r26_receive_native_title_close_contract_only_permits_dismiss_now_and_background_queues_native_close(
    ) {
        use super::super::pilot_windows::ReceiveTitleCloseOutcome;
        use cpui::Window;
        assert!(!receive_title_close_permits_native_close(
            ReceiveTitleCloseOutcome::Ask
        ));
        assert!(!receive_title_close_permits_native_close(
            ReceiveTitleCloseOutcome::AlreadyPending
        ));
        assert!(receive_title_close_permits_native_close(
            ReceiveTitleCloseOutcome::DismissNow
        ));
        let origin = Window::named(("cpui-live-receive", "serial-b"));
        let confirm = super::receive_close_ask_window();
        let mut queue = PendingNativeCloses::default();
        queue.request(origin);
        queue.request(origin);
        assert!(!queue.windows.contains(&confirm));
        let mut closed = Vec::new();
        drain_pending_native_closes(&mut queue, |window| closed.push(window));
        assert_eq!(closed, vec![origin]);
        drain_pending_native_closes(&mut queue, |window| closed.push(window));
        assert_eq!(closed, vec![origin], "drained close requests never replay");
    }

    fn offer_release(
        hold: &mut AutoPauseHold,
        token: Option<u64>,
        outcome: DialogPauseRelease,
        calls: &Cell<u32>,
    ) -> CancelPauseOutcome {
        release_dialog_pause(hold, token, || {
            calls.set(calls.get() + 1);
            outcome
        })
    }

    #[test]
    fn cancel_click_auto_pauses_running_receive_then_continue_restores_running() {
        let mut hold = AutoPauseHold::default();
        // The core's begin_cancel_dialog_pause returned true: it installed the
        // local-only pause hold and immediately froze P.
        let (token, owns_pause) = hold.on_cancel_requested(true);
        assert!(
            owns_pause,
            "running receive: core installed the dialog pause"
        );
        assert_eq!(hold.active, Some(token));
        assert!(hold.owns_pause);
        // Continue/Escape/title close delegate to the core end exactly once.
        let calls = Cell::new(0);
        let release = offer_release(&mut hold, Some(token), DialogPauseRelease::Resumed, &calls);
        assert_eq!(calls.get(), 1, "active owning token calls core end once");
        assert!(matches!(
            release,
            CancelPauseOutcome::Core(DialogPauseRelease::Resumed)
        ));
        assert_eq!(hold.active, None);
        assert!(!hold.owns_pause);
        // A repeated/late close of the same dialog must not call end again.
        let again = offer_release(&mut hold, Some(token), DialogPauseRelease::Resumed, &calls);
        assert_eq!(
            calls.get(),
            1,
            "stale host token never touches the core hold"
        );
        assert!(matches!(again, CancelPauseOutcome::StaleHostToken));
    }

    #[test]
    fn already_paused_before_cancel_stays_paused_after_continue_escape_or_title_close() {
        for why in ["Continue", "Escape", "title-bar close"] {
            let mut hold = AutoPauseHold::default();
            // Core begin returned false: already paused (manual/confirmed phone).
            // The host still records the dialog token but owns nothing.
            let (token, owns_pause) = hold.on_cancel_requested(false);
            assert!(!owns_pause, "{why}: original pause is not dialog-owned");
            assert!(!hold.owns_pause);
            assert_eq!(hold.active, Some(token));
            let calls = Cell::new(0);
            // Even if a fake end would claim Resumed, it must never be called.
            let release =
                offer_release(&mut hold, Some(token), DialogPauseRelease::Resumed, &calls);
            assert_eq!(calls.get(), 0, "{why}: owns=false must never call core end");
            assert!(matches!(release, CancelPauseOutcome::KeptOriginalPause));
            assert_eq!(hold.active, None);
            assert!(!hold.owns_pause);
            // Repeated close is stale; still no core end call.
            let again = offer_release(&mut hold, Some(token), DialogPauseRelease::Resumed, &calls);
            assert_eq!(calls.get(), 0, "{why}");
            assert!(matches!(again, CancelPauseOutcome::StaleHostToken));
        }
    }

    #[test]
    fn escape_title_close_and_target_expiry_release_through_core_exactly_once() {
        for why in ["Escape", "title-bar close", "target expired without commit"] {
            let mut hold = AutoPauseHold::default();
            let (token, owns_pause) = hold.on_cancel_requested(true);
            assert!(owns_pause);
            let calls = Cell::new(0);
            let release =
                offer_release(&mut hold, Some(token), DialogPauseRelease::Resumed, &calls);
            assert_eq!(calls.get(), 1, "{why}: one core end call");
            assert!(matches!(
                release,
                CancelPauseOutcome::Core(DialogPauseRelease::Resumed)
            ));
            let again = offer_release(&mut hold, Some(token), DialogPauseRelease::Resumed, &calls);
            assert_eq!(calls.get(), 1, "{why}: duplicate/reopened close is stale");
            assert!(matches!(again, CancelPauseOutcome::StaleHostToken));
        }
        // If the core/phone already resumed (P false also clears the core hold),
        // host observation releases the token so no later end call is made.
        let mut hold = AutoPauseHold::default();
        let (token, owns_pause) = hold.on_cancel_requested(true);
        assert!(owns_pause);
        assert!(!hold.observe_paused(true), "still the effective held pause");
        assert!(
            hold.observe_paused(false),
            "core/phone resume releases ownership"
        );
        assert_eq!(hold.active, None);
        let calls = Cell::new(0);
        let release = offer_release(&mut hold, Some(token), DialogPauseRelease::Resumed, &calls);
        assert_eq!(calls.get(), 0);
        assert!(matches!(release, CancelPauseOutcome::StaleHostToken));
    }

    #[test]
    fn confirmed_cancel_keeps_pause_for_core_and_never_calls_end() {
        let mut hold = AutoPauseHold::default();
        let (token, owns_pause) = hold.on_cancel_requested(true);
        assert!(owns_pause);
        assert!(
            hold.on_confirmed(token),
            "the dialog-owned pause stays for core cancel"
        );
        assert_eq!(hold.active, None);
        assert!(!hold.owns_pause);
        // Keep/Discard hand off to control::cancel_receive, which clears the
        // core hold; host must not call end_cancel_dialog_pause here.
        let calls = Cell::new(0);
        let release = offer_release(&mut hold, Some(token), DialogPauseRelease::Resumed, &calls);
        assert_eq!(calls.get(), 0, "confirmed cancel never calls core end");
        assert!(matches!(release, CancelPauseOutcome::StaleHostToken));
        // Originally paused: begin returned false, confirmation owns nothing and
        // still never calls end.
        let mut hold = AutoPauseHold::default();
        let (token, owns_pause) = hold.on_cancel_requested(false);
        assert!(!owns_pause);
        assert!(!hold.on_confirmed(token));
        assert_eq!(hold.active, None);
        let release = offer_release(&mut hold, Some(token), DialogPauseRelease::Resumed, &calls);
        assert_eq!(calls.get(), 0);
        assert!(matches!(release, CancelPauseOutcome::StaleHostToken));
    }

    #[test]
    fn manual_resume_or_repause_wins_and_never_ends_the_core_hold_from_old_dialog() {
        let mut hold = AutoPauseHold::default();
        let (token, owns_pause) = hold.on_cancel_requested(true);
        assert!(owns_pause);
        // User clicks 继续 while dialog open: host clears its token, then
        // control::pause(false) lets the core clear the dialog hold as manual.
        assert!(hold.manual_override());
        assert_eq!(hold.active, None);
        assert!(!hold.owns_pause);
        let calls = Cell::new(0);
        let release = offer_release(&mut hold, Some(token), DialogPauseRelease::Resumed, &calls);
        assert_eq!(
            calls.get(),
            0,
            "old dialog must not call core end after manual takeover"
        );
        assert!(matches!(release, CancelPauseOutcome::StaleHostToken));
        // Manual gesture with no auto hold never becomes dialog-owned.
        let mut manual_only = AutoPauseHold::default();
        assert!(!manual_only.manual_override());
        let release = offer_release(
            &mut manual_only,
            Some(token),
            DialogPauseRelease::Resumed,
            &calls,
        );
        assert_eq!(calls.get(), 0);
        assert!(matches!(release, CancelPauseOutcome::StaleHostToken));
        // Originally paused (owns=false) then manual resume: the host token is
        // cleared too, and the old dialog never calls core end later.
        let mut original_pause = AutoPauseHold::default();
        let (token, owns_pause) = original_pause.on_cancel_requested(false);
        assert!(!owns_pause);
        assert!(!original_pause.manual_override());
        assert_eq!(original_pause.active, None);
        let original_calls = Cell::new(0);
        let release = offer_release(
            &mut original_pause,
            Some(token),
            DialogPauseRelease::Resumed,
            &original_calls,
        );
        assert_eq!(original_calls.get(), 0);
        assert!(matches!(release, CancelPauseOutcome::StaleHostToken));
        // Observed core/phone-driven resume also finalizes the host token.
        let mut polled = AutoPauseHold::default();
        let (token, owns_pause) = polled.on_cancel_requested(true);
        assert!(owns_pause);
        assert!(polled.observe_paused(false));
        let release = offer_release(
            &mut polled,
            Some(token),
            DialogPauseRelease::Resumed,
            &calls,
        );
        assert_eq!(calls.get(), 0);
        assert!(matches!(release, CancelPauseOutcome::StaleHostToken));
    }

    #[test]
    fn reopened_dialog_uses_new_token_and_old_token_never_ends_core_hold() {
        let mut hold = AutoPauseHold::default();
        let (first, first_owns) = hold.on_cancel_requested(true);
        assert!(first_owns);
        let first_calls = Cell::new(0);
        let first_release = offer_release(
            &mut hold,
            Some(first),
            DialogPauseRelease::Resumed,
            &first_calls,
        );
        assert_eq!(first_calls.get(), 1);
        assert!(matches!(
            first_release,
            CancelPauseOutcome::Core(DialogPauseRelease::Resumed)
        ));
        // A duplicate click while pending is refused earlier by
        // ReceiveWindows::request_cancel (ConfirmationPending), so no second
        // begin/token happens. A properly reopened dialog gets a new token.
        let (second, second_owns) = hold.on_cancel_requested(true);
        assert_ne!(first, second);
        assert!(second_owns);
        assert_eq!(hold.active, Some(second));
        let old_calls = Cell::new(0);
        let old_release = offer_release(
            &mut hold,
            Some(first),
            DialogPauseRelease::Resumed,
            &old_calls,
        );
        assert_eq!(
            old_calls.get(),
            0,
            "old token must not end the new dialog hold"
        );
        assert!(matches!(old_release, CancelPauseOutcome::StaleHostToken));
        assert_eq!(hold.active, Some(second));
        assert!(hold.owns_pause);
        let second_calls = Cell::new(0);
        let second_release = offer_release(
            &mut hold,
            Some(second),
            DialogPauseRelease::Resumed,
            &second_calls,
        );
        assert_eq!(second_calls.get(), 1);
        assert!(matches!(
            second_release,
            CancelPauseOutcome::Core(DialogPauseRelease::Resumed)
        ));
        assert_eq!(hold.active, None);
    }

    #[test]
    fn history_restart_forgets_old_owner_and_new_round_hold_is_independent() {
        let mut hold = AutoPauseHold::default();
        let (old, old_owns) = hold.on_cancel_requested(true);
        assert!(old_owns);
        // Stop/quit/start/new round: host forgets its token because its own
        // control::pause(false)/cancel/reset already clears the core hold.
        hold.forget();
        assert_eq!(hold.active, None);
        assert!(!hold.owns_pause);
        let old_calls = Cell::new(0);
        let old_release = offer_release(
            &mut hold,
            Some(old),
            DialogPauseRelease::Resumed,
            &old_calls,
        );
        assert_eq!(
            old_calls.get(),
            0,
            "previous-round dialog cannot call core end"
        );
        assert!(matches!(old_release, CancelPauseOutcome::StaleHostToken));
        let (new, new_owns) = hold.on_cancel_requested(true);
        assert!(new_owns);
        assert_ne!(old, new);
        let new_calls = Cell::new(0);
        let new_release = offer_release(
            &mut hold,
            Some(new),
            DialogPauseRelease::Resumed,
            &new_calls,
        );
        assert_eq!(new_calls.get(), 1);
        assert!(matches!(
            new_release,
            CancelPauseOutcome::Core(DialogPauseRelease::Resumed)
        ));
        // Token wrap-around skips zero so `None`/old defaults never collide.
        let mut wrapped = AutoPauseHold {
            next_token: u64::MAX,
            active: None,
            owns_pause: false,
        };
        let (token, owns_pause) = wrapped.on_cancel_requested(true);
        assert_ne!(token, 0);
        assert!(owns_pause);
    }

    #[test]
    fn phone_pause_candidate_or_source_takeover_is_decided_by_core_not_host() {
        // Host model test: the core reports LeftPaused because a phone pause
        // candidate existed before the click or arrived/took over during the
        // dialog. On the first end the core consumes the hold and may enter its
        // Releasing watch; the host token is already consumed. The host must
        // accept that decision, never call end a second time and never fall back
        // to a direct control::pause(false).
        let mut hold = AutoPauseHold::default();
        let (token, owns_pause) = hold.on_cancel_requested(true);
        assert!(owns_pause);
        let calls = Cell::new(0);
        let release = offer_release(
            &mut hold,
            Some(token),
            DialogPauseRelease::LeftPaused,
            &calls,
        );
        assert_eq!(
            calls.get(),
            1,
            "host delegates the source decision to core end once"
        );
        assert!(matches!(
            release,
            CancelPauseOutcome::Core(DialogPauseRelease::LeftPaused)
        ));
        assert_eq!(hold.active, None);
        assert!(!hold.owns_pause);
        // If the phone candidate later falls back to false, the core's
        // Releasing watch resumes P=false on its own. The consumed host token
        // needs no action: flag polling sees an already-finalized owner, and
        // the old dialog path can never call end again or interrupt that watch.
        assert!(
            !hold.observe_paused(false),
            "consumed host token has no work on core auto-resume"
        );
        // No second/fallback call exists after the host token is consumed.
        let calls_after = Cell::new(0);
        let again = offer_release(
            &mut hold,
            Some(token),
            DialogPauseRelease::Resumed,
            &calls_after,
        );
        assert_eq!(
            calls_after.get(),
            0,
            "host has no fallback resume after LeftPaused"
        );
        assert!(matches!(again, CancelPauseOutcome::StaleHostToken));
        // A different/old token cannot end this or a newer hold either.
        let other_calls = Cell::new(0);
        let other = offer_release(
            &mut hold,
            Some(token.wrapping_add(1)),
            DialogPauseRelease::Resumed,
            &other_calls,
        );
        assert_eq!(other_calls.get(), 0);
        assert!(matches!(other, CancelPauseOutcome::StaleHostToken));
        // Core can also report Stale when the hold was already cleared
        // manually/by a remote resume/new round; host just maps it, no write.
        let mut core_stale = AutoPauseHold::default();
        let (token, owns_pause) = core_stale.on_cancel_requested(true);
        assert!(owns_pause);
        let stale_calls = Cell::new(0);
        let stale = offer_release(
            &mut core_stale,
            Some(token),
            DialogPauseRelease::Stale,
            &stale_calls,
        );
        assert_eq!(stale_calls.get(), 1);
        assert!(matches!(
            stale,
            CancelPauseOutcome::Core(DialogPauseRelease::Stale)
        ));
        assert_eq!(core_stale.active, None);
        assert!(!core_stale.owns_pause);
    }

    const SEND_QUEUED: &str = "已加入待发送列表（尚未发送）";
    const SEND_TAKEN: &str = "手机已取走待发送列表；发送结果尚未确认";
    const SEND_EXPIRED: &str = "发送草稿已失效（未入队）";
    const SEND_DISMISSED: &str = "已关闭发送选择，未入队也未删除文件";

    #[test]
    fn background_send_status_survives_other_feedback_then_flushes_exactly_once() {
        let mut message = String::new();
        let mut shown: Option<String> = None;
        let mut pending: Option<String> = None;
        assert!(send_message_writable(&message, shown.as_deref()));

        // Direct send feedback is written immediately.
        apply_send_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            SEND_QUEUED.to_owned(),
            true,
        );
        assert_eq!(message, SEND_QUEUED);
        assert_eq!(shown.as_deref(), Some(SEND_QUEUED));
        assert!(pending.is_none());

        // Another main-window feature takes over the message area. The
        // background queue transition must not overwrite it and must not be
        // dropped just because the tick reports it only once.
        message = "端口号不正确".to_owned();
        assert!(!send_message_writable(&message, shown.as_deref()));
        apply_send_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            SEND_TAKEN.to_owned(),
            false,
        );
        assert_eq!(message, "端口号不正确", "other feedback stays visible");
        assert_eq!(
            shown.as_deref(),
            Some(SEND_QUEUED),
            "shown tracks what was actually written, not a deferred notice"
        );
        assert_eq!(pending.as_deref(), Some(SEND_TAKEN));

        // Repeated updates while another prompt still owns the area neither
        // displace that prompt nor consume/repeat the pending notice.
        for _ in 0..3 {
            flush_pending_send_status_line(&mut message, &mut shown, &mut pending);
            assert_eq!(message, "端口号不正确");
            assert_eq!(shown.as_deref(), Some(SEND_QUEUED));
            assert_eq!(pending.as_deref(), Some(SEND_TAKEN));
        }
        message = "接收引擎异常退出，请查看试用日志".to_owned();
        flush_pending_send_status_line(&mut message, &mut shown, &mut pending);
        assert_eq!(message, "接收引擎异常退出，请查看试用日志");
        assert_eq!(pending.as_deref(), Some(SEND_TAKEN));

        // The other feature settles/clears the message. The very next update
        // may now surface the neutral send notice, once only.
        message.clear();
        flush_pending_send_status_line(&mut message, &mut shown, &mut pending);
        assert_eq!(message, SEND_TAKEN);
        assert_eq!(shown.as_deref(), Some(SEND_TAKEN));
        assert!(pending.is_none(), "a shown background notice is consumed");
        for _ in 0..4 {
            flush_pending_send_status_line(&mut message, &mut shown, &mut pending);
            assert_eq!(message, SEND_TAKEN, "never repeated on later ticks");
            assert_eq!(shown.as_deref(), Some(SEND_TAKEN));
            assert!(pending.is_none());
        }
        assert!(SEND_TAKEN.contains("尚未确认"));
        assert!(!SEND_TAKEN.contains("已发送") && !SEND_TAKEN.contains("成功"));
    }

    #[test]
    fn background_send_status_writes_immediately_while_message_is_empty_or_still_send() {
        // Still showing our previous send line: writable, so a background
        // transition replaces only our own line and never leaves pending.
        let mut message = SEND_QUEUED.to_owned();
        let mut shown = Some(SEND_QUEUED.to_owned());
        let mut pending = None;
        assert!(send_message_writable(&message, shown.as_deref()));
        apply_send_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            SEND_EXPIRED.to_owned(),
            false,
        );
        assert_eq!(message, SEND_EXPIRED);
        assert_eq!(shown.as_deref(), Some(SEND_EXPIRED));
        assert!(pending.is_none());
        flush_pending_send_status_line(&mut message, &mut shown, &mut pending);
        assert_eq!(message, SEND_EXPIRED);
        assert!(pending.is_none());

        // A brand-new send host has no shown line yet. While another prompt
        // owns the area even `shown == None` must defer rather than overwrite.
        let mut fresh_message = "其他功能提示".to_owned();
        let mut fresh_shown: Option<String> = None;
        let mut fresh_pending: Option<String> = None;
        assert!(!send_message_writable(
            &fresh_message,
            fresh_shown.as_deref()
        ));
        apply_send_status_line(
            &mut fresh_message,
            &mut fresh_shown,
            &mut fresh_pending,
            SEND_TAKEN.to_owned(),
            false,
        );
        assert_eq!(fresh_message, "其他功能提示");
        assert!(fresh_shown.is_none());
        assert_eq!(fresh_pending.as_deref(), Some(SEND_TAKEN));
        fresh_message.clear();
        flush_pending_send_status_line(&mut fresh_message, &mut fresh_shown, &mut fresh_pending);
        assert_eq!(fresh_message, SEND_TAKEN);
        assert_eq!(fresh_shown.as_deref(), Some(SEND_TAKEN));
        assert!(fresh_pending.is_none());
    }

    #[test]
    fn force_send_status_overrides_other_feedback_and_clears_pending_for_good() {
        let mut message = "端口号不正确".to_owned();
        let mut shown = Some(SEND_QUEUED.to_owned());
        let mut pending = None;

        // Background Taken is deferred behind another feature's warning.
        apply_send_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            SEND_TAKEN.to_owned(),
            false,
        );
        assert_eq!(message, "端口号不正确");
        assert_eq!(pending.as_deref(), Some(SEND_TAKEN));

        // A direct send event (force) always wins and discards the older
        // pending background line; that old notice must never come back.
        apply_send_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            SEND_DISMISSED.to_owned(),
            true,
        );
        assert_eq!(message, SEND_DISMISSED);
        assert_eq!(shown.as_deref(), Some(SEND_DISMISSED));
        assert!(pending.is_none());
        for _ in 0..3 {
            flush_pending_send_status_line(&mut message, &mut shown, &mut pending);
            assert_eq!(message, SEND_DISMISSED);
            assert_eq!(shown.as_deref(), Some(SEND_DISMISSED));
            assert!(pending.is_none());
        }

        // A later force switch also clears any background notice collected
        // behind the previous direct line; clearing the area cannot replay it.
        message = "六位码窗口不可用，已撤回本轮配对".to_owned();
        apply_send_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            SEND_TAKEN.to_owned(),
            false,
        );
        assert_eq!(pending.as_deref(), Some(SEND_TAKEN));
        apply_send_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            SEND_EXPIRED.to_owned(),
            true,
        );
        assert_eq!(message, SEND_EXPIRED);
        assert_eq!(shown.as_deref(), Some(SEND_EXPIRED));
        assert!(pending.is_none());
        message.clear();
        flush_pending_send_status_line(&mut message, &mut shown, &mut pending);
        assert!(message.is_empty(), "old pending Taken must not reappear");
        assert_eq!(shown.as_deref(), Some(SEND_EXPIRED));
        assert!(pending.is_none());
    }

    #[test]
    fn newer_background_send_status_supersedes_pending_without_old_replay_or_spam() {
        let mut message = "其他功能提示".to_owned();
        let mut shown = Some(SEND_QUEUED.to_owned());
        let mut pending = None;

        apply_send_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            SEND_TAKEN.to_owned(),
            false,
        );
        assert_eq!(pending.as_deref(), Some(SEND_TAKEN));
        // A newer background state arriving while still blocked supersedes
        // the older pending one instead of queuing unbounded notices.
        apply_send_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            SEND_EXPIRED.to_owned(),
            false,
        );
        assert_eq!(message, "其他功能提示");
        assert_eq!(shown.as_deref(), Some(SEND_QUEUED));
        assert_eq!(pending.as_deref(), Some(SEND_EXPIRED));
        flush_pending_send_status_line(&mut message, &mut shown, &mut pending);
        assert_eq!(message, "其他功能提示");
        assert_eq!(pending.as_deref(), Some(SEND_EXPIRED));

        message.clear();
        flush_pending_send_status_line(&mut message, &mut shown, &mut pending);
        assert_eq!(message, SEND_EXPIRED);
        assert_eq!(shown.as_deref(), Some(SEND_EXPIRED));
        assert!(pending.is_none());
        for _ in 0..3 {
            flush_pending_send_status_line(&mut message, &mut shown, &mut pending);
            assert_eq!(message, SEND_EXPIRED);
            assert_eq!(shown.as_deref(), Some(SEND_EXPIRED));
            assert!(pending.is_none());
        }

        // If the area becomes writable and a newer background status arrives
        // before the next flush, the newer one is written now and the older
        // pending line is cleared rather than replayed afterwards.
        message = "另一个其他提示".to_owned();
        apply_send_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            SEND_TAKEN.to_owned(),
            false,
        );
        assert_eq!(pending.as_deref(), Some(SEND_TAKEN));
        message.clear();
        apply_send_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            SEND_EXPIRED.to_owned(),
            false,
        );
        assert_eq!(message, SEND_EXPIRED);
        assert_eq!(shown.as_deref(), Some(SEND_EXPIRED));
        assert!(pending.is_none());
        flush_pending_send_status_line(&mut message, &mut shown, &mut pending);
        assert_eq!(
            message, SEND_EXPIRED,
            "old pending Taken never overwrites newer state"
        );
        assert_eq!(shown.as_deref(), Some(SEND_EXPIRED));
    }

    const AUTHORITY_A: &str = "投影提供的权威通知A";
    const AUTHORITY_B: &str = "投影提供的权威通知B";

    #[test]
    fn authoritative_send_result_ignores_stale_queue_hints_without_deferring_them() {
        let mut message = String::new();
        let mut shown: Option<String> = None;
        let mut pending: Option<String> = None;
        let mut authority: Option<String> = None;

        // Ordinary user-driven queue line before any real result arrives.
        apply_send_status_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            SEND_QUEUED.to_owned(),
            true,
        );
        assert_eq!(message, SEND_QUEUED);
        assert!(authority.is_none());

        // A real projected terminal notice is pinned as direct feedback.
        apply_send_authority_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            AUTHORITY_A.to_owned(),
        );
        assert_eq!(message, AUTHORITY_A);
        assert_eq!(shown.as_deref(), Some(AUTHORITY_A));
        assert_eq!(authority.as_deref(), Some(AUTHORITY_A));
        assert!(pending.is_none());
        assert!(send_authority_visible(&message, authority.as_deref()));

        // Queue-only Taken arriving after the real terminal result is stale:
        // it neither replaces the authority nor gets stored for replay later.
        for _ in 0..3 {
            apply_send_status_with_authority(
                &mut message,
                &mut shown,
                &mut pending,
                &mut authority,
                SEND_TAKEN.to_owned(),
                false,
            );
            assert_eq!(
                message, AUTHORITY_A,
                "background Taken cannot replace result"
            );
            assert_eq!(shown.as_deref(), Some(AUTHORITY_A));
            assert_eq!(authority.as_deref(), Some(AUTHORITY_A));
            assert!(
                pending.is_none(),
                "stale queue hint is ignored, not deferred for replay"
            );
            flush_pending_send_status_line_with_authority(
                &mut message,
                &mut shown,
                &mut pending,
                authority.as_deref(),
            );
            assert_eq!(message, AUTHORITY_A, "flush never overwrites pinned result");
            assert_eq!(shown.as_deref(), Some(AUTHORITY_A));
            assert_eq!(authority.as_deref(), Some(AUTHORITY_A));
            assert!(pending.is_none());
        }

        // A later queue-only Expired is superseded by the same authority too:
        // ignored rather than replacing or being kept behind the result.
        apply_send_status_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            SEND_EXPIRED.to_owned(),
            false,
        );
        assert_eq!(message, AUTHORITY_A);
        assert_eq!(shown.as_deref(), Some(AUTHORITY_A));
        assert_eq!(authority.as_deref(), Some(AUTHORITY_A));
        assert!(pending.is_none(), "Expired also ignored, not pending");
        flush_pending_send_status_line_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            authority.as_deref(),
        );
        assert_eq!(message, AUTHORITY_A);
        assert!(pending.is_none());

        // A newer authoritative result overrides the old one and becomes the
        // newly pinned result; no old queue line exists to come back.
        apply_send_authority_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            AUTHORITY_B.to_owned(),
        );
        assert_eq!(message, AUTHORITY_B);
        assert_eq!(shown.as_deref(), Some(AUTHORITY_B));
        assert_eq!(authority.as_deref(), Some(AUTHORITY_B));
        assert!(
            pending.is_none(),
            "no stale queue line exists behind the new authority"
        );
        for _ in 0..3 {
            flush_pending_send_status_line_with_authority(
                &mut message,
                &mut shown,
                &mut pending,
                authority.as_deref(),
            );
            assert_eq!(
                message, AUTHORITY_B,
                "old notices never return over newer authority"
            );
            assert_eq!(shown.as_deref(), Some(AUTHORITY_B));
            assert!(pending.is_none());
        }
        assert!(!message.contains("已发送"));
    }

    #[test]
    fn direct_user_feedback_replaces_authority_and_ordinary_background_resumes() {
        let mut message = String::new();
        let mut shown: Option<String> = None;
        let mut pending: Option<String> = None;
        let mut authority: Option<String> = None;
        apply_send_authority_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            AUTHORITY_A.to_owned(),
        );
        apply_send_status_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            SEND_TAKEN.to_owned(),
            false,
        );
        assert_eq!(message, AUTHORITY_A);
        assert!(
            pending.is_none(),
            "queue hint behind a visible authority is ignored, not deferred"
        );

        // Direct send feedback from the user's own action is force=true. It
        // may replace the authoritative line; no old authority or stale queue
        // hint returns later.
        apply_send_status_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            SEND_QUEUED.to_owned(),
            true,
        );
        assert_eq!(message, SEND_QUEUED);
        assert_eq!(shown.as_deref(), Some(SEND_QUEUED));
        assert!(pending.is_none());
        assert!(authority.is_none());
        flush_pending_send_status_line_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            authority.as_deref(),
        );
        assert_eq!(message, SEND_QUEUED, "old authority/pending never replay");

        // With no new authority pinned, ordinary background updates work
        // exactly as before on the host's own line.
        apply_send_status_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            SEND_TAKEN.to_owned(),
            false,
        );
        assert_eq!(message, SEND_TAKEN);
        assert_eq!(shown.as_deref(), Some(SEND_TAKEN));
        assert!(pending.is_none());

        // A direct non-send feature writing message itself may replace the
        // visible authority. Background send text then defers behind that
        // user-facing prompt and becomes showable only once it clears.
        apply_send_authority_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            AUTHORITY_A.to_owned(),
        );
        message = "端口号不正确".to_owned();
        assert!(!send_authority_visible(&message, authority.as_deref()));
        apply_send_status_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            SEND_EXPIRED.to_owned(),
            false,
        );
        assert_eq!(message, "端口号不正确");
        assert_eq!(pending.as_deref(), Some(SEND_EXPIRED));
        assert_eq!(shown.as_deref(), Some(AUTHORITY_A));
        flush_pending_send_status_line_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            authority.as_deref(),
        );
        assert_eq!(message, "端口号不正确");
        assert_eq!(pending.as_deref(), Some(SEND_EXPIRED));
        message.clear();
        flush_pending_send_status_line_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            authority.as_deref(),
        );
        assert_eq!(message, SEND_EXPIRED);
        assert_eq!(shown.as_deref(), Some(SEND_EXPIRED));
        assert!(pending.is_none());
        for _ in 0..3 {
            flush_pending_send_status_line_with_authority(
                &mut message,
                &mut shown,
                &mut pending,
                authority.as_deref(),
            );
            assert_eq!(message, SEND_EXPIRED, "flushed notice is shown once");
            assert!(pending.is_none());
        }
    }

    #[test]
    fn critical_background_notices_override_authority_and_never_replay_stale_queue_hints() {
        const CRITICAL_NOTICES: [&str; 5] = [
            "接收引擎异常退出，请查看试用日志",
            "检测到 Slint 接收器已启动，正在停止试用接收",
            "扫码窗口不可用，已撤回本轮邀请",
            "六位码窗口不可用，已撤回本轮配对",
            "试用托盘不可用；关闭主窗将退出",
        ];
        for critical in CRITICAL_NOTICES {
            let mut message = String::new();
            let mut shown: Option<String> = None;
            let mut pending: Option<String> = None;
            let mut authority: Option<String> = None;
            apply_send_status_with_authority(
                &mut message,
                &mut shown,
                &mut pending,
                &mut authority,
                SEND_QUEUED.to_owned(),
                true,
            );
            apply_send_authority_status_line(
                &mut message,
                &mut shown,
                &mut pending,
                &mut authority,
                AUTHORITY_A.to_owned(),
            );
            // Queue-only transitions arriving after the real result are stale
            // and must be ignored, never parked for replay behind a later hint.
            apply_send_status_with_authority(
                &mut message,
                &mut shown,
                &mut pending,
                &mut authority,
                SEND_TAKEN.to_owned(),
                false,
            );
            apply_send_status_with_authority(
                &mut message,
                &mut shown,
                &mut pending,
                &mut authority,
                SEND_EXPIRED.to_owned(),
                false,
            );
            assert_eq!(message, AUTHORITY_A);
            assert!(pending.is_none(), "stale queue hints are not deferred");

            // A critical notice from another feature always writes, even over
            // the displayed authoritative send result. It is never swallowed.
            apply_critical_background_notice_line(
                &mut message,
                &mut authority,
                critical.to_owned(),
            );
            assert_eq!(
                message, critical,
                "critical background notice must be visible"
            );
            assert!(authority.is_none(), "superseded authority pin is cleared");
            assert!(!send_authority_visible(&message, authority.as_deref()));
            assert_eq!(
                shown.as_deref(),
                Some(AUTHORITY_A),
                "shown still records the last send-written line only"
            );
            assert!(
                pending.is_none(),
                "Taken/Expired superseded by authority are never replayed over the critical notice"
            );
            for _ in 0..3 {
                flush_pending_send_status_line_with_authority(
                    &mut message,
                    &mut shown,
                    &mut pending,
                    authority.as_deref(),
                );
                assert_eq!(message, critical);
                assert!(pending.is_none());
                assert!(authority.is_none());
            }
        }

        // Once a critical notice has naturally superseded the authority, a
        // fresh queue hint again follows ordinary task-31 durability: it stays
        // pending behind the visible critical prompt and can never overwrite it.
        const ENGINE_CRASH: &str = "接收引擎异常退出，请查看试用日志";
        const TRAY_LOST: &str = "试用托盘不可用；关闭主窗将退出";
        let mut message = String::new();
        let mut shown: Option<String> = None;
        let mut pending: Option<String> = None;
        let mut authority: Option<String> = None;
        apply_send_status_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            SEND_QUEUED.to_owned(),
            true,
        );
        apply_send_authority_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            AUTHORITY_A.to_owned(),
        );
        apply_send_status_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            SEND_TAKEN.to_owned(),
            false,
        );
        apply_critical_background_notice_line(
            &mut message,
            &mut authority,
            ENGINE_CRASH.to_owned(),
        );
        assert_eq!(message, ENGINE_CRASH);
        assert!(pending.is_none());

        // This Taken arrives only after the authority was superseded, so it is
        // a fresh ordinary background hint behind another feature's prompt.
        apply_send_status_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            SEND_TAKEN.to_owned(),
            false,
        );
        assert_eq!(
            message, ENGINE_CRASH,
            "fresh queue hint cannot hide engine failure"
        );
        assert_eq!(pending.as_deref(), Some(SEND_TAKEN));
        flush_pending_send_status_line_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            authority.as_deref(),
        );
        assert_eq!(message, ENGINE_CRASH);
        assert_eq!(pending.as_deref(), Some(SEND_TAKEN));

        // Another critical notice also writes unconditionally over the first.
        apply_critical_background_notice_line(&mut message, &mut authority, TRAY_LOST.to_owned());
        assert_eq!(message, TRAY_LOST);
        assert!(authority.is_none());
        assert_eq!(
            pending.as_deref(),
            Some(SEND_TAKEN),
            "deferred queue line is untouched"
        );
        flush_pending_send_status_line_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            authority.as_deref(),
        );
        assert_eq!(message, TRAY_LOST);
        assert_eq!(pending.as_deref(), Some(SEND_TAKEN));

        // Only after every other prompt is cleared may the fresh deferred
        // queue hint surface, once; the superseded earlier hints never do.
        message.clear();
        flush_pending_send_status_line_with_authority(
            &mut message,
            &mut shown,
            &mut pending,
            authority.as_deref(),
        );
        assert_eq!(message, SEND_TAKEN);
        assert_eq!(shown.as_deref(), Some(SEND_TAKEN));
        assert!(pending.is_none());
        for _ in 0..3 {
            flush_pending_send_status_line_with_authority(
                &mut message,
                &mut shown,
                &mut pending,
                authority.as_deref(),
            );
            assert_eq!(message, SEND_TAKEN);
            assert!(pending.is_none());
        }
    }

    #[test]
    fn deferred_critical_before_authority_settles_visible_and_queue_hints_cannot_replace_it() {
        let mut message = String::new();
        let mut shown: Option<String> = None;
        let mut pending: Option<String> = None;
        let mut authority: Option<String> = None;
        let mut deferred = DeferredBackgroundNotices::default();
        const ENGINE_CRASH: &str = "接收引擎异常退出，请查看试用日志";

        // A poll discovers the critical prompt first, but holds it instead of
        // writing while the send authority outbox is still being consumed.
        deferred.defer(ENGINE_CRASH);
        assert!(
            message.is_empty(),
            "deferred notice must not write prematurely"
        );

        // In the same poll a real authoritative send notice arrives and is
        // shown (force + pin).
        apply_send_authority_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            AUTHORITY_A.to_owned(),
        );
        assert_eq!(message, AUTHORITY_A);
        assert_eq!(authority.as_deref(), Some(AUTHORITY_A));
        assert!(pending.is_none());

        // Settling the poll after authority consumption commits the critical
        // prompt as the final visible message and clears the authority pin.
        deferred.commit(&mut message, &mut authority);
        assert_eq!(
            message, ENGINE_CRASH,
            "critical notice must win the same poll"
        );
        assert!(authority.is_none(), "superseded authority pin is cleared");
        assert!(!send_authority_visible(&message, authority.as_deref()));
        assert_eq!(shown.as_deref(), Some(AUTHORITY_A));
        assert!(pending.is_none());

        // A later send_host.tick background Taken/Expired and update flush are
        // ordinary queue hints now (authority visible is gone). They may defer
        // behind the critical prompt but can never replace it.
        for stale in [SEND_TAKEN, SEND_EXPIRED, SEND_TAKEN] {
            apply_send_status_with_authority(
                &mut message,
                &mut shown,
                &mut pending,
                &mut authority,
                stale.to_owned(),
                false,
            );
            assert_eq!(
                message, ENGINE_CRASH,
                "queue hint must not hide engine crash"
            );
            flush_pending_send_status_line_with_authority(
                &mut message,
                &mut shown,
                &mut pending,
                authority.as_deref(),
            );
            assert_eq!(message, ENGINE_CRASH);
            assert!(authority.is_none());
            assert!(
                pending.is_some(),
                "fresh queue hint may defer but never overwrites"
            );
        }
    }

    #[test]
    fn same_poll_legacy_and_panic_critical_notices_merge_in_arrival_order_over_authority() {
        const LEGACY_TAKEOVER: &str = "检测到 Slint 接收器已启动，正在停止试用接收";
        const ENGINE_CRASH: &str = "接收引擎异常退出，请查看试用日志";
        let mut message = String::new();
        let mut shown: Option<String> = None;
        let mut pending: Option<String> = None;
        let mut authority: Option<String> = None;
        let mut deferred = DeferredBackgroundNotices::default();

        // Same poll real order: legacy takeover detected before poll events,
        // then the engine panic event. Both are only collected so far.
        deferred.defer(LEGACY_TAKEOVER);
        deferred.defer(ENGINE_CRASH);
        deferred.defer("");
        assert!(message.is_empty());

        // Authority for this poll arrives after both: it is shown first during
        // consume_send_authority_notices, before deferred criticals settle.
        apply_send_authority_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            AUTHORITY_A.to_owned(),
        );
        assert_eq!(message, AUTHORITY_A);
        assert_eq!(authority.as_deref(), Some(AUTHORITY_A));

        deferred.commit(&mut message, &mut authority);
        let expected = format!("{LEGACY_TAKEOVER}；{ENGINE_CRASH}");
        assert_eq!(
            message, expected,
            "both critical facts survive in real order"
        );
        let legacy_at = message.find(LEGACY_TAKEOVER).expect("legacy fact present");
        let panic_at = message.find(ENGINE_CRASH).expect("panic fact present");
        assert!(legacy_at < panic_at);
        assert!(authority.is_none());
        assert!(!message.contains("发送完成"));

        // Committing is one-shot: a later new authority is not overwritten by
        // an already-settled earlier critical prompt.
        apply_send_authority_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            AUTHORITY_B.to_owned(),
        );
        deferred.commit(&mut message, &mut authority);
        assert_eq!(
            message, AUTHORITY_B,
            "settled critical notices do not replay"
        );
        assert_eq!(authority.as_deref(), Some(AUTHORITY_B));
    }

    #[test]
    fn authority_first_then_later_critical_wins_and_empty_deferral_keeps_authority() {
        const TRAY_LOST: &str = "试用托盘不可用；关闭主窗将退出";
        let mut message = String::new();
        let mut shown: Option<String> = None;
        let mut pending: Option<String> = None;
        let mut authority: Option<String> = None;

        // Authority arrives first and is displayed/pinned.
        apply_send_authority_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            AUTHORITY_A.to_owned(),
        );
        assert_eq!(message, AUTHORITY_A);
        assert_eq!(authority.as_deref(), Some(AUTHORITY_A));
        assert!(send_authority_visible(&message, authority.as_deref()));

        // A later critical prompt (tray.notice is submitted only after
        // poll_engine returns) is still committed over the authority.
        let mut later_critical = DeferredBackgroundNotices::default();
        later_critical.defer(TRAY_LOST);
        later_critical.commit(&mut message, &mut authority);
        assert_eq!(message, TRAY_LOST, "later critical notice still wins");
        assert!(authority.is_none());
        assert_eq!(shown.as_deref(), Some(AUTHORITY_A));
        assert!(pending.is_none());

        // No critical notice in a poll/update: empty (or empty-text) deferral
        // leaves a normally arrived real authority displayed and pinned.
        let mut clean_message = String::new();
        let mut clean_shown: Option<String> = None;
        let mut clean_pending: Option<String> = None;
        let mut clean_authority: Option<String> = None;
        let mut empty_deferred = DeferredBackgroundNotices::default();
        empty_deferred.defer("");
        apply_send_authority_status_line(
            &mut clean_message,
            &mut clean_shown,
            &mut clean_pending,
            &mut clean_authority,
            AUTHORITY_B.to_owned(),
        );
        empty_deferred.commit(&mut clean_message, &mut clean_authority);
        assert_eq!(
            clean_message, AUTHORITY_B,
            "no critical => authority normally shown"
        );
        assert_eq!(clean_authority.as_deref(), Some(AUTHORITY_B));
        assert!(send_authority_visible(
            &clean_message,
            clean_authority.as_deref()
        ));
        assert_eq!(clean_shown.as_deref(), Some(AUTHORITY_B));
        assert!(clean_pending.is_none());
    }

    fn real_send_notice(
        generation: u64,
        device: &str,
        operation: u64,
        state: SendReceiptState,
    ) -> SendNotice {
        let receipt = ProjectedSendReceipt {
            generation,
            device: device.to_owned(),
            operation,
            state,
        };
        send_notice(&receipt).expect("real terminal/uncertain projection yields a notice")
    }

    fn all_terminal_states() -> [SendReceiptState; 10] {
        [
            SendReceiptState::Finished(Outcome::Verified),
            SendReceiptState::Finished(Outcome::PeerRejected),
            SendReceiptState::Finished(Outcome::VerificationFailed),
            SendReceiptState::Finished(Outcome::LocalFailure),
            SendReceiptState::Finished(Outcome::Interrupted),
            SendReceiptState::Finished(Outcome::Unconfirmed),
            SendReceiptState::Uncertain(SendUncertainReason::StreamLoss),
            SendReceiptState::Uncertain(SendUncertainReason::StreamIntegrity),
            SendReceiptState::Uncertain(SendUncertainReason::GenerationEnded),
            SendReceiptState::Uncertain(SendUncertainReason::CapacityExceeded),
        ]
    }

    fn assert_no_positive_send_wording(text: &str) {
        for forbidden in ["发送完成", "已完成", "成功", "已发送", "发送成功"] {
            assert!(
                !text.contains(forbidden),
                "unexpected positive wording {forbidden}: {text}"
            );
        }
    }

    #[test]
    fn send_authority_digest_empty_and_each_single_real_notice_is_exact() {
        let empty: [SendNotice; 0] = [];
        assert_eq!(format_send_authority_digest(&empty), "");

        let mut verified_tones = 0usize;
        for (index, state) in all_terminal_states().into_iter().enumerate() {
            let generation = 40 + index as u64;
            let device = format!("adb:真实设备-{index}/session-0001");
            let notice = real_send_notice(generation, &device, index as u64 + 1, state);
            // Exactly one notice is copied verbatim: no header, count or wrapper.
            assert_eq!(
                format_send_authority_digest(std::slice::from_ref(&notice)),
                notice.text
            );
            assert_eq!(notice.generation, generation);
            assert_eq!(notice.operation, index as u64 + 1);
            assert_eq!(notice.device, device);
            match notice.tone {
                SendNoticeTone::Verified => {
                    verified_tones += 1;
                    assert_eq!(state, SendReceiptState::Finished(Outcome::Verified));
                    assert_eq!(send_notice_tone_label(&notice.tone), "verified");
                    assert_eq!(notice.text, "发送完成 · 手机已确认校验一致");
                    assert!(notice.text.contains("发送完成"));
                    assert!(notice.text.contains("手机已确认校验一致"));
                }
                SendNoticeTone::Failure => {
                    assert_eq!(send_notice_tone_label(&notice.tone), "failure");
                    assert!(matches!(
                        state,
                        SendReceiptState::Finished(
                            Outcome::PeerRejected
                                | Outcome::VerificationFailed
                                | Outcome::LocalFailure
                        )
                    ));
                    assert_no_positive_send_wording(notice.text);
                }
                SendNoticeTone::Neutral => {
                    assert_eq!(send_notice_tone_label(&notice.tone), "neutral");
                    assert!(matches!(
                        state,
                        SendReceiptState::Finished(Outcome::Interrupted | Outcome::Unconfirmed)
                            | SendReceiptState::Uncertain(_)
                    ));
                    assert_no_positive_send_wording(notice.text);
                }
            }
        }
        assert_eq!(
            verified_tones, 1,
            "only the real projected Finished(Verified) notice is positive"
        );
        assert_eq!(send_notice_tone_label(&SendNoticeTone::Neutral), "neutral");
    }

    #[test]
    fn digest_same_batch_verified_and_failure_keeps_both_with_failure_first() {
        let verified = real_send_notice(
            70,
            "adb:device-A",
            2,
            SendReceiptState::Finished(Outcome::Verified),
        );
        let failure = real_send_notice(
            70,
            "adb:device-A",
            1,
            SendReceiptState::Finished(Outcome::LocalFailure),
        );
        let verified_text = verified.text;
        let failure_text = failure.text;
        assert!(verified_text.contains("发送完成"));
        assert!(!failure_text.contains("发送完成"));

        // Verified is passed first; the digest must still put the failure first
        // and keep the real success phrase visible beside it.
        let digest = format_send_authority_digest(&[verified, failure]);
        assert_eq!(
            digest,
            format!("发送结果（2 条）：{failure_text} ×1；{verified_text} ×1")
        );
        let failure_at = digest.find(failure_text).expect("failure phrase present");
        let verified_at = digest.find(verified_text).expect("verified phrase present");
        assert!(
            failure_at < verified_at,
            "failure wording must precede verified wording"
        );
        assert!(digest.contains("发送失败") && digest.contains("发送完成"));
        assert_eq!(digest.matches("发送完成").count(), 1);
        assert!(
            !digest.contains("adb:device-A"),
            "identity is not message text"
        );
    }

    #[test]
    fn digest_groups_all_severities_with_counts_and_ignores_identity_or_raw_error() {
        let peer = real_send_notice(
            71,
            "C:/private/secret-device-A",
            1,
            SendReceiptState::Finished(Outcome::PeerRejected),
        );
        let verification_failed = real_send_notice(
            71,
            "C:/private/secret-device-B",
            2,
            SendReceiptState::Finished(Outcome::VerificationFailed),
        );
        let local_failure = real_send_notice(
            71,
            "raw-error-secret-device-C",
            3,
            SendReceiptState::Finished(Outcome::LocalFailure),
        );
        let interrupted = real_send_notice(
            71,
            "C:/private/secret-device-D",
            4,
            SendReceiptState::Finished(Outcome::Interrupted),
        );
        let unconfirmed = real_send_notice(
            71,
            "raw-error-secret-device-E",
            5,
            SendReceiptState::Finished(Outcome::Unconfirmed),
        );
        let loss = real_send_notice(
            71,
            "C:/private/secret-device-F",
            6,
            SendReceiptState::Uncertain(SendUncertainReason::StreamLoss),
        );
        let verified = real_send_notice(
            71,
            "C:/private/secret-photo.jpg",
            7,
            SendReceiptState::Finished(Outcome::Verified),
        );
        let peer_text = peer.text;
        let verification_failed_text = verification_failed.text;
        let local_failure_text = local_failure.text;
        let interrupted_text = interrupted.text;
        let unconfirmed_text = unconfirmed.text;
        let loss_text = loss.text;
        let verified_text = verified.text;

        // Deliberately mixed order: verified first, failures/neutrals shuffled.
        let notices = vec![
            verified.clone(),
            interrupted.clone(),
            peer.clone(),
            local_failure.clone(),
            verified,
            verification_failed,
            unconfirmed,
            peer,
            loss.clone(),
            local_failure.clone(),
            interrupted,
            local_failure,
            loss,
        ];
        let digest = format_send_authority_digest(&notices);
        assert!(digest.starts_with("发送结果（13 条）："));
        assert_eq!(digest.matches(" ×").count(), 7, "seven distinct phrases");

        let failures = [
            (peer_text, 2usize),
            (verification_failed_text, 1),
            (local_failure_text, 3),
        ];
        let neutrals = [
            (interrupted_text, 2usize),
            (unconfirmed_text, 1),
            (loss_text, 2),
        ];
        let mut failure_positions = Vec::new();
        for (text, count) in failures {
            let phrase = format!("{text} ×{count}");
            let at = digest
                .find(&phrase)
                .unwrap_or_else(|| panic!("missing {phrase}"));
            failure_positions.push(at);
        }
        let mut neutral_positions = Vec::new();
        for (text, count) in neutrals {
            let phrase = format!("{text} ×{count}");
            let at = digest
                .find(&phrase)
                .unwrap_or_else(|| panic!("missing {phrase}"));
            neutral_positions.push(at);
        }
        let verified_phrase = format!("{verified_text} ×2");
        let verified_at = digest
            .find(&verified_phrase)
            .expect("verified group present");
        assert!(
            failure_positions
                .iter()
                .all(|failure| neutral_positions.iter().all(|neutral| failure < neutral)),
            "all failure wording precedes every neutral wording"
        );
        assert!(
            neutral_positions
                .iter()
                .all(|neutral| *neutral < verified_at),
            "verified wording is last, never masking failures or neutral uncertainty"
        );
        assert_eq!(digest.matches(verified_text).count(), 1);
        assert_eq!(
            digest.matches("发送完成").count(),
            1,
            "×2 count, one phrase"
        );
        assert!(digest.ends_with(&verified_phrase));
        for sensitive in ["private", "secret", "raw-error", ".jpg"] {
            assert!(
                !digest.contains(sensitive),
                "digest must not include device/identity/raw error text: {sensitive}"
            );
        }
        // Everything before the final Verified group (header + failures +
        // neutral uncertainty + separators/counts) is free of success wording.
        assert_no_positive_send_wording(&digest[..verified_at]);
    }

    #[test]
    fn digest_merges_repeated_identical_success_into_one_counted_phrase() {
        let verified = real_send_notice(
            72,
            "adb:device-success",
            9,
            SendReceiptState::Finished(Outcome::Verified),
        );
        let text = verified.text;
        let digest = format_send_authority_digest(&[verified.clone(), verified.clone(), verified]);
        assert_eq!(digest, format!("发送结果（3 条）：{text} ×3"));
        assert_eq!(
            digest.matches(text).count(),
            1,
            "one grouped phrase, not three"
        );
        assert_eq!(digest.matches("×3").count(), 1);
        assert_eq!(digest.matches("发送完成").count(), 1);
        assert!(!digest.contains("成功"));
    }

    #[test]
    fn digest_lists_all_ten_real_phrases_and_bounds_synthetic_overflow_neutrally() {
        let real: Vec<SendNotice> = all_terminal_states()
            .into_iter()
            .enumerate()
            .map(|(index, state)| {
                real_send_notice(73, &format!("adb:all-ten-{index}"), index as u64 + 1, state)
            })
            .collect();
        assert_eq!(MAX_SEND_DIGEST_GROUPS, 10);
        let digest = format_send_authority_digest(&real);
        assert!(digest.starts_with("发送结果（10 条）："));
        assert_eq!(digest.matches(" ×1").count(), 10);
        assert!(!digest.contains("未展开"));
        for notice in &real {
            assert_eq!(
                digest.matches(notice.text).count(),
                1,
                "each real distinct phrase appears exactly once: {}",
                notice.text
            );
        }
        assert_no_positive_send_wording(&digest[..digest.find("发送失败").unwrap()]);

        // The real projection has only ten static phrases. Defensive bound for
        // synthetic overflow: at most ten distinct texts are spelled out and
        // the remainder is only a neutral count note, never success wording.
        const SYNTHETIC: [&str; 12] = [
            "合成未确认甲",
            "合成未确认乙",
            "合成未确认丙",
            "合成未确认丁",
            "合成未确认戊",
            "合成未确认己",
            "合成未确认庚",
            "合成未确认辛",
            "合成未确认壬",
            "合成未确认癸",
            "合成未确认子",
            "合成未确认丑",
        ];
        let synthetic: Vec<SendNotice> = SYNTHETIC
            .iter()
            .enumerate()
            .map(|(index, text)| SendNotice {
                generation: 99,
                operation: index as u64 + 1,
                device: "raw-error-secret-device".to_owned(),
                tone: SendNoticeTone::Neutral,
                text: *text,
            })
            .collect();
        let bounded = format_send_authority_digest(&synthetic);
        assert!(bounded.starts_with("发送结果（12 条）："));
        assert_eq!(bounded.matches(" ×1").count(), MAX_SEND_DIGEST_GROUPS);
        let spelled_out = SYNTHETIC
            .iter()
            .filter(|text| bounded.contains(**text))
            .count();
        assert_eq!(spelled_out, MAX_SEND_DIGEST_GROUPS);
        assert!(bounded.contains("另有2种结果共2条未展开"));
        assert!(!bounded.contains("raw-error-secret-device"));
        assert!(!bounded.contains("发送完成") && !bounded.contains("成功"));
        assert!(!bounded.contains("已发送"));
    }

    #[test]
    fn dropped_notice_fallback_is_fixed_neutral_and_never_claims_success() {
        assert_eq!(
            SEND_NOTICE_DROPPED_TEXT,
            "部分发送结果通知未能显示，请查看试用日志"
        );
        assert!(!SEND_NOTICE_DROPPED_TEXT.contains("完成"));
        assert!(!SEND_NOTICE_DROPPED_TEXT.contains("成功"));
        assert!(!SEND_NOTICE_DROPPED_TEXT.contains("已发送"));
    }

    #[test]
    fn verified_success_is_terminal_only_while_failure_and_neutral_stay_in_main_window() {
        let notices: Vec<SendNotice> = all_terminal_states()
            .into_iter()
            .enumerate()
            .map(|(index, state)| {
                real_send_notice(
                    81,
                    &format!("adb:route-route-device-{index}/secret-serial"),
                    index as u64 + 1,
                    state,
                )
            })
            .collect();
        // Mixed real batch: Verified success is omitted, the real failure is
        // still written verbatim to the main window (not grouped with noise).
        let verified = notices
            .iter()
            .find(|notice| notice.tone == SendNoticeTone::Verified)
            .expect("the real projection has one Verified outcome");
        let failure = notices
            .iter()
            .find(|notice| notice.tone == SendNoticeTone::Failure)
            .expect("the real projection has Failure outcomes");
        let neutral = notices
            .iter()
            .find(|notice| notice.tone == SendNoticeTone::Neutral)
            .expect("the real projection has Neutral outcomes");
        assert_eq!(
            format_send_main_window_text(&[verified.clone()], 0),
            "",
            "Verified-only success must not pop in the main window"
        );
        assert_eq!(
            format_send_main_window_text(&[failure.clone(), verified.clone()], 0),
            failure.text,
            "a real failure remains in the main window verbatim"
        );
        assert_eq!(
            format_send_main_window_text(&[neutral.clone(), verified.clone()], 0),
            neutral.text,
            "a Neutral unconfirmed/attention notice remains in the main window"
        );
        assert_eq!(
            format_send_main_window_text(std::slice::from_ref(verified), 2),
            SEND_NOTICE_DROPPED_TEXT,
            "really dropped notices still surface the neutral fallback"
        );
        assert_eq!(
            format_send_main_window_text(&[failure.clone(), verified.clone()], 1),
            format!("{}；{}", failure.text, SEND_NOTICE_DROPPED_TEXT),
            "a failure and a real drop warning both survive"
        );
        assert_eq!(format_send_main_window_text(&[], 0), "");

        // Every real state streamed individually into the Terminal model:
        // verbatim text, true tone color mapping, opaque device key omitted.
        let mut terminal = TerminalModel::new();
        let mut verified_entries = 0usize;
        for (index, notice) in notices.iter().enumerate() {
            let expected_level = match notice.tone {
                SendNoticeTone::Verified => TerminalLevel::Success,
                SendNoticeTone::Failure => TerminalLevel::Error,
                SendNoticeTone::Neutral => TerminalLevel::Warn,
            };
            assert_eq!(send_notice_terminal_level(&notice.tone), expected_level);
            let seq = terminal.push_at(
                format!("20:00:{:02}.000", index),
                send_notice_terminal_level(&notice.tone),
                notice.text,
            );
            let entry = terminal
                .entries()
                .find(|entry| entry.seq == seq)
                .expect("terminal entry is present");
            assert_eq!(entry.text, notice.text, "notice text stays verbatim");
            assert_eq!(entry.level, expected_level);
            assert!(!entry.text.contains("adb:route-route-device"));
            assert!(!entry.text.contains("secret-serial"));
            match notice.tone {
                SendNoticeTone::Verified => {
                    verified_entries += 1;
                    assert!(!send_notice_requires_main_window(&notice.tone));
                    assert_eq!(entry.level, TerminalLevel::Success);
                    assert_eq!(entry.level.label(), "成功");
                    assert!(entry.text.contains("发送完成"));
                }
                SendNoticeTone::Failure => {
                    assert!(send_notice_requires_main_window(&notice.tone));
                    assert_eq!(entry.level, TerminalLevel::Error);
                    assert_eq!(entry.level.label(), "错误");
                    assert_no_positive_send_wording(&entry.text);
                }
                SendNoticeTone::Neutral => {
                    assert!(send_notice_requires_main_window(&notice.tone));
                    assert_eq!(entry.level, TerminalLevel::Warn);
                    assert_eq!(entry.level.label(), "警告");
                    assert_no_positive_send_wording(&entry.text);
                }
            }
        }
        assert_eq!(terminal.len(), 10);
        assert_eq!(
            verified_entries, 1,
            "only real Verified maps to green Success"
        );

        // Whole real batch: the main-window digest now carries only the nine
        // attention notices and never the Verified success phrase.
        let main_all = format_send_main_window_text(&notices, 0);
        assert!(
            main_all.starts_with("需注意的发送结果（9 条）："),
            "{main_all}"
        );
        assert!(!main_all.contains("发送完成"), "{main_all}");
        assert!(!main_all.contains(verified.text), "{main_all}");
        for notice in notices
            .iter()
            .filter(|notice| send_notice_requires_main_window(&notice.tone))
        {
            assert_eq!(main_all.matches(notice.text).count(), 1, "{}", notice.text);
        }
        assert_eq!(format_send_attention_digest(&notices), main_all);
        // The original full digest helper keeps its exact full-batch format;
        // only the main-window production path uses the attention-only one.
        let full = format_send_authority_digest(&notices);
        assert!(full.starts_with("发送结果（10 条）："), "{full}");
        assert!(full.contains(verified.text));
    }

    #[test]
    fn terminal_only_success_keeps_attention_results_and_retires_only_ordinary_send_lines() {
        const FAILURE: &str = "发送失败 · 本机发送或本地校验出错";
        const OTHER_PROMPT: &str = "端口号不正确";
        const QUEUE_HINT: &str = "已加入待发送列表（合成提示）";

        // An older real Failure (or Neutral/drop-fallback) is attention-worthy:
        // a later unrelated Verified-only success MUST NOT erase it from the
        // main window. It stays pinned while success appears in terminal/history.
        let mut message = String::new();
        let mut shown: Option<String> = None;
        let mut pending: Option<String> = None;
        let mut authority: Option<String> = None;
        apply_send_authority_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            FAILURE.to_owned(),
        );
        assert!(send_authority_visible(&message, authority.as_deref()));
        retire_send_status_for_terminal_only_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
        );
        assert_eq!(message, FAILURE);
        assert_eq!(shown.as_deref(), Some(FAILURE));
        assert_eq!(authority.as_deref(), Some(FAILURE));
        assert!(
            pending.is_none(),
            "older queue-only hint is still superseded"
        );

        // The fixed outbox-drop fallback is attention too; keep its exact text.
        let mut message = String::new();
        let mut shown = None;
        let mut pending = Some("更旧的排队提示".to_owned());
        let mut authority = None;
        apply_send_authority_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            SEND_NOTICE_DROPPED_TEXT.to_owned(),
        );
        retire_send_status_for_terminal_only_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
        );
        assert_eq!(message, SEND_NOTICE_DROPPED_TEXT);
        assert_eq!(authority.as_deref(), Some(SEND_NOTICE_DROPPED_TEXT));
        assert_eq!(shown.as_deref(), Some(SEND_NOTICE_DROPPED_TEXT));
        assert!(pending.is_none());

        // Two real rounds Failure -> Verified-only: the newer success retires
        // only stale queue hints and leaves the old real Failure visible.
        let mut message = String::new();
        let mut shown = None;
        let mut pending = None;
        let mut authority = None;
        apply_send_authority_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
            FAILURE.to_owned(),
        );
        // A queue-only hint arriving behind authority was ignored, not stored.
        apply_background_send_status_line(
            &mut message,
            &mut shown,
            &mut pending,
            authority.as_deref(),
            QUEUE_HINT.to_owned(),
        );
        retire_send_status_for_terminal_only_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
        );
        assert_eq!(message, FAILURE);
        assert_eq!(authority.as_deref(), Some(FAILURE));
        assert!(pending.is_none());

        // Ordinary neutral send/queue line owned by this host is stale too.
        let mut message = QUEUE_HINT.to_owned();
        let mut shown = Some(QUEUE_HINT.to_owned());
        let mut pending = Some("更旧的排队提示".to_owned());
        let mut authority: Option<String> = None;
        retire_send_status_for_terminal_only_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
        );
        assert!(message.is_empty() && shown.is_none() && pending.is_none() && authority.is_none());

        // Another feature's real prompt stays readable; only our stale send
        // pin/pending hint is retired behind it.
        let mut message = OTHER_PROMPT.to_owned();
        let mut shown = Some(QUEUE_HINT.to_owned());
        let mut pending = Some("旧的排队提示".to_owned());
        let mut authority = Some(QUEUE_HINT.to_owned());
        retire_send_status_for_terminal_only_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
        );
        assert_eq!(message, OTHER_PROMPT);
        assert_eq!(shown.as_deref(), Some(QUEUE_HINT));
        assert!(pending.is_none() && authority.is_none());

        // Previous authority already overwritten by an unrelated prompt: it is
        // forgotten, but that prompt is never erased.
        let mut message = OTHER_PROMPT.to_owned();
        let mut shown = Some(FAILURE.to_owned());
        let mut pending = None;
        let mut authority = Some(FAILURE.to_owned());
        retire_send_status_for_terminal_only_authority(
            &mut message,
            &mut shown,
            &mut pending,
            &mut authority,
        );
        assert_eq!(message, OTHER_PROMPT);
        assert_eq!(shown.as_deref(), Some(FAILURE));
        assert!(authority.is_none() && pending.is_none());
    }

    #[test]
    fn error_log_tail_reads_bounded_tail_with_disclosure_and_missing_file_note() {
        let mut path = std::env::temp_dir();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        path.push(format!(
            "hfx-r37-log-tail-{}-{unique}.log",
            std::process::id()
        ));
        std::fs::write(&path, "1111\r\n2222\r\n3333\r\n").expect("write fixture");
        let all = super::read_log_tail(&path, 1024);
        assert!(all.iter().any(|line| line == "1111"), "{all:?}");
        assert!(all.iter().any(|line| line == "2222"), "{all:?}");
        assert!(all.iter().any(|line| line == "3333"), "{all:?}");
        let tail = super::read_log_tail(&path, 8);
        assert!(tail[0].contains("共 18 字节"), "{tail:?}");
        assert!(tail[0].contains("最后 8 字节"), "{tail:?}");
        assert!(tail.iter().any(|line| line == "3333"), "{tail:?}");
        assert!(
            !tail.iter().any(|line| line == "22" || line == "2222"),
            "{tail:?}"
        );
        std::fs::remove_file(&path).expect("cleanup fixture");
        let missing = super::read_log_tail(&path, 1024);
        assert_eq!(missing.len(), 1);
        assert!(missing[0].contains("无法读取隔离日志"), "{missing:?}");
    }

    #[test]
    fn only_real_send_refusals_are_routed_to_the_error_window() {
        for error in [
            "未开始发送：只接受绝对路径",
            "已有进行中的发送选择，本次所选文件未加入（尚未发送）",
            "发送选择窗不可用，已取消本次发送选择（未入队）",
            "无法打开文件选择框（未开始发送）",
            "取消发送未执行：发送状态已变化，请以实际结果为准",
            "取消发送未获受理，未重复提交；请以实际结果为准",
            "加入待发送列表失败：已有待发送批次（尚未发送）",
        ] {
            assert!(super::send_feedback_is_error(error), "{error}");
        }
        for normal in [
            "已加入待发送列表，等待手机取走",
            "已加入待发送列表（等待手机取走）",
            "已发送到 手机 A",
            "发送完成 · 手机已确认校验一致",
            "",
        ] {
            assert!(!super::send_feedback_is_error(normal), "{normal}");
        }
    }
}
