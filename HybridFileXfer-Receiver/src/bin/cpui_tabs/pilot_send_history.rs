//! Bounded in-memory read-only history of authoritative CPUI send notices.
//!
//! The only input is SendNotice values that PilotApp has ALREADY taken from
//! SendReceiptHost::take_notices(), plus the real positive increment of that
//! outbox's dropped_notices counter. This module never reads the outbox,
//! send_progress telemetry, engine/control flags, pending queue, files, logs or
//! any persistent store. Progress bytes, Stopped, queue Taken/Expired, UI
//! actions, main-window digests and timeouts cannot create or change a record.
//! Only the exact authoritative SendNotice tone/text, plus a display-only
//! projection-warning flag derived from them, are stored and rendered.
//!
//! Correction rules
//! ----------------
//! Records are keyed by the exact internal identity (generation, operation,
//! device). A later real notice for the same key updates the same entry in
//! place, keeping its stable local sequence number but replacing tone/text/time
//! with the latest arrival (for example Verified -> neutral StreamLoss
//! correction removes the green success state completely; Failure -> neutral
//! removes the failure state). An identical repeated notification is a no-op:
//! it is not counted, re-ordered or re-timestamped. Different operations on the
//! same device and all generations are independent; a new generation never
//! clears old history.
//!
//! Projection warnings
//! -------------------
//! SendNoticeTone alone cannot distinguish a terminal Neutral result from a
//! non-terminal integrity warning about the receipt projection. Each applied
//! notice therefore recomputes projection_warning from the real notice:
//! Neutral && !notice.ends_send_round(). StreamLoss, StreamIntegrity and
//! CapacityExceeded are such warnings: the real send may still be running, so
//! they render the amber badge 「投影告警」 instead of the terminal 「未确认」.
//! A later real Finished/GenerationEnded notice for the same key replaces the
//! entry as usual, clears the flag and keeps revisions/seq; a real terminal
//! notice replaced by a warning gets the warning flag again. This flag only
//! selects the display badge; the authoritative tone and the verbatim
//! notice.text (which may itself contain 未确认) are never rewritten.
//!
//! Bounds and privacy
//! ------------------
//! At most MAX_SEND_HISTORY_ENTRIES records are kept, ordered by most recent
//! real update. Overflow evicts the least-recently-updated oldest record and
//! increments dropped_oldest; no fake record is invented. device is retained
//! only internally for matching and is never shown or included in rendered
//! labels. Rendering uses the stable local sequence, relative observation time
//! since the first record (injected Instant, never wall-clock formatting) and
//! the exact static notice.text. No path/error/device/address/token is rendered.
//!
//! A positive real outbox dropped increment sets a persistent neutral warning
//! with the cumulative count; later normal notices never clear it. The history
//! exists only in memory for this process and has no disk/tray/autostart side
//! effects; closing its window only hides the local view.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use cpui::{Color, Key, Options, Style, Ui, Window};

use super::pilot_send_receipts::{SendNotice, SendNoticeTone};
use super::transfer::TransferTheme;

/// Hard maximum of retained authoritative send history records.
pub(super) const MAX_SEND_HISTORY_ENTRIES: usize = 256;
#[cfg(feature = "formal-release")]
pub(super) const SEND_HISTORY_WINDOW_TITLE: &str = "发送记录";
#[cfg(not(feature = "formal-release"))]
pub(super) const SEND_HISTORY_WINDOW_TITLE: &str = "发送记录 · CPUI 试用";
/// Fixed neutral wording when the real outbox refused notices. Never implies
/// any specific operation succeeded or failed. The UI adds only the short count.
pub(super) const SEND_HISTORY_DROPPED_ALERT: &str = "部分发送结果未显示";
/// Badge wording for a Neutral notice that does not end the send round
/// (StreamLoss / StreamIntegrity / CapacityExceeded). Never a final verdict.
pub(super) const SEND_HISTORY_PROJECTION_WARNING_LABEL: &str = "投影告警";
pub(super) const SEND_HISTORY_WINDOW_WIDTH: f32 = 560.0;
pub(super) const SEND_HISTORY_WINDOW_HEIGHT: f32 = 480.0;
pub(super) const SEND_HISTORY_MIN_WIDTH: f32 = 460.0;
pub(super) const SEND_HISTORY_MIN_HEIGHT: f32 = 360.0;
/// Display-only source roots retained per send round for the local reveal button.
const MAX_HISTORY_SOURCE_PATHS: usize = 64;

/// What applying one real notice did to the in-memory history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendHistoryChange {
    /// New unique identity stored (possibly evicting the oldest record).
    Inserted { seq: u64 },
    /// Existing exact identity corrected to its latest real tone/text; the
    /// derived projection_warning flag is recomputed from that real notice.
    Corrected { seq: u64 },
    /// Exact duplicate of the already-stored latest tone/text: no-op (the
    /// derived projection_warning flag is identical too).
    Unchanged,
}

/// One retained authoritative send result, already projected to history.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SendHistoryEntry {
    /// Stable local arrival number assigned on first insertion (displayable).
    pub seq: u64,
    /// Authoritative tone exactly as delivered; never derived or rewritten.
    pub tone: SendNoticeTone,
    /// Display-only flag computed on insertion/correction from the real notice
    /// as `tone == Neutral && !notice.ends_send_round()`. True only for the
    /// non-terminal StreamLoss / StreamIntegrity / CapacityExceeded projection
    /// warnings; false for Verified, Failure and every terminal Neutral notice
    /// (Interrupted, Unconfirmed, GenerationEnded). It only selects the badge
    /// and never alters `tone` or `text`.
    pub projection_warning: bool,
    /// Exact real static notice.text as delivered by the authoritative outbox.
    /// Rendered verbatim even when projection_warning is true.
    pub text: &'static str,
    /// Local monotonic observation time of the latest applied real notice.
    pub observed_at: Instant,
    /// Number of applied real notices for this key (1 = only initial record).
    pub revisions: u32,
    /// Original local source roots reported by the CPUI-only send plan for
    /// this exact round. Used only by the local "open file location" action;
    /// never rendered as text or used as send evidence.
    pub source_paths: Vec<String>,
    /// Internal exact identity used only for matching; never rendered.
    generation: u64,
    operation: u64,
    device: String,
}

#[derive(Clone, Debug)]
struct SourceRoundPaths {
    generation: u64,
    operation: u64,
    device: String,
    paths: Vec<String>,
}

/// Pure bounded in-memory history model.
#[derive(Clone, Debug)]
pub(super) struct SendHistory {
    entries: VecDeque<SendHistoryEntry>,
    capacity: usize,
    next_seq: u64,
    origin: Option<Instant>,
    dropped_oldest: u64,
    outbox_dropped: u64,
    source_paths_by_round: VecDeque<SourceRoundPaths>,
}

impl SendHistory {
    pub(super) fn new() -> Self {
        Self::with_capacity(MAX_SEND_HISTORY_ENTRIES)
    }

    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            capacity: capacity.max(1),
            next_seq: 1,
            origin: None,
            dropped_oldest: 0,
            outbox_dropped: 0,
            source_paths_by_round: VecDeque::new(),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn capacity(&self) -> usize {
        self.capacity
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Cumulative number of oldest records evicted by the bounded ring.
    pub(super) fn dropped_oldest(&self) -> u64 {
        self.dropped_oldest
    }

    /// Cumulative real outbox notices reported dropped since history start.
    pub(super) fn outbox_dropped(&self) -> u64 {
        self.outbox_dropped
    }

    /// Records ordered newest-real-update first for read-only display.
    pub(super) fn entries_newest(&self) -> impl DoubleEndedIterator<Item = &SendHistoryEntry> + '_ {
        self.entries.iter().rev()
    }

    fn origin_or(&mut self, at: Instant) -> Instant {
        *self.origin.get_or_insert(at)
    }

    fn relative_to_origin(&self, at: Instant) -> Duration {
        let origin = self.origin.unwrap_or(at);
        at.saturating_duration_since(origin)
    }

    fn source_paths_for_round(
        &self,
        generation: u64,
        operation: u64,
        device: &str,
    ) -> Option<&Vec<String>> {
        self.source_paths_by_round
            .iter()
            .find(|round| {
                round.generation == generation
                    && round.operation == operation
                    && round.device == device
            })
            .map(|round| &round.paths)
    }

    /// Remember the original local source roots of one real CPUI send plan.
    /// Bounded and display-only: an empty/invalid identity or path list is
    /// ignored, and paths never alter tone, text, ordering or outcomes of a
    /// record. Called before/with the matching notice; also updates an already
    /// stored record if its paths arrive later in the same poll.
    pub(super) fn observe_source_paths(
        &mut self,
        generation: u64,
        operation: u64,
        device: &str,
        paths: &[String],
    ) {
        if generation == 0 || operation == 0 || device.is_empty() {
            return;
        }
        let mut cleaned: Vec<String> = Vec::new();
        for raw in paths {
            if raw.trim().is_empty() || cleaned.iter().any(|existing| existing == raw) {
                continue;
            }
            cleaned.push(raw.clone());
            if cleaned.len() >= MAX_HISTORY_SOURCE_PATHS {
                break;
            }
        }
        if cleaned.is_empty() {
            return;
        }
        if let Some(round) = self.source_paths_by_round.iter_mut().find(|round| {
            round.generation == generation && round.operation == operation && round.device == device
        }) {
            if round.paths == cleaned {
                return;
            }
            round.paths = cleaned.clone();
        } else {
            while self.source_paths_by_round.len() >= MAX_SEND_HISTORY_ENTRIES {
                self.source_paths_by_round.pop_front();
            }
            self.source_paths_by_round.push_back(SourceRoundPaths {
                generation,
                operation,
                device: device.to_owned(),
                paths: cleaned.clone(),
            });
        }
        for entry in self.entries.iter_mut().filter(|entry| {
            entry.generation == generation && entry.operation == operation && entry.device == device
        }) {
            entry.source_paths = cleaned.clone();
        }
    }

    /// Local source roots for one retained history record, if its real send
    /// plan was observed in this process. Used by the host reveal action only.
    pub(super) fn source_paths_for_seq(&self, seq: u64) -> Option<&[String]> {
        self.entries
            .iter()
            .find(|entry| entry.seq == seq)
            .map(|entry| entry.source_paths.as_slice())
    }

    /// Consume one SendNotice already taken by the host from the real
    /// authoritative outbox. No other input can add or change a record.
    pub(super) fn observe_notice(
        &mut self,
        notice: &SendNotice,
        observed_at: Instant,
    ) -> SendHistoryChange {
        // Resolve origin before borrowing entries. Relative time for the first
        // record is +0.000s; later records are relative to the first observed.
        let _ = self.origin_or(observed_at);
        let source_paths = self
            .source_paths_for_round(notice.generation, notice.operation, &notice.device)
            .cloned()
            .unwrap_or_default();
        if let Some(index) = self.entries.iter().position(|entry| {
            entry.generation == notice.generation
                && entry.operation == notice.operation
                && entry.device == notice.device
        }) {
            let existing = self.entries.get(index).expect("index from position");
            if existing.tone == notice.tone && existing.text == notice.text {
                return SendHistoryChange::Unchanged;
            }
            let mut entry = self
                .entries
                .remove(index)
                .expect("index from position is in bounds");
            entry.tone = notice.tone;
            entry.projection_warning = is_projection_warning(notice);
            entry.text = notice.text;
            entry.observed_at = observed_at;
            entry.revisions = entry.revisions.saturating_add(1);
            if !source_paths.is_empty() {
                entry.source_paths = source_paths;
            }
            let seq = entry.seq;
            self.entries.push_back(entry);
            return SendHistoryChange::Corrected { seq };
        }

        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if self.entries.len() >= self.capacity {
            let _ = self.entries.pop_front();
            self.dropped_oldest = self.dropped_oldest.saturating_add(1);
        }
        self.entries.push_back(SendHistoryEntry {
            seq,
            tone: notice.tone,
            projection_warning: is_projection_warning(notice),
            text: notice.text,
            observed_at,
            revisions: 1,
            source_paths,
            generation: notice.generation,
            operation: notice.operation,
            device: notice.device.clone(),
        });
        SendHistoryChange::Inserted { seq }
    }

    /// Feed only the real positive increment computed by the host from
    /// SendReceiptHost::dropped_notices(). Zero/duplicate zero is a no-op. The
    /// warning is sticky and never cleared by later normal notices.
    pub(super) fn note_outbox_dropped(&mut self, newly_dropped: u64) {
        if newly_dropped > 0 {
            self.outbox_dropped = self.outbox_dropped.saturating_add(newly_dropped);
        }
    }

    /// Deterministic local relative observation label for one entry. Uses only
    /// injected Instant values relative to the first observed record.
    pub(super) fn relative_label(&self, entry: &SendHistoryEntry) -> String {
        format_relative(self.relative_to_origin(entry.observed_at))
    }
}

impl Default for SendHistory {
    fn default() -> Self {
        Self::new()
    }
}

/// True exactly for a Neutral notice that does not end its send round, as
/// decided by the authoritative SendNotice itself. Verified and Failure can
/// never be projection warnings; terminal Neutral notices never are either.
fn is_projection_warning(notice: &SendNotice) -> bool {
    notice.tone == SendNoticeTone::Neutral && !notice.ends_send_round()
}

fn format_relative(elapsed: Duration) -> String {
    let total_millis = elapsed.as_millis();
    let millis = total_millis % 1000;
    let total_seconds = total_millis / 1000;
    let seconds = total_seconds % 60;
    let minutes = (total_seconds / 60) % 60;
    let hours = total_seconds / 3600;
    if hours > 0 {
        format!("+{hours}h{minutes:02}m{seconds:02}.{millis:03}s")
    } else if minutes > 0 {
        format!("+{minutes}m{seconds:02}.{millis:03}s")
    } else {
        format!("+{seconds}.{millis:03}s")
    }
}

/// Tone colors for the read-only history window. Verified uses the theme
/// success color (the only green/success presentation); Failure uses danger;
/// Neutral uses the amber warning color, never success. Both terminal Neutral
/// (`未确认`) and non-terminal projection warnings (`投影告警`) are Neutral
/// and use that same warning color; projection_warning never recolors a tone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SendHistoryPalette {
    pub page: Color,
    pub card: Color,
    pub text: Color,
    pub secondary: Color,
    pub border: Color,
    pub verified_text: Color,
    pub verified_bg: Color,
    pub failure_text: Color,
    pub failure_bg: Color,
    pub neutral_text: Color,
    pub neutral_bg: Color,
}

impl SendHistoryPalette {
    pub(super) fn for_dark(dark: bool) -> Self {
        let theme = TransferTheme::for_dark(dark);
        Self {
            page: theme.surface,
            card: theme.surface,
            text: theme.text,
            secondary: theme.text_2,
            border: theme.border,
            verified_text: theme.success,
            verified_bg: theme.success_soft,
            failure_text: theme.danger,
            failure_bg: theme.sunken_2,
            neutral_text: theme.warning,
            neutral_bg: theme.sunken_2,
        }
    }

    /// Style for the three authoritative tones alone. Verified is always the
    /// green success badge, Failure the red danger badge, and Neutral alone is
    /// the terminal amber `未确认` badge. For rendering retained entries use
    /// `entry_style`, which also honors the derived projection warning flag.
    pub(super) fn tone_style(&self, tone: SendNoticeTone) -> SendHistoryToneStyle {
        match tone {
            SendNoticeTone::Verified => SendHistoryToneStyle {
                label: "已验证",
                text: self.verified_text,
                background: self.verified_bg,
            },
            SendNoticeTone::Failure => SendHistoryToneStyle {
                label: "失败",
                text: self.failure_text,
                background: self.failure_bg,
            },
            SendNoticeTone::Neutral => SendHistoryToneStyle {
                label: "未确认",
                text: self.neutral_text,
                background: self.neutral_bg,
            },
        }
    }

    /// Display style for one retained entry. A Neutral notice flagged as a
    /// non-terminal projection warning gets the amber warning colors and the
    /// `投影告警` badge instead of the terminal `未确认` badge. Verified and
    /// Failure keep their sole green-success/danger-red styles untouched, and
    /// terminal Neutral keeps `未确认`. Only the badge wording differs; the
    /// entry's tone and original notice.text stay authoritative.
    pub(super) fn entry_style(&self, entry: &SendHistoryEntry) -> SendHistoryToneStyle {
        if entry.tone == SendNoticeTone::Neutral && entry.projection_warning {
            SendHistoryToneStyle {
                label: SEND_HISTORY_PROJECTION_WARNING_LABEL,
                text: self.neutral_text,
                background: self.neutral_bg,
            }
        } else {
            self.tone_style(entry.tone)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SendHistoryToneStyle {
    pub label: &'static str,
    pub text: Color,
    pub background: Color,
}

fn history_theme(dark: bool, palette: &SendHistoryPalette) -> cpui::Theme {
    let mut theme = if dark {
        cpui::Theme::dark()
    } else {
        cpui::Theme::light()
    };
    theme.background = palette.page;
    theme.foreground = palette.text;
    theme.surface = palette.card;
    theme.border = palette.border;
    theme.border_strong = palette.border;
    theme.muted_foreground = palette.secondary;
    theme.secondary = palette.card;
    theme.secondary_foreground = palette.text;
    theme.radius = 6.0;
    theme
}

/// The only UI output from the read-only history window: a local hide request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SendHistoryUiAction {
    Close,
    OpenLocation { seq: u64 },
}

/// Independent read-only history window identity (never aliases any receive,
/// send progress, cancel or picker window).
pub(super) fn send_history_window() -> Window {
    Window::named("cpui-send-history")
}

/// Window options for the independent read-only history view. Only opened by
/// an explicit user intent from the main window; never auto-opened.
pub(super) fn send_history_window_options() -> Options {
    Options::new(SEND_HISTORY_WINDOW_TITLE)
        .size(SEND_HISTORY_WINDOW_WIDTH, SEND_HISTORY_WINDOW_HEIGHT)
        .min_size(SEND_HISTORY_MIN_WIDTH, SEND_HISTORY_MIN_HEIGHT)
        .resizable(true)
        .focused(true)
}

/// Render the bounded read-only history. No control/fs/pending/protocol calls
/// exist here. Only the local close button or optional Escape yields an intent.
pub(super) fn show_send_history(
    ui: &mut Ui<'_>,
    history: &SendHistory,
    dark: bool,
) -> Option<SendHistoryUiAction> {
    let palette = SendHistoryPalette::for_dark(dark);
    ui.set_title(SEND_HISTORY_WINDOW_TITLE);
    ui.set_theme(history_theme(dark, &palette));
    let mut close = false;
    let mut open_location = None;

    ui.container(Style::column().w_fill().h_fill().bg(palette.page))
        .children(|ui| {
            // Header: only the title and the local Close button.
            ui.container(
                Style::row()
                    .w_fill()
                    .items_center()
                    .gap(10.0)
                    .pl(20.0)
                    .pr(20.0)
                    .pt(16.0)
                    .pb(10.0),
            )
            .children(|ui| {
                ui.text("发送记录")
                    .text_size(18.0)
                    .line_height(24.0)
                    .font_semibold()
                    .text_color(palette.text);
                ui.spacer();
                if ui.button("关闭").outline().clicked() {
                    close = true;
                }
            });

            // Short count plus only functional neutral warnings (no scope or retention prose).
            ui.container(Style::column().w_fill().pl(20.0).pr(20.0).pb(10.0).gap(6.0))
                .children(|ui| {
                    ui.text(format!("共 {} 条", history.len()))
                        .text_size(12.0)
                        .line_height(17.0)
                        .text_color(palette.secondary)
                        .w_fill();
                    if history.outbox_dropped() > 0 {
                        ui.text(format!(
                            "{}（{} 条）",
                            SEND_HISTORY_DROPPED_ALERT,
                            history.outbox_dropped()
                        ))
                        .text_size(12.0)
                        .line_height(17.0)
                        .font_semibold()
                        .text_color(palette.neutral_text)
                        .w_fill();
                    }
                    if history.dropped_oldest() > 0 {
                        ui.text(format!("已移除旧记录 {} 条", history.dropped_oldest()))
                            .text_size(12.0)
                            .line_height(17.0)
                            .text_color(palette.secondary)
                            .w_fill();
                    }
                });

            ui.container(Style::row().w_fill().h(1.0).bg(palette.border));

            // Read-only scrollable entries (bounded ring already caps the list).
            ui.container(
                Style::column()
                    .w_fill()
                    .h_fill()
                    .pl(16.0)
                    .pr(16.0)
                    .pt(14.0)
                    .pb(16.0),
            )
            .children(|ui| {
                ui.scroll().w_fill().h_fill().children(|ui| {
                    ui.container(Style::column().w_fill().gap(8.0))
                        .children(|ui| {
                            // Empty history stays blank: no placeholder or explanatory prose.
                            if !history.is_empty() {
                                for entry in history.entries_newest() {
                                    if render_history_entry(ui, history, entry, &palette) {
                                        open_location = Some(entry.seq);
                                    }
                                }
                            }
                        });
                });
            });
        });

    if ui.key_pressed(Key::Escape) {
        close = true;
    }
    if close {
        Some(SendHistoryUiAction::Close)
    } else if let Some(seq) = open_location {
        Some(SendHistoryUiAction::OpenLocation { seq })
    } else {
        None
    }
}

/// Returns true when the local reveal button of this record was clicked.
fn render_history_entry(
    ui: &mut Ui<'_>,
    history: &SendHistory,
    entry: &SendHistoryEntry,
    palette: &SendHistoryPalette,
) -> bool {
    let mut open_location = false;
    let style = palette.entry_style(entry);
    ui.container(
        Style::column()
            .w_fill()
            .rounded(8.0)
            .border(1, palette.border)
            .bg(palette.card)
            .p(12.0)
            .gap(6.0),
    )
    .children(|ui| {
        ui.container(Style::row().w_fill().items_center().gap(8.0))
            .children(|ui| {
                // Verified success green is used only by tone Verified.
                // Terminal Neutral (未确认) and non-terminal projection
                // warnings (投影告警) both use the amber warning color.
                ui.container(
                    Style::row()
                        .rounded(6.0)
                        .bg(style.background)
                        .pl(8.0)
                        .pr(8.0)
                        .pt(2.0)
                        .pb(2.0),
                )
                .children(|ui| {
                    ui.text(style.label)
                        .text_size(11.0)
                        .line_height(15.0)
                        .font_semibold()
                        .text_color(style.text);
                });
                let mut meta = format!(
                    "记录 #{} · 本地观测 {}",
                    entry.seq,
                    history.relative_label(entry)
                );
                if entry.revisions > 1 {
                    meta.push_str(&format!(" · 已更正 {} 次", entry.revisions - 1));
                }
                ui.text(meta)
                    .text_size(11.0)
                    .line_height(15.0)
                    .text_color(palette.secondary);
            });
        // Exact authoritative text, verbatim and fully wrapping (never elided).
        ui.text(entry.text)
            .text_size(13.0)
            .line_height(18.0)
            .text_color(palette.text)
            .w_fill();
        ui.container(Style::row().w_fill().items_center().gap(8.0))
            .children(|ui| {
                ui.spacer();
                if ui.button("打开文件位置").outline().clicked() {
                    open_location = true;
                }
            });
    });
    open_location
}

#[cfg(test)]
mod tests {
    use super::super::pilot_send_receipts::{
        send_notice, ProjectedSendReceipt, SendReceiptState, SendUncertainReason,
    };
    use super::*;
    use cpui::{App, Context, Offscreen, Theme as CpuiTheme};
    use hfx_receiver::send_terminal::Outcome;

    const VERIFIED_TEXT: &str = "发送完成 · 手机已确认校验一致";
    const PEER_REJECTED_TEXT: &str = "发送失败 · 手机明确报告失败";
    const LOCAL_FAILURE_TEXT: &str = "发送失败 · 本机发送或本地校验出错";
    const LOSS_TEXT: &str = "发送结果未确认 · 回执事件丢失";
    const INTEGRITY_TEXT: &str = "发送结果未确认 · 回执顺序或身份异常";
    const GENERATION_ENDED_TEXT: &str = "发送结果未确认 · 引擎代次已结束";
    const SECRET_DEVICE: &str = "R5CT-SECRET-SERIAL/192.168.3.117:5740";

    fn notice(
        generation: u64,
        operation: u64,
        device: &str,
        tone: SendNoticeTone,
        text: &'static str,
    ) -> SendNotice {
        SendNotice {
            generation,
            operation,
            device: device.to_owned(),
            tone,
            text,
        }
    }

    fn verified(generation: u64, operation: u64, device: &str) -> SendNotice {
        notice(
            generation,
            operation,
            device,
            SendNoticeTone::Verified,
            VERIFIED_TEXT,
        )
    }

    fn rejected(generation: u64, operation: u64, device: &str) -> SendNotice {
        notice(
            generation,
            operation,
            device,
            SendNoticeTone::Failure,
            PEER_REJECTED_TEXT,
        )
    }

    fn neutral_loss(generation: u64, operation: u64, device: &str) -> SendNotice {
        notice(
            generation,
            operation,
            device,
            SendNoticeTone::Neutral,
            LOSS_TEXT,
        )
    }

    /// Independent projection through the real pure send_notice mapping; the
    /// history test never touches outbox state, engine, files or telemetry.
    fn projected_notice(operation: u64, state: SendReceiptState) -> SendNotice {
        send_notice(&ProjectedSendReceipt {
            generation: 31,
            device: "opaque-projected-device".to_owned(),
            operation,
            state,
        })
        .expect("every Finished/Uncertain state is observable")
    }

    #[test]
    fn empty_history_is_neutral_bounded_and_has_no_records_or_alerts() {
        let history = SendHistory::new();
        assert_eq!(MAX_SEND_HISTORY_ENTRIES, 256);
        assert_eq!(history.capacity(), 256);
        assert_eq!(history.len(), 0);
        assert!(history.is_empty());
        assert_eq!(history.dropped_oldest(), 0);
        assert_eq!(history.outbox_dropped(), 0);
        assert_eq!(history.entries_newest().count(), 0);
        assert!(SendHistory::default().is_empty());
    }

    #[test]
    fn real_verified_failure_and_neutral_notices_keep_exact_tone_text_and_order() {
        let base = Instant::now();
        let mut history = SendHistory::new();
        assert_eq!(
            history.observe_notice(&verified(7, 1, "dev-a"), base),
            SendHistoryChange::Inserted { seq: 1 }
        );
        assert_eq!(
            history.observe_notice(&rejected(7, 2, "dev-b"), base + Duration::from_millis(250)),
            SendHistoryChange::Inserted { seq: 2 }
        );
        let third = notice(7, 3, "dev-c", SendNoticeTone::Neutral, INTEGRITY_TEXT);
        assert_eq!(
            history.observe_notice(&third, base + Duration::from_millis(500)),
            SendHistoryChange::Inserted { seq: 3 }
        );
        assert_eq!(history.len(), 3);
        let entries: Vec<&SendHistoryEntry> = history.entries_newest().collect();
        assert_eq!(entries.len(), 3);
        // Newest real observation first; seq remains stable local arrival id.
        assert_eq!(entries[0].seq, 3);
        assert_eq!(entries[0].tone, SendNoticeTone::Neutral);
        assert_eq!(entries[0].text, INTEGRITY_TEXT);
        assert_eq!(entries[0].observed_at, base + Duration::from_millis(500));
        assert_eq!(entries[0].revisions, 1);
        assert!(
            entries[0].projection_warning,
            "StreamIntegrity is a non-terminal projection warning"
        );
        assert_eq!(entries[1].seq, 2);
        assert_eq!(entries[1].tone, SendNoticeTone::Failure);
        assert_eq!(entries[1].text, PEER_REJECTED_TEXT);
        assert!(!entries[1].projection_warning);
        assert_eq!(entries[2].seq, 1);
        assert_eq!(entries[2].tone, SendNoticeTone::Verified);
        assert_eq!(entries[2].text, VERIFIED_TEXT);
        assert_eq!(entries[2].observed_at, base);
        assert!(!entries[2].projection_warning);
        // Relative labels are deterministic from injected instants only.
        assert_eq!(history.relative_label(entries[0]), "+0.500s");
        assert_eq!(history.relative_label(entries[1]), "+0.250s");
        assert_eq!(history.relative_label(entries[2]), "+0.000s");
        assert_eq!(history.dropped_oldest(), 0);
        assert_eq!(history.outbox_dropped(), 0);
    }

    #[test]
    fn different_operations_on_same_device_and_old_generations_remain_independent() {
        let base = Instant::now();
        let mut history = SendHistory::new();
        history.observe_notice(&verified(7, 1, "same-device"), base);
        history.observe_notice(
            &rejected(7, 2, "same-device"),
            base + Duration::from_millis(10),
        );
        let old_neutral = notice(7, 3, "same-device", SendNoticeTone::Neutral, LOSS_TEXT);
        history.observe_notice(&old_neutral, base + Duration::from_millis(20));
        // New engine generation, same operation number/device and fresh result.
        history.observe_notice(
            &verified(8, 1, "same-device"),
            base + Duration::from_millis(30),
        );
        assert_eq!(history.len(), 4, "new generation never clears old history");
        let entries: Vec<&SendHistoryEntry> = history.entries_newest().collect();
        let identities: Vec<(u64, u64, u64, SendNoticeTone)> = entries
            .iter()
            .map(|entry| (entry.seq, entry.generation, entry.operation, entry.tone))
            .collect();
        assert_eq!(
            identities,
            vec![
                (4, 8, 1, SendNoticeTone::Verified),
                (3, 7, 3, SendNoticeTone::Neutral),
                (2, 7, 2, SendNoticeTone::Failure),
                (1, 7, 1, SendNoticeTone::Verified),
            ]
        );
        assert_eq!(entries[0].text, VERIFIED_TEXT);
        assert_eq!(entries[1].text, LOSS_TEXT);
        assert_eq!(entries[2].text, PEER_REJECTED_TEXT);
        assert_eq!(entries[3].text, VERIFIED_TEXT);
    }

    #[test]
    fn same_key_duplicate_is_idempotent_and_real_corrections_replace_in_place() {
        let base = Instant::now();
        let mut history = SendHistory::new();
        let key = "opaque-device-key";
        assert_eq!(
            history.observe_notice(&verified(9, 4, key), base),
            SendHistoryChange::Inserted { seq: 1 }
        );
        // Exact duplicate callback: no new count, revision, time or reorder.
        assert_eq!(
            history.observe_notice(&verified(9, 4, key), base + Duration::from_millis(99)),
            SendHistoryChange::Unchanged
        );
        assert_eq!(history.len(), 1);
        let only = history.entries_newest().next().unwrap();
        assert_eq!(only.seq, 1);
        assert_eq!(only.revisions, 1);
        assert_eq!(only.observed_at, base);
        assert_eq!(only.tone, SendNoticeTone::Verified);

        // A real neutral correction (e.g. StreamLoss) updates the same entry.
        let corrected_at = base + Duration::from_millis(200);
        assert_eq!(
            history.observe_notice(&neutral_loss(9, 4, key), corrected_at),
            SendHistoryChange::Corrected { seq: 1 }
        );
        assert_eq!(history.len(), 1, "correction never appends a duplicate");
        let only = history.entries_newest().next().unwrap();
        assert_eq!(only.seq, 1, "stable local sequence survives correction");
        assert_eq!(only.tone, SendNoticeTone::Neutral);
        assert_eq!(only.text, LOSS_TEXT);
        assert!(
            only.projection_warning,
            "StreamLoss corrected from Verified is a non-terminal warning"
        );
        assert_eq!(only.revisions, 2);
        assert_eq!(only.observed_at, corrected_at);
        assert!(
            history
                .entries_newest()
                .all(|entry| entry.text != VERIFIED_TEXT && entry.tone != SendNoticeTone::Verified),
            "old success text/tone must not linger after neutral correction"
        );
        // Repeating the corrected neutral state is again a no-op.
        assert_eq!(
            history.observe_notice(&neutral_loss(9, 4, key), base + Duration::from_millis(300)),
            SendHistoryChange::Unchanged
        );
        // Latest real arrival always wins, even Verified after neutral warning.
        assert_eq!(
            history.observe_notice(&verified(9, 4, key), base + Duration::from_millis(400)),
            SendHistoryChange::Corrected { seq: 1 }
        );
        let only = history.entries_newest().next().unwrap();
        assert_eq!(only.tone, SendNoticeTone::Verified);
        assert_eq!(only.text, VERIFIED_TEXT);
        assert!(
            !only.projection_warning,
            "real Verified correction clears the projection warning"
        );
        assert_eq!(only.revisions, 3);
        assert_eq!(only.observed_at, base + Duration::from_millis(400));

        // Failure -> neutral correction likewise removes the failed terminal text.
        let key2 = "opaque-device-key-2";
        history.observe_notice(&rejected(9, 5, key2), base);
        let corrected = notice(9, 5, key2, SendNoticeTone::Neutral, GENERATION_ENDED_TEXT);
        assert_eq!(
            history.observe_notice(&corrected, base + Duration::from_millis(500)),
            SendHistoryChange::Corrected { seq: 2 }
        );
        assert_eq!(history.len(), 2);
        let second = history.entries_newest().next().unwrap();
        assert_eq!(second.seq, 2);
        assert_eq!(second.tone, SendNoticeTone::Neutral);
        assert_eq!(second.text, GENERATION_ENDED_TEXT);
        assert!(
            !second.projection_warning,
            "GenerationEnded is a terminal neutral, not a projection warning"
        );
        assert!(history
            .entries_newest()
            .all(|entry| entry.text != PEER_REJECTED_TEXT));
    }

    #[test]
    fn ring_bound_evicts_least_recently_updated_oldest_and_counts_evictions() {
        let base = Instant::now();
        let mut history = SendHistory::with_capacity(3);
        assert_eq!(history.capacity(), 3);
        history.observe_notice(&verified(1, 1, "dev"), base);
        history.observe_notice(&rejected(1, 2, "dev"), base + Duration::from_millis(1));
        let neutral = notice(1, 3, "dev", SendNoticeTone::Neutral, INTEGRITY_TEXT);
        history.observe_notice(&neutral, base + Duration::from_millis(2));
        // Correct entry #1: it becomes newest-updated, so #2 is now oldest.
        history.observe_notice(&neutral_loss(1, 1, "dev"), base + Duration::from_millis(3));
        assert_eq!(history.len(), 3);
        assert_eq!(history.dropped_oldest(), 0);
        let corrected = notice(1, 4, "dev", SendNoticeTone::Neutral, GENERATION_ENDED_TEXT);
        history.observe_notice(&corrected, base + Duration::from_millis(4));
        assert_eq!(history.len(), 3, "fixed bound never grows");
        assert_eq!(history.dropped_oldest(), 1);
        let seqs: Vec<u64> = history.entries_newest().map(|entry| entry.seq).collect();
        assert_eq!(
            seqs,
            vec![4, 1, 3],
            "least-recently-updated seq2 was evicted"
        );
        assert_eq!(
            history.entries_newest().next().unwrap().text,
            GENERATION_ENDED_TEXT
        );
        let texts: Vec<&str> = history.entries_newest().map(|entry| entry.text).collect();
        assert!(!texts.contains(&PEER_REJECTED_TEXT));
        assert!(texts.contains(&LOSS_TEXT));
        assert!(texts.contains(&INTEGRITY_TEXT));
        assert!(history
            .entries_newest()
            .any(|entry| entry.seq == 1 && entry.text == LOSS_TEXT && entry.projection_warning));
        assert!(history.entries_newest().any(|entry| entry.seq == 3
            && entry.text == INTEGRITY_TEXT
            && entry.projection_warning));
        assert!(history.entries_newest().any(|entry| entry.seq == 4
            && entry.text == GENERATION_ENDED_TEXT
            && !entry.projection_warning));

        // Large flood stays strictly bounded; newest records survive in order.
        let mut large = SendHistory::with_capacity(8);
        for index in 0..1000u64 {
            let item = if index % 2 == 0 {
                verified(1, index + 1, "same-device")
            } else {
                rejected(1, index + 1, "same-device")
            };
            large.observe_notice(&item, base + Duration::from_millis(index));
        }
        assert_eq!(large.len(), 8);
        assert_eq!(large.capacity(), 8);
        assert_eq!(large.dropped_oldest(), 992);
        let kept: Vec<u64> = large.entries_newest().map(|entry| entry.seq).collect();
        assert_eq!(kept, (993..=1000).rev().collect::<Vec<u64>>());
        // Failure records within the bound remain visible, not hidden by newer success.
        assert!(
            large
                .entries_newest()
                .any(|entry| entry.tone == SendNoticeTone::Failure
                    && entry.text == PEER_REJECTED_TEXT)
        );
        assert_eq!(
            large.observe_notice(&rejected(1, 1000, "same-device"), base),
            SendHistoryChange::Unchanged,
            "duplicate of retained record does not resurrect or count"
        );
        assert_eq!(large.dropped_oldest(), 992);
    }

    #[test]
    fn outbox_dropped_warning_requires_real_positive_increments_and_is_sticky() {
        let base = Instant::now();
        let mut history = SendHistory::new();
        history.note_outbox_dropped(0);
        assert_eq!(history.outbox_dropped(), 0);
        history.note_outbox_dropped(2);
        assert_eq!(history.outbox_dropped(), 2);
        history.note_outbox_dropped(0);
        assert_eq!(
            history.outbox_dropped(),
            2,
            "zero increment changes nothing"
        );
        // Normal real notices never clear or alter the dropped warning.
        history.observe_notice(&verified(1, 1, "dev"), base);
        history.observe_notice(&rejected(1, 2, "dev"), base + Duration::from_millis(1));
        assert_eq!(history.outbox_dropped(), 2);
        history.note_outbox_dropped(3);
        assert_eq!(history.outbox_dropped(), 5);
        history.note_outbox_dropped(u64::MAX);
        assert_eq!(history.outbox_dropped(), u64::MAX, "saturating count");
        for forbidden in ["完成", "成功", "已发送"] {
            assert!(!SEND_HISTORY_DROPPED_ALERT.contains(forbidden));
        }
    }

    #[test]
    fn relative_time_labels_are_injected_and_deterministic_for_all_ranges() {
        let base = Instant::now();
        let mut history = SendHistory::new();
        history.observe_notice(&verified(1, 1, "dev"), base);
        history.observe_notice(&rejected(1, 2, "dev"), base + Duration::from_millis(1_250));
        history.observe_notice(
            &neutral_loss(1, 3, "dev"),
            base + Duration::from_millis(65_250),
        );
        let end = notice(1, 4, "dev", SendNoticeTone::Neutral, INTEGRITY_TEXT);
        history.observe_notice(&end, base + Duration::from_millis(3_661_001));
        let labels: Vec<String> = history
            .entries_newest()
            .map(|entry| history.relative_label(entry))
            .collect();
        assert_eq!(
            labels,
            vec![
                "+1h01m01.001s".to_owned(),
                "+1m05.250s".to_owned(),
                "+1.250s".to_owned(),
                "+0.000s".to_owned(),
            ]
        );
        // Same injected instants on a fresh model yield exactly the same labels.
        let mut again = SendHistory::new();
        again.observe_notice(&verified(1, 1, "dev"), base);
        again.observe_notice(&rejected(1, 2, "dev"), base + Duration::from_millis(1_250));
        assert_eq!(
            again.relative_label(again.entries_newest().next().unwrap()),
            "+1.250s"
        );
    }

    #[test]
    fn tone_palette_uses_success_green_only_for_verified_and_distinct_failure_neutral_colors() {
        for dark in [false, true] {
            let palette = SendHistoryPalette::for_dark(dark);
            let theme = TransferTheme::for_dark(dark);
            assert_eq!(palette.verified_text, theme.success);
            assert_eq!(palette.failure_text, theme.danger);
            assert_eq!(palette.neutral_text, theme.warning);
            let verified = palette.tone_style(SendNoticeTone::Verified);
            let failure = palette.tone_style(SendNoticeTone::Failure);
            let neutral = palette.tone_style(SendNoticeTone::Neutral);
            assert_eq!(verified.label, "已验证");
            assert_eq!(failure.label, "失败");
            assert_eq!(neutral.label, "未确认");
            assert_eq!(verified.text, theme.success);
            assert_eq!(failure.text, theme.danger);
            assert_eq!(neutral.text, theme.warning);
            assert_ne!(verified.text, failure.text);
            assert_ne!(verified.text, neutral.text);
            assert_ne!(failure.text, neutral.text);
            assert_eq!(verified.background, theme.success_soft);
            assert_ne!(neutral.background, verified.background);
            assert_ne!(neutral.background, theme.success_soft);
            assert_ne!(
                neutral.text, theme.success,
                "Neutral correction can never stay green"
            );

            // Retained entries: only real Verified may be green. A non-terminal
            // Neutral projection warning gets its own amber badge; terminal
            // Neutral keeps 未确认; Failure keeps danger red.
            let base = Instant::now();
            let mut warning_history = SendHistory::new();
            warning_history.observe_notice(&neutral_loss(1, 1, "dev"), base);
            let warning_entry = warning_history.entries_newest().next().unwrap();
            assert!(warning_entry.projection_warning);
            let warning = palette.entry_style(warning_entry);
            assert_eq!(warning.label, "投影告警");
            assert_eq!(warning.label, SEND_HISTORY_PROJECTION_WARNING_LABEL);
            assert_eq!(warning.text, theme.warning);
            assert_eq!(warning.background, palette.neutral_bg);
            assert_ne!(warning.text, theme.success);
            assert_ne!(warning.text, verified.text);
            assert_ne!(warning.text, failure.text);
            assert_ne!(warning.background, theme.success_soft);
            assert_ne!(warning.background, verified.background);

            let terminated = notice(1, 2, "dev", SendNoticeTone::Neutral, GENERATION_ENDED_TEXT);
            warning_history.observe_notice(&terminated, base + Duration::from_millis(1));
            let terminal_entry = warning_history.entries_newest().next().unwrap();
            assert!(!terminal_entry.projection_warning);
            assert_eq!(palette.entry_style(terminal_entry), neutral);
            let failure_style = palette.entry_style(&SendHistoryEntry {
                seq: 1,
                tone: SendNoticeTone::Failure,
                projection_warning: false,
                text: PEER_REJECTED_TEXT,
                observed_at: base,
                revisions: 1,
                source_paths: Vec::new(),
                generation: 1,
                operation: 3,
                device: "dev".to_owned(),
            });
            assert_eq!(failure_style, failure);
            let verified_style = palette.entry_style(&SendHistoryEntry {
                seq: 1,
                tone: SendNoticeTone::Verified,
                projection_warning: false,
                text: VERIFIED_TEXT,
                observed_at: base,
                revisions: 1,
                source_paths: Vec::new(),
                generation: 1,
                operation: 4,
                device: "dev".to_owned(),
            });
            assert_eq!(verified_style, verified);
            assert_eq!(verified_style.text, theme.success);
            for style in [
                verified,
                failure,
                neutral,
                warning,
                failure_style,
                verified_style,
            ] {
                if style.label == "已验证" {
                    assert_eq!(style.text, theme.success);
                } else {
                    assert_ne!(
                        style.text, theme.success,
                        "only Verified may use success green: {style:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn history_window_options_are_titled_read_only_sized_with_reasonable_minimum() {
        let options = send_history_window_options();
        assert_eq!(options.title, SEND_HISTORY_WINDOW_TITLE);
        assert_eq!(options.title, "发送记录 · CPUI 试用");
        assert_eq!(
            options.size,
            (SEND_HISTORY_WINDOW_WIDTH, SEND_HISTORY_WINDOW_HEIGHT)
        );
        assert_eq!(options.size, (560.0, 480.0));
        assert_eq!(
            options.min_size,
            Some((SEND_HISTORY_MIN_WIDTH, SEND_HISTORY_MIN_HEIGHT))
        );
        assert_eq!(options.min_size, Some((460.0, 360.0)));
        assert!(options.resizable);
        assert!(options.focused, "only opened by an explicit user click");
        assert!(MAX_SEND_HISTORY_ENTRIES >= 128);
        assert_eq!(send_history_window(), Window::named("cpui-send-history"));
        assert_ne!(send_history_window(), Window::MAIN);
    }

    // ---------------- offscreen CPUI rendering tests ----------------

    struct HistoryHarness {
        history: SendHistory,
        dark: bool,
        actions: Vec<SendHistoryUiAction>,
    }

    impl App for HistoryHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(action) = show_send_history(ui, &self.history, self.dark) {
                self.actions.push(action);
            }
        }
    }

    fn setup_history(
        history: SendHistory,
        dark: bool,
        width: f32,
        height: f32,
    ) -> (Context, Offscreen, HistoryHarness) {
        let target =
            Offscreen::new(width, height, 1.0).expect("CPUI Offscreen needs a usable system font");
        let ctx = Context::new(CpuiTheme::light());
        (
            ctx,
            target,
            HistoryHarness {
                history,
                dark,
                actions: Vec::new(),
            },
        )
    }

    fn history_labels(ctx: &Context) -> Vec<String> {
        ctx.accessibility()
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().or_else(|| node.value()))
            .map(str::to_owned)
            .collect()
    }

    fn history_text(ctx: &Context) -> String {
        history_labels(ctx).join(" | ")
    }

    fn exact_label_count(ctx: &Context, wanted: &str) -> usize {
        history_labels(ctx)
            .iter()
            .filter(|label| label.as_str() == wanted)
            .count()
    }

    fn history_close_center(ctx: &Context) -> (f32, f32) {
        let tree = ctx.accessibility();
        let (_, node) = tree
            .nodes
            .iter()
            .find(|(_, node)| {
                node.role() == cpui::accesskit::Role::Button && node.label() == Some("关闭")
            })
            .expect("local Close button must be accessible");
        let bounds = node.bounds().expect("Close button bounds");
        (
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        )
    }

    fn click_history_close(ctx: &mut Context, target: &mut Offscreen, app: &mut HistoryHarness) {
        let at = history_close_center(ctx);
        app.actions.clear();
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(target, app);
        assert!(app.actions.is_empty(), "press alone never closes or emits");
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(target, app);
        ctx.input.pointer = None;
        ctx.input.released = false;
        ctx.frame(target, app);
        assert_eq!(app.actions, vec![SendHistoryUiAction::Close]);
        // Rendering again without another click emits nothing: stateless view.
        app.actions.clear();
        ctx.frame(target, app);
        assert!(app.actions.is_empty());
    }

    #[test]
    fn offscreen_empty_history_shows_only_short_count_and_local_close() {
        let history = SendHistory::new();
        for (dark, width, height) in [(false, 560.0, 480.0), (true, 460.0, 360.0)] {
            let (mut ctx, mut target, mut app) =
                setup_history(history.clone(), dark, width, height);
            let first = ctx.frame(&mut target, &mut app);
            assert_eq!(first.title.as_deref(), Some(SEND_HISTORY_WINDOW_TITLE));
            assert!(app.actions.is_empty(), "opening never closes or acts");
            let text = history_text(&ctx);
            assert!(text.contains("发送记录"), "{text}");
            assert!(text.contains("共 0 条"), "{text}");
            assert!(text.contains("关闭"), "local Close button visible: {text}");
            for forbidden in [
                "只读",
                "仅本机内存",
                "最多保留",
                "重启后清空",
                "尚无已收到",
                "发送结束后",
                "不代表已确认",
                "发送完成",
                "发送失败",
                "已发送",
                "成功",
                "失败",
                "未确认",
                "投影告警",
                SEND_HISTORY_DROPPED_ALERT,
            ] {
                assert!(
                    !text.contains(forbidden),
                    "unexpected {forbidden:?}: {text}"
                );
            }
            click_history_close(&mut ctx, &mut target, &mut app);
            assert!(
                app.history.is_empty(),
                "closing only hides locally, never clears history"
            );
        }
    }

    #[test]
    fn offscreen_real_tones_show_exact_text_labels_bounds_and_never_leak_device() {
        let base = Instant::now();
        let mut history = SendHistory::new();
        history.observe_notice(&verified(7, 1, SECRET_DEVICE), base);
        history.observe_notice(
            &rejected(7, 2, "192.168.9.9:5740/private/serial"),
            base + Duration::from_millis(100),
        );
        // Third record first gets a green Verified then is corrected to neutral:
        // only one green success text may remain on screen (the uncorrected #1).
        history.observe_notice(
            &verified(7, 3, "/private/source/path/secret.bin"),
            base + Duration::from_millis(200),
        );
        history.observe_notice(
            &neutral_loss(7, 3, "/private/source/path/secret.bin"),
            base + Duration::from_millis(300),
        );
        assert_eq!(history.len(), 3);
        for dark in [false, true] {
            let (mut ctx, target, mut app) = setup_history(history.clone(), dark, 560.0, 480.0);
            let mut target = target;
            let first = ctx.frame(&mut target, &mut app);
            assert_eq!(first.title.as_deref(), Some(SEND_HISTORY_WINDOW_TITLE));
            assert!(app.actions.is_empty());
            let text = history_text(&ctx);
            assert!(text.contains(VERIFIED_TEXT), "{text}");
            assert_eq!(
                text.matches(VERIFIED_TEXT).count(),
                1,
                "corrected record must not retain old success text: {text}"
            );
            assert_eq!(text.matches(PEER_REJECTED_TEXT).count(), 1, "{text}");
            assert_eq!(text.matches(LOSS_TEXT).count(), 1, "{text}");
            assert_eq!(
                exact_label_count(&ctx, "已验证"),
                1,
                "only the uncorrected Verified row is green-labelled: {text}"
            );
            assert_eq!(exact_label_count(&ctx, "失败"), 1, "{text}");
            assert_eq!(
                exact_label_count(&ctx, "投影告警"),
                1,
                "neutral StreamLoss correction is a non-terminal projection warning: {text}"
            );
            assert_eq!(
                exact_label_count(&ctx, "未确认"),
                0,
                "a projection warning is not shown as a terminal unconfirmed verdict: {text}"
            );
            assert!(
                text.contains(LOSS_TEXT),
                "warning keeps the original notice.text verbatim: {text}"
            );
            assert!(text.contains("共 3 条"), "{text}");
            assert!(text.contains("已更正 1 次"), "{text}");
            // Internal opaque device keys/addresses/paths are never rendered.
            for secret in [
                "R5CT-SECRET-SERIAL",
                "192.168.3.117",
                "192.168.9.9",
                "/private/source/path",
                "secret.bin",
                "5740",
            ] {
                assert!(
                    !text.contains(secret),
                    "rendered history leaked {secret}: {text}"
                );
            }
            // The model retains exact device keys only internally for matching.
            let internal_devices: Vec<&str> = history
                .entries_newest()
                .map(|entry| entry.device.as_str())
                .collect();
            assert!(internal_devices.contains(&SECRET_DEVICE));
            click_history_close(&mut ctx, &mut target, &mut app);
            assert_eq!(
                app.history.len(),
                3,
                "local close never drops stored history"
            );
        }
    }

    #[test]
    fn offscreen_ring_overflow_and_outbox_drop_warning_stay_neutral_and_bounded() {
        let base = Instant::now();
        let mut history = SendHistory::with_capacity(3);
        history.note_outbox_dropped(2);
        let items: [(&'static str, SendNoticeTone); 5] = [
            (PEER_REJECTED_TEXT, SendNoticeTone::Failure),
            (LOSS_TEXT, SendNoticeTone::Neutral),
            (LOCAL_FAILURE_TEXT, SendNoticeTone::Failure),
            (INTEGRITY_TEXT, SendNoticeTone::Neutral),
            (GENERATION_ENDED_TEXT, SendNoticeTone::Neutral),
        ];
        for (index, (text, tone)) in items.iter().enumerate() {
            history.observe_notice(
                &notice(3, index as u64 + 1, "dev-ring", *tone, text),
                base + Duration::from_millis(index as u64 * 10),
            );
        }
        assert_eq!(history.len(), 3);
        assert_eq!(history.dropped_oldest(), 2);
        assert_eq!(history.outbox_dropped(), 2);
        let (mut ctx, mut target, mut app) = setup_history(history.clone(), false, 460.0, 360.0);
        ctx.frame(&mut target, &mut app);
        let text = history_text(&ctx);
        // Latest three records and their real texts/labels remain visible.
        assert!(text.contains(LOCAL_FAILURE_TEXT), "{text}");
        assert!(text.contains(INTEGRITY_TEXT), "{text}");
        assert!(text.contains(GENERATION_ENDED_TEXT), "{text}");
        assert!(
            !text.contains(PEER_REJECTED_TEXT),
            "oldest evicted failure text gone: {text}"
        );
        assert!(
            !text.contains(LOSS_TEXT),
            "oldest evicted neutral text gone: {text}"
        );
        assert!(text.contains("共 3 条"), "{text}");
        assert!(text.contains("已移除旧记录 2 条"), "{text}");
        let alert = format!("{}（2 条）", SEND_HISTORY_DROPPED_ALERT);
        assert!(text.contains(&alert), "{text}");
        assert!(text.contains("失败") && text.contains("未确认"), "{text}");
        assert_eq!(
            exact_label_count(&ctx, "投影告警"),
            1,
            "StreamIntegrity row is a non-terminal projection warning: {text}"
        );
        assert_eq!(
            exact_label_count(&ctx, "未确认"),
            1,
            "only GenerationEnded is a terminal neutral: {text}"
        );
        assert_eq!(exact_label_count(&ctx, "失败"), 1, "{text}");
        for forbidden in ["已完成", "发送完成", "成功", "已发送"] {
            assert!(
                !text.contains(forbidden),
                "bounded/warning view must stay neutral: {text}"
            );
        }
        // A later normal real notice remains visible and never clears the warning.
        app.history.observe_notice(
            &verified(3, 99, "dev-ring"),
            base + Duration::from_millis(500),
        );
        ctx.frame(&mut target, &mut app);
        let updated = history_text(&ctx);
        assert!(updated.contains(VERIFIED_TEXT), "{updated}");
        assert!(updated.contains("已验证"), "{updated}");
        assert!(
            updated.contains(&alert),
            "drop warning stays sticky: {updated}"
        );
        assert!(updated.contains("已移除旧记录 3 条"), "{updated}");
        assert!(updated.contains("共 3 条"), "{updated}");
        assert_eq!(app.history.len(), 3);
        assert_eq!(app.history.dropped_oldest(), 3);
        assert_eq!(app.history.outbox_dropped(), 2);
        assert!(
            app.actions.is_empty(),
            "rendering never emits control/close intents"
        );
    }

    #[test]
    fn projection_warning_flag_tracks_real_send_notice_termination_for_every_state() {
        let cases: [(SendReceiptState, SendNoticeTone, bool); 10] = [
            (
                SendReceiptState::Finished(Outcome::Verified),
                SendNoticeTone::Verified,
                false,
            ),
            (
                SendReceiptState::Finished(Outcome::PeerRejected),
                SendNoticeTone::Failure,
                false,
            ),
            (
                SendReceiptState::Finished(Outcome::VerificationFailed),
                SendNoticeTone::Failure,
                false,
            ),
            (
                SendReceiptState::Finished(Outcome::LocalFailure),
                SendNoticeTone::Failure,
                false,
            ),
            (
                SendReceiptState::Finished(Outcome::Interrupted),
                SendNoticeTone::Neutral,
                false,
            ),
            (
                SendReceiptState::Finished(Outcome::Unconfirmed),
                SendNoticeTone::Neutral,
                false,
            ),
            (
                SendReceiptState::Uncertain(SendUncertainReason::StreamLoss),
                SendNoticeTone::Neutral,
                true,
            ),
            (
                SendReceiptState::Uncertain(SendUncertainReason::StreamIntegrity),
                SendNoticeTone::Neutral,
                true,
            ),
            (
                SendReceiptState::Uncertain(SendUncertainReason::CapacityExceeded),
                SendNoticeTone::Neutral,
                true,
            ),
            (
                SendReceiptState::Uncertain(SendUncertainReason::GenerationEnded),
                SendNoticeTone::Neutral,
                false,
            ),
        ];
        let base = Instant::now();
        let mut history = SendHistory::new();
        for (index, (state, expected_tone, expected_warning)) in cases.into_iter().enumerate() {
            let operation = index as u64 + 1;
            let real = projected_notice(operation, state);
            assert_eq!(real.tone, expected_tone, "{state:?}");
            assert_eq!(history.len(), index, "{state:?}");
            assert_eq!(
                history.observe_notice(&real, base + Duration::from_millis(operation * 10)),
                SendHistoryChange::Inserted { seq: operation },
                "{state:?}"
            );
            assert_eq!(history.len(), index + 1, "{state:?}");
            let entry = history.entries_newest().next().unwrap();
            assert_eq!(entry.seq, operation, "{state:?}");
            assert_eq!(entry.tone, real.tone, "{state:?}");
            assert_eq!(entry.text, real.text, "{state:?}");
            assert_eq!(entry.revisions, 1, "{state:?}");
            assert_eq!(
                entry.projection_warning, expected_warning,
                "{state:?}: only non-terminal neutral projection warnings are flagged"
            );
            if expected_warning {
                assert_eq!(entry.tone, SendNoticeTone::Neutral, "{state:?}");
                assert!(
                    entry.text.contains("未确认"),
                    "warning keeps the original notice.text verbatim: {state:?}"
                );
            }
        }
        assert_eq!(
            history
                .entries_newest()
                .map(|entry| entry.tone)
                .collect::<Vec<_>>(),
            vec![
                SendNoticeTone::Neutral,
                SendNoticeTone::Neutral,
                SendNoticeTone::Neutral,
                SendNoticeTone::Neutral,
                SendNoticeTone::Neutral,
                SendNoticeTone::Neutral,
                SendNoticeTone::Failure,
                SendNoticeTone::Failure,
                SendNoticeTone::Failure,
                SendNoticeTone::Verified,
            ],
            "display metadata never rewrites the authoritative tones"
        );
        let warnings: Vec<&str> = history
            .entries_newest()
            .filter(|entry| entry.projection_warning)
            .map(|entry| entry.text)
            .collect();
        assert_eq!(
            warnings,
            vec![
                "发送结果未确认 · 跟踪设备数超出上限",
                INTEGRITY_TEXT,
                LOSS_TEXT,
            ],
            "exactly StreamLoss, StreamIntegrity and CapacityExceeded are flagged"
        );
        let terminal_neutrals: Vec<&str> = history
            .entries_newest()
            .filter(|entry| entry.tone == SendNoticeTone::Neutral && !entry.projection_warning)
            .map(|entry| entry.text)
            .collect();
        assert_eq!(
            terminal_neutrals,
            vec![
                GENERATION_ENDED_TEXT,
                "发送结果未确认 · 未取得手机可信校验结论",
                "发送已中断 · 未确认手机是否收到",
            ],
            "Interrupted, Unconfirmed and GenerationEnded stay terminal neutral"
        );
    }

    #[test]
    fn same_key_projection_warning_clears_on_real_verified_and_returns_on_real_warning() {
        let base = Instant::now();
        let mut history = SendHistory::new();
        let loss = projected_notice(
            41,
            SendReceiptState::Uncertain(SendUncertainReason::StreamLoss),
        );
        assert_eq!(loss.tone, SendNoticeTone::Neutral);
        assert_eq!(loss.text, LOSS_TEXT);
        assert_eq!(
            history.observe_notice(&loss, base),
            SendHistoryChange::Inserted { seq: 1 }
        );
        let entry = history.entries_newest().next().unwrap();
        assert_eq!(entry.seq, 1);
        assert_eq!(entry.text, LOSS_TEXT);
        assert!(entry.projection_warning);
        assert_eq!(entry.revisions, 1);

        // A real finished Verified notice corrects the same key: the warning
        // flag is cleared, the stable seq and revision counter are preserved.
        let verified_at = base + Duration::from_millis(100);
        let real_verified = projected_notice(41, SendReceiptState::Finished(Outcome::Verified));
        assert_eq!(real_verified.tone, SendNoticeTone::Verified);
        assert_eq!(
            history.observe_notice(&real_verified, verified_at),
            SendHistoryChange::Corrected { seq: 1 }
        );
        assert_eq!(history.len(), 1, "correction never appends a duplicate");
        let entry = history.entries_newest().next().unwrap();
        assert_eq!(entry.seq, 1, "stable local sequence survives correction");
        assert_eq!(entry.tone, SendNoticeTone::Verified);
        assert_eq!(entry.text, VERIFIED_TEXT);
        assert!(
            !entry.projection_warning,
            "real Verified must clear the earlier projection warning"
        );
        assert_eq!(entry.revisions, 2);
        assert_eq!(entry.observed_at, verified_at);
        assert!(
            history.entries_newest().all(|entry| entry.text != LOSS_TEXT
                && entry.tone != SendNoticeTone::Neutral
                && !entry.projection_warning),
            "old warning text/tone/flag must not linger after real Verified"
        );

        // The outbox may later correct a real terminal result into a neutral
        // projection-integrity warning: it is displayed as a warning again.
        let warn_again_at = base + Duration::from_millis(200);
        let integrity = projected_notice(
            41,
            SendReceiptState::Uncertain(SendUncertainReason::StreamIntegrity),
        );
        assert_eq!(integrity.tone, SendNoticeTone::Neutral);
        assert_eq!(
            history.observe_notice(&integrity, warn_again_at),
            SendHistoryChange::Corrected { seq: 1 }
        );
        assert_eq!(history.len(), 1);
        let entry = history.entries_newest().next().unwrap();
        assert_eq!(entry.seq, 1);
        assert_eq!(entry.tone, SendNoticeTone::Neutral);
        assert_eq!(entry.text, INTEGRITY_TEXT);
        assert!(entry.projection_warning);
        assert_eq!(entry.revisions, 3);
        assert_eq!(entry.observed_at, warn_again_at);
        assert!(
            history
                .entries_newest()
                .all(|entry| entry.text != VERIFIED_TEXT && entry.tone != SendNoticeTone::Verified),
            "old success text/tone must not linger after the real neutral warning"
        );

        // A later genuine lifecycle-confirmed GenerationEnded is terminal:
        // the warning flag clears again with the same stable seq.
        let ended_at = base + Duration::from_millis(300);
        let ended = projected_notice(
            41,
            SendReceiptState::Uncertain(SendUncertainReason::GenerationEnded),
        );
        assert_eq!(ended.tone, SendNoticeTone::Neutral);
        assert_eq!(
            history.observe_notice(&ended, ended_at),
            SendHistoryChange::Corrected { seq: 1 }
        );
        assert_eq!(history.len(), 1);
        let entry = history.entries_newest().next().unwrap();
        assert_eq!(entry.seq, 1);
        assert_eq!(entry.tone, SendNoticeTone::Neutral);
        assert_eq!(entry.text, GENERATION_ENDED_TEXT);
        assert!(
            !entry.projection_warning,
            "GenerationEnded is a terminal neutral, not a projection warning"
        );
        assert_eq!(entry.revisions, 4);
        assert_eq!(entry.observed_at, ended_at);
        assert!(
            history
                .entries_newest()
                .all(|entry| entry.text != INTEGRITY_TEXT
                    && entry.text != VERIFIED_TEXT
                    && entry.text != LOSS_TEXT),
            "only the latest real notice remains for the key"
        );
    }

    #[test]
    fn offscreen_projection_warnings_use_distinct_badge_from_terminal_unconfirmed_and_success() {
        let base = Instant::now();
        let mut history = SendHistory::new();
        let real_notices = [
            projected_notice(1, SendReceiptState::Finished(Outcome::Verified)),
            projected_notice(2, SendReceiptState::Finished(Outcome::PeerRejected)),
            projected_notice(
                3,
                SendReceiptState::Uncertain(SendUncertainReason::StreamLoss),
            ),
            projected_notice(
                4,
                SendReceiptState::Uncertain(SendUncertainReason::CapacityExceeded),
            ),
            projected_notice(
                5,
                SendReceiptState::Uncertain(SendUncertainReason::StreamIntegrity),
            ),
            projected_notice(6, SendReceiptState::Finished(Outcome::Unconfirmed)),
            projected_notice(
                7,
                SendReceiptState::Uncertain(SendUncertainReason::GenerationEnded),
            ),
            projected_notice(8, SendReceiptState::Finished(Outcome::Interrupted)),
        ];
        for (index, item) in real_notices.iter().enumerate() {
            assert_eq!(
                history.observe_notice(item, base + Duration::from_millis(index as u64 * 10)),
                SendHistoryChange::Inserted {
                    seq: index as u64 + 1
                }
            );
        }
        assert_eq!(history.len(), real_notices.len());
        for dark in [false, true] {
            // Minimum allowed width 460: long texts and badges must all remain
            // present in the accessible read-only view without horizontal loss.
            let (mut ctx, mut target, mut app) = setup_history(history.clone(), dark, 460.0, 960.0);
            let frame = ctx.frame(&mut target, &mut app);
            assert_eq!(frame.title.as_deref(), Some(SEND_HISTORY_WINDOW_TITLE));
            assert!(app.actions.is_empty(), "rendering never emits an action");
            let text = history_text(&ctx);
            for item in &real_notices {
                assert_eq!(
                    text.matches(item.text).count(),
                    1,
                    "every original notice.text stays verbatim and visible (dark={dark}): {text}"
                );
            }
            assert_eq!(
                exact_label_count(&ctx, "投影告警"),
                3,
                "StreamLoss, CapacityExceeded and StreamIntegrity get the warning badge, not 未确认: {text}"
            );
            assert_eq!(
                exact_label_count(&ctx, "未确认"),
                3,
                "only Interrupted, Unconfirmed and GenerationEnded keep the terminal badge: {text}"
            );
            assert_eq!(
                exact_label_count(&ctx, "已验证"),
                1,
                "real Verified still shows the success badge: {text}"
            );
            assert_eq!(
                exact_label_count(&ctx, "失败"),
                1,
                "real Failure still shows the failure badge: {text}"
            );
            assert_eq!(
                exact_label_count(&ctx, SEND_HISTORY_PROJECTION_WARNING_LABEL),
                3,
                "{text}"
            );
            assert!(
                text.contains("发送结果未确认 · 跟踪设备数超出上限"),
                "CapacityExceeded original wording is kept: {text}"
            );
            assert!(text.contains(&format!("共 {} 条", history.len())), "{text}");
            for forbidden in [
                "只读 · 仅本机内存",
                "最多保留",
                "重启后清空",
                "尚无已收到",
                "发送结束后",
            ] {
                assert!(
                    !text.contains(forbidden),
                    "removed long prose {forbidden:?}: {text}"
                );
            }
            assert!(
                !text.contains("已更正"),
                "no synthetic corrections were invented here: {text}"
            );
            click_history_close(&mut ctx, &mut target, &mut app);
            assert_eq!(
                app.history.len(),
                real_notices.len(),
                "local close only hides the view and never drops stored history"
            );
            assert_eq!(app.history.outbox_dropped(), 0);
        }
    }

    #[test]
    fn source_paths_attach_by_exact_round_and_survive_real_corrections_only() {
        let base = Instant::now();
        let mut history = SendHistory::new();
        let sent = vec![
            r"C:\Users\owner\Documents\报告 2026.txt".to_owned(),
            r"C:\Users\owner\Pictures\相册".to_owned(),
        ];
        history.observe_source_paths(9, 4, "dev-a", &sent);
        history.observe_notice(&verified(9, 4, "dev-a"), base);
        let (entry_seq, entry_paths) = {
            let entry = history.entries_newest().next().unwrap();
            (entry.seq, entry.source_paths.clone())
        };
        assert_eq!(entry_paths, sent);
        assert_eq!(
            history.source_paths_for_seq(entry_seq),
            Some(sent.as_slice())
        );
        // Same operation number on another device or a different operation
        // never inherits these local paths.
        history.observe_notice(&verified(9, 4, "dev-b"), base + Duration::from_millis(1));
        history.observe_notice(&verified(9, 5, "dev-a"), base + Duration::from_millis(2));
        for unrelated in history.entries_newest().take(2) {
            assert!(unrelated.source_paths.is_empty());
        }
        // A real correction keeps the display-only paths attached to the same
        // record and never changes the authoritative tone/text.
        history.observe_notice(
            &neutral_loss(9, 4, "dev-a"),
            base + Duration::from_millis(3),
        );
        let corrected = history
            .entries_newest()
            .find(|entry| entry.device == "dev-a" && entry.generation == 9 && entry.operation == 4)
            .unwrap();
        assert_eq!(corrected.source_paths, sent);
        assert_eq!(corrected.text, LOSS_TEXT);
        assert_eq!(corrected.seq, entry_seq);

        // Paths arriving after the notice in the same poll still attach to the
        // already stored record without adding, reordering or correcting it.
        let len_before = history.len();
        let late = vec![r"D:\素材\移动后的文件.bin".to_owned()];
        history.observe_source_paths(9, 5, "dev-a", &late);
        assert_eq!(history.len(), len_before);
        let updated = history
            .entries_newest()
            .find(|entry| entry.device == "dev-a" && entry.operation == 5)
            .unwrap();
        assert_eq!(updated.source_paths, late);
        assert_eq!(updated.text, VERIFIED_TEXT);
    }

    #[test]
    fn offscreen_each_record_has_local_open_location_button_and_paths_are_never_rendered() {
        let base = Instant::now();
        let mut history = SendHistory::new();
        let secret = r"C:\private\source\folder\secret.bin";
        history.observe_source_paths(4, 1, "dev-a", &[secret.to_owned()]);
        history.observe_notice(&verified(4, 1, "dev-a"), base);
        history.observe_notice(&rejected(4, 2, "dev-b"), base + Duration::from_millis(25));
        let newest_seq = history.entries_newest().next().unwrap().seq;
        let older_seq = history.entries_newest().nth(1).unwrap().seq;
        for dark in [false, true] {
            let (mut ctx, mut target, mut app) = setup_history(history.clone(), dark, 560.0, 480.0);
            let first = ctx.frame(&mut target, &mut app);
            assert_eq!(first.title.as_deref(), Some(SEND_HISTORY_WINDOW_TITLE));
            assert!(app.actions.is_empty(), "rendering must emit no action");
            let text = history_text(&ctx);
            assert_eq!(
                exact_label_count(&ctx, "打开文件位置"),
                2,
                "one reveal button per retained record: {text}"
            );
            for private in ["private", "secret.bin", r"C:\private"] {
                assert!(
                    !text.contains(private),
                    "source path leaked as text: {text}"
                );
            }

            let tree = ctx.accessibility();
            let buttons: Vec<(f32, f32)> = tree
                .nodes
                .iter()
                .filter(|(_, node)| {
                    node.role() == cpui::accesskit::Role::Button
                        && node.label() == Some("打开文件位置")
                })
                .filter_map(|(_, node)| node.bounds())
                .map(|bounds| {
                    (
                        ((bounds.x0 + bounds.x1) / 2.0) as f32,
                        ((bounds.y0 + bounds.y1) / 2.0) as f32,
                    )
                })
                .collect();
            assert_eq!(buttons.len(), 2, "both reveal buttons must be accessible");
            let (x, y) = buttons[0];
            app.actions.clear();
            ctx.input.pointer = Some((x, y));
            ctx.input.pressed = true;
            ctx.input.down = true;
            ctx.frame(&mut target, &mut app);
            assert!(app.actions.is_empty(), "press alone never opens or closes");
            ctx.input.released = true;
            ctx.input.down = false;
            ctx.frame(&mut target, &mut app);
            ctx.input.pointer = None;
            ctx.input.released = false;
            ctx.frame(&mut target, &mut app);
            assert_eq!(
                app.actions,
                vec![SendHistoryUiAction::OpenLocation { seq: newest_seq }],
                "newest record's button targets its stable record number"
            );
            assert_ne!(newest_seq, older_seq);
            app.actions.clear();
            ctx.frame(&mut target, &mut app);
            assert!(app.actions.is_empty(), "reveal emits no persistent action");
            click_history_close(&mut ctx, &mut target, &mut app);
            assert_eq!(app.history.len(), 2);
        }
    }
}
