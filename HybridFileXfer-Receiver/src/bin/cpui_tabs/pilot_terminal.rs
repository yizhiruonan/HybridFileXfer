//! In-memory read-only log tab for the CPUI main window.
//!
//! The log view is a bounded ring of display lines fed only by:
//! * in-process log records emitted by `hfx_receiver::log` during this run
//!   (a bounded non-blocking subscription installed by the CPUI host; no log
//!   file, config, history or directory is ever opened or read here), and
//! * real CPUI host events handed in directly by `PilotApp` (authoritative
//!   SendNotice tones and critical host prompts).
//!
//! Nothing in this module talks to the engine, control flags, pending queue,
//! network, files or disk logs. `TerminalModel::new` starts empty: no sample
//! or fixture line is ever shown as real data. Clearing only empties this
//! in-memory view for the current process.

use std::collections::VecDeque;
use std::sync::mpsc::Receiver;

use cpui::{Color, Scrollbar, Style, Ui};
use hfx_receiver::log::{LogLevel, LogRecord};

use super::transfer::TransferTheme;

/// Hard cap on retained terminal lines (oldest lines are evicted first).
pub(super) const MAX_TERMINAL_ENTRIES: usize = 512;
/// Per-entry text byte cap. Longer real lines are truncated with a visible
/// suffix so a single huge message can never grow the ring without bound.
pub(super) const MAX_TERMINAL_ENTRY_BYTES: usize = 2048;
const MAX_TERMINAL_TIME_BYTES: usize = 32;
/// Capacity of the bounded non-blocking log feed installed by `launch`.
pub(super) const TERMINAL_FEED_CAPACITY: usize = 1024;
pub(super) const TERMINAL_TRUNCATED_SUFFIX: &str = "…（已截断）";

pub(super) const TERMINAL_CLEAR_LABEL: &str = "清空";
/// Prefix of the plain mirror line `PilotApp` writes for each authoritative
/// notice. The terminal already receives those notices directly with their
/// real Verified/Failure/Neutral tone colors, so this one mirror line is
/// skipped there to avoid showing each notice twice; the file/console log and
/// every other runtime line are untouched.
pub(super) const SEND_AUTHORITY_MIRROR_PREFIX: &str = "CPUI 发送权威通知 ";

/// Display severity of one terminal line. Only an authoritative Verified
/// SendNotice maps to `Success`; warnings and failures never do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TerminalLevel {
    Debug,
    Info,
    Success,
    Warn,
    Error,
}

impl TerminalLevel {
    pub(super) fn from_log_level(level: LogLevel) -> Self {
        match level {
            LogLevel::Debug => Self::Debug,
            LogLevel::Info => Self::Info,
            LogLevel::Warn => Self::Warn,
            LogLevel::Error => Self::Error,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Debug => "调试",
            Self::Info => "信息",
            Self::Success => "成功",
            Self::Warn => "警告",
            Self::Error => "错误",
        }
    }
}

/// One retained display line. `seq` is a stable local insertion number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TerminalEntry {
    pub seq: u64,
    pub time: String,
    pub level: TerminalLevel,
    pub text: String,
}

/// Bounded in-memory terminal log ring. Display-only; never persisted.
#[derive(Clone, Debug)]
pub(super) struct TerminalModel {
    entries: VecDeque<TerminalEntry>,
    capacity: usize,
    next_seq: u64,
    dropped_oldest: u64,
}

impl TerminalModel {
    pub(super) fn new() -> Self {
        Self::with_capacity(MAX_TERMINAL_ENTRIES)
    }

    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            capacity: capacity.max(1),
            next_seq: 1,
            dropped_oldest: 0,
        }
    }

    pub(super) fn capacity(&self) -> usize {
        self.capacity
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Cumulative lines evicted by the ring since creation or the last clear.
    pub(super) fn dropped_oldest(&self) -> u64 {
        self.dropped_oldest
    }

    /// Oldest to newest (the reading order of a terminal).
    pub(super) fn entries(&self) -> impl Iterator<Item = &TerminalEntry> + '_ {
        self.entries.iter()
    }

    /// Append one display line with an explicit timestamp. Returns its seq.
    pub(super) fn push_at(
        &mut self,
        time: impl Into<String>,
        level: TerminalLevel,
        text: impl Into<String>,
    ) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if self.entries.len() >= self.capacity {
            let _ = self.entries.pop_front();
            self.dropped_oldest = self.dropped_oldest.saturating_add(1);
        }
        let time = bounded_time(time.into());
        let text = bounded_text(&text.into());
        self.entries.push_back(TerminalEntry {
            seq,
            time,
            level,
            text,
        });
        seq
    }

    /// Append one CPUI host event stamped with the current local clock.
    pub(super) fn push_event(&mut self, level: TerminalLevel, text: impl Into<String>) -> u64 {
        let time = local_hms();
        self.push_at(time, level, text)
    }

    /// Append one real in-process log record (same timestamp/level/message).
    pub(super) fn push_log(&mut self, record: &LogRecord) -> u64 {
        self.push_at(
            record.local_time.as_str(),
            TerminalLevel::from_log_level(record.level),
            record.message.as_str(),
        )
    }

    /// Local, in-memory clear only. Does not touch disk logs or any host state.
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.dropped_oldest = 0;
    }
}

impl Default for TerminalModel {
    fn default() -> Self {
        Self::new()
    }
}

pub(super) fn local_hms() -> String {
    hfx_receiver::util::timestamps().0
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    if index >= text.len() {
        return text.len();
    }
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn bounded_time(time: String) -> String {
    if time.len() <= MAX_TERMINAL_TIME_BYTES {
        return time;
    }
    let end = floor_char_boundary(&time, MAX_TERMINAL_TIME_BYTES);
    time[..end].to_owned()
}

fn bounded_text(raw: &str) -> String {
    if raw.len() <= MAX_TERMINAL_ENTRY_BYTES {
        return raw.to_owned();
    }
    let budget = MAX_TERMINAL_ENTRY_BYTES.saturating_sub(TERMINAL_TRUNCATED_SUFFIX.len());
    let end = floor_char_boundary(raw, budget);
    let mut text = String::with_capacity(end + TERMINAL_TRUNCATED_SUFFIX.len());
    text.push_str(&raw[..end]);
    text.push_str(TERMINAL_TRUNCATED_SUFFIX);
    text
}

/// Receiver end of the bounded in-process log subscription installed at launch.
pub(super) struct TerminalFeed {
    receiver: Receiver<LogRecord>,
}

impl TerminalFeed {
    pub(super) fn new(receiver: Receiver<LogRecord>) -> Self {
        Self { receiver }
    }

    /// Non-blocking drain of every queued record into the bounded ring.
    /// Returns how many display lines were appended.
    pub(super) fn drain(&self, terminal: &mut TerminalModel) -> usize {
        let mut appended = 0usize;
        while let Ok(record) = self.receiver.try_recv() {
            if record.message.starts_with(SEND_AUTHORITY_MIRROR_PREFIX) {
                continue;
            }
            terminal.push_log(&record);
            appended += 1;
        }
        appended
    }
}

/// Theme tokens for the terminal surface in both light and dark modes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TerminalPalette {
    pub page: Color,
    pub panel: Color,
    pub border: Color,
    pub title: Color,
    pub muted: Color,
    pub debug: Color,
    pub info: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
}

impl TerminalPalette {
    pub(super) fn for_dark(dark: bool) -> Self {
        let theme = TransferTheme::for_dark(dark);
        if dark {
            Self {
                page: Color::hex(0x202020),
                panel: Color::hex(0x1B1B1B),
                border: Color::hex(0x3A3A3A),
                title: theme.text,
                muted: theme.text_2,
                // 0x8A8A8A on #1B1B1B is ~4.99:1 for normal-size log text.
                debug: theme.text_3,
                info: Color::hex(0xE8E8E8),
                success: theme.success,
                warning: theme.warning,
                danger: theme.danger,
            }
        } else {
            Self {
                page: Color::hex(0xF3F3F3),
                panel: Color::hex(0xFCFCFC),
                border: Color::hex(0xDADADA),
                title: theme.text,
                muted: theme.text_2,
                // #6B6B6B on the light panel #FCFCFC is ~5.19:1; the older
                // text_3 (#8A8A8A) was only ~3.36:1 for 12px debug lines.
                debug: Color::hex(0x6B6B6B),
                info: theme.text,
                success: theme.success,
                warning: theme.warning,
                danger: theme.danger,
            }
        }
    }

    pub(super) fn level_color(&self, level: TerminalLevel) -> Color {
        match level {
            TerminalLevel::Debug => self.debug,
            TerminalLevel::Info => self.info,
            TerminalLevel::Success => self.success,
            TerminalLevel::Warn => self.warning,
            TerminalLevel::Error => self.danger,
        }
    }
}

/// The only UI output of the terminal tab: a local in-memory clear request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TerminalAction {
    Clear,
}

/// Draw the read-only terminal page inside the main window body. `model` is
/// mutated only by the host; this view reports at most one typed local intent.
pub(super) fn show(ui: &mut Ui<'_>, model: &TerminalModel, dark: bool) -> Option<TerminalAction> {
    let palette = TerminalPalette::for_dark(dark);
    let mut action = None;
    ui.container(Style::column().w_fill().h_fill().bg(palette.page))
        .children(|ui| {
            ui.container(Style::column().w_fill().h_fill().p(12.0).gap(8.0))
                .children(|ui| {
                    ui.container(Style::row().w_fill().items_center().gap(8.0))
                        .children(|ui| {
                            let mut summary = format!("共 {} 条", model.len());
                            if model.dropped_oldest() > 0 {
                                summary.push_str(&format!(
                                    " · 已移除旧 {} 条",
                                    model.dropped_oldest()
                                ));
                            }
                            ui.text(summary)
                                .text_size(11.0)
                                .line_height(16.0)
                                .text_color(palette.muted)
                                .truncate()
                                .w_fill();
                            if ui
                                .button(TERMINAL_CLEAR_LABEL)
                                .outline()
                                .small()
                                .disabled(model.is_empty())
                                .clicked()
                            {
                                action = Some(TerminalAction::Clear);
                            }
                        });

                    ui.container(
                        Style::column()
                            .w_fill()
                            .h_fill()
                            .rounded(8.0)
                            .border(1, palette.border)
                            .bg(palette.panel),
                    )
                    .children(|ui| {
                        if !model.is_empty() {
                            ui.container(
                                Style::column()
                                    .w_fill()
                                    .h_fill()
                                    .pl(12.0)
                                    .pr(8.0)
                                    .pt(8.0)
                                    .pb(8.0),
                            )
                            .children(|ui| {
                                ui.scroll()
                                    .w_fill()
                                    .h_fill()
                                    .stick_to_end()
                                    .scrollbar(Scrollbar::Auto)
                                    .scrollbar_gutter()
                                    .children(|ui| {
                                        ui.container(Style::column().w_fill().gap(2.0)).children(
                                            |ui| {
                                                for entry in model.entries() {
                                                    let line = format!(
                                                        "{:<12}  [{}]  {}",
                                                        entry.time,
                                                        entry.level.label(),
                                                        entry.text
                                                    );
                                                    ui.text(line)
                                                        .mono()
                                                        .text_size(12.0)
                                                        .line_height(18.0)
                                                        .text_color(
                                                            palette.level_color(entry.level),
                                                        )
                                                        .selectable()
                                                        .w_fill();
                                                }
                                            },
                                        );
                                    });
                            });
                        }
                    });
                });
        });
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, Offscreen, Theme};

    fn record(level: LogLevel, time: &str, message: &str) -> LogRecord {
        LogRecord {
            level,
            local_time: time.to_owned(),
            message: message.to_owned(),
        }
    }

    #[test]
    fn ring_is_bounded_evicts_oldest_and_clear_only_empties_memory() {
        let mut model = TerminalModel::with_capacity(3);
        assert!(model.is_empty());
        for index in 0..5u64 {
            let seq = model.push_at(
                format!("10:00:0{index}.000"),
                TerminalLevel::Info,
                format!("合成行 {index}"),
            );
            assert_eq!(seq, index + 1);
        }
        assert_eq!(model.len(), 3);
        assert_eq!(model.capacity(), 3);
        assert_eq!(model.dropped_oldest(), 2);
        let texts: Vec<&str> = model.entries().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, vec!["合成行 2", "合成行 3", "合成行 4"]);
        let seqs: Vec<u64> = model.entries().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![3, 4, 5]);

        model.clear();
        assert!(model.is_empty());
        assert_eq!(model.dropped_oldest(), 0);
        assert_eq!(model.capacity(), 3, "clear keeps the same hard bound");
        assert_eq!(
            model.push_at("10:00:09.000", TerminalLevel::Warn, "清空后的合成行"),
            6
        );
        assert_eq!(model.len(), 1);
        assert_eq!(model.dropped_oldest(), 0);
    }

    #[test]
    fn default_ring_uses_the_hard_bound_and_long_text_is_truncated_safely() {
        let mut model = TerminalModel::default();
        assert_eq!(model.capacity(), MAX_TERMINAL_ENTRIES);
        assert_eq!(model.capacity(), 512);
        let huge = "合成长行甲".repeat(MAX_TERMINAL_ENTRY_BYTES);
        model.push_at("  ".repeat(40), TerminalLevel::Warn, huge.as_str());
        let entry = model.entries().next().expect("one bounded entry");
        assert!(entry.text.len() <= MAX_TERMINAL_ENTRY_BYTES);
        assert!(entry.text.ends_with(TERMINAL_TRUNCATED_SUFFIX));
        assert!(entry.text.starts_with("合成长行甲"));
        assert!(entry.time.len() <= MAX_TERMINAL_TIME_BYTES);
        assert!(std::str::from_utf8(entry.text.as_bytes()).is_ok());

        let exact = "乙".repeat(MAX_TERMINAL_ENTRY_BYTES / "乙".len());
        let mut exact_model = TerminalModel::new();
        exact_model.push_at("10:00:00.000", TerminalLevel::Info, exact.as_str());
        assert_eq!(exact_model.entries().next().unwrap().text, exact);
    }

    #[test]
    fn log_levels_map_one_to_one_and_never_become_success() {
        let cases = [
            (LogLevel::Debug, TerminalLevel::Debug, "调试"),
            (LogLevel::Info, TerminalLevel::Info, "信息"),
            (LogLevel::Warn, TerminalLevel::Warn, "警告"),
            (LogLevel::Error, TerminalLevel::Error, "错误"),
        ];
        for (log_level, expected, label) in cases {
            assert_eq!(TerminalLevel::from_log_level(log_level), expected);
            assert_eq!(expected.label(), label);
            assert_ne!(expected, TerminalLevel::Success);
        }
        assert_eq!(TerminalLevel::Success.label(), "成功");
        let mut model = TerminalModel::new();
        model.push_log(&record(LogLevel::Error, "11:22:33.444", "合成错误行"));
        let entry = model.entries().next().unwrap();
        assert_eq!(entry.time, "11:22:33.444");
        assert_eq!(entry.level, TerminalLevel::Error);
        assert_eq!(entry.text, "合成错误行");
        let _ = record(LogLevel::Info, "", "");
    }

    #[test]
    fn feed_drains_in_order_and_skips_only_the_plain_authority_mirror() {
        let (tx, rx) = std::sync::mpsc::sync_channel(8);
        let feed = TerminalFeed::new(rx);
        tx.send(record(LogLevel::Info, "12:00:00.001", "合成日志甲"))
            .unwrap();
        tx.send(record(
            LogLevel::Info,
            "12:00:00.002",
            "CPUI 发送权威通知 generation=1 operation=1 device=opaque tone=verified text=合成镜像",
        ))
        .unwrap();
        tx.send(record(LogLevel::Warn, "12:00:00.003", "合成警告乙"))
            .unwrap();
        tx.send(record(LogLevel::Error, "12:00:00.004", "合成错误丙"))
            .unwrap();
        let mut model = TerminalModel::new();
        assert_eq!(feed.drain(&mut model), 3);
        let entries: Vec<(&str, TerminalLevel, &str)> = model
            .entries()
            .map(|e| (e.time.as_str(), e.level, e.text.as_str()))
            .collect();
        assert_eq!(
            entries,
            vec![
                ("12:00:00.001", TerminalLevel::Info, "合成日志甲"),
                ("12:00:00.003", TerminalLevel::Warn, "合成警告乙"),
                ("12:00:00.004", TerminalLevel::Error, "合成错误丙"),
            ]
        );
        assert_eq!(feed.drain(&mut model), 0, "drained channel is quiet");
        drop(tx);
        assert_eq!(feed.drain(&mut model), 0, "closed channel is quiet");
    }

    #[test]
    fn draining_an_older_backlog_before_a_direct_notice_never_evicts_the_notice() {
        // Mirrors PilotApp: drain records emitted before the authoritative
        // notice, then push the direct notice. 600 pending records exceed the
        // 512-line ring; the notice must still be present as the newest line.
        let (tx, rx) = std::sync::mpsc::sync_channel(1024);
        for index in 0..600 {
            tx.send(record(
                LogLevel::Info,
                "12:00:00.000",
                &format!("较早的合成日志 {index}"),
            ))
            .unwrap();
        }
        let feed = TerminalFeed::new(rx);
        let mut model = TerminalModel::new();
        assert_eq!(feed.drain(&mut model), 600);
        assert_eq!(model.len(), 512);
        assert!(model.dropped_oldest() > 0);
        let dropped_before_notice = model.dropped_oldest();
        model.push_at(
            "12:00:01.000",
            TerminalLevel::Success,
            "发送完成 · 合成权威通知",
        );
        assert_eq!(model.len(), 512);
        assert_eq!(model.dropped_oldest(), dropped_before_notice + 1);
        let newest = model.entries().last().expect("newest entry");
        assert_eq!(newest.level, TerminalLevel::Success);
        assert_eq!(newest.text, "发送完成 · 合成权威通知");
        assert!(model
            .entries()
            .all(|entry| !entry.text.contains("较早的合成日志 0")));
        drop(tx);
    }

    #[test]
    fn both_themes_give_each_level_its_semantic_color() {
        for dark in [false, true] {
            let palette = TerminalPalette::for_dark(dark);
            let theme = TransferTheme::for_dark(dark);
            assert_eq!(palette.success, theme.success);
            assert_eq!(palette.warning, theme.warning);
            assert_eq!(palette.danger, theme.danger);
            assert_eq!(palette.level_color(TerminalLevel::Success), theme.success);
            assert_eq!(palette.level_color(TerminalLevel::Warn), theme.warning);
            assert_eq!(palette.level_color(TerminalLevel::Error), theme.danger);
            let expected_debug = if dark {
                theme.text_3 // ~4.99:1 on the dark terminal panel.
            } else {
                Color::hex(0x6B6B6B) // ~5.19:1 on #FCFCFC, unlike old 3.36:1.
            };
            assert_eq!(palette.level_color(TerminalLevel::Debug), expected_debug);
            let colors = [
                palette.level_color(TerminalLevel::Debug),
                palette.level_color(TerminalLevel::Info),
                palette.level_color(TerminalLevel::Success),
                palette.level_color(TerminalLevel::Warn),
                palette.level_color(TerminalLevel::Error),
            ];
            for (i, a) in colors.iter().enumerate() {
                for b in colors.iter().skip(i + 1) {
                    assert_ne!(a, b, "levels must stay visually distinct (dark={dark})");
                }
            }
        }
        let light = TerminalPalette::for_dark(false);
        let dark = TerminalPalette::for_dark(true);
        assert_eq!(light.page, Color::hex(0xF3F3F3));
        assert_eq!(dark.page, Color::hex(0x202020));
        assert_ne!(light.panel, dark.panel);
        assert_eq!(light.success, Color::hex(0x0F7B0F));
        assert_eq!(dark.success, Color::hex(0x6CCB5F));
        assert_eq!(dark.warning, Color::hex(0xFCE100));
        assert_eq!(dark.danger, Color::hex(0xFF99A4));
    }

    struct Harness {
        model: TerminalModel,
        dark: bool,
        action: Option<TerminalAction>,
        actions_emitted: usize,
    }

    impl App for Harness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(action) = show(ui, &self.model, self.dark) {
                self.action = Some(action);
                self.actions_emitted += 1;
            }
        }
    }

    fn setup(
        model: &TerminalModel,
        dark: bool,
        width: f32,
        height: f32,
    ) -> (Context, Offscreen, Harness) {
        let target = Offscreen::new(width, height, 1.0).expect("offscreen CPUI needs a font");
        let ctx = Context::new(Theme::light());
        let app = Harness {
            model: model.clone(),
            dark,
            action: None,
            actions_emitted: 0,
        };
        (ctx, target, app)
    }

    fn all_text(ctx: &Context) -> Vec<String> {
        ctx.accessibility()
            .nodes
            .iter()
            .flat_map(|(_, node)| [node.label(), node.value()])
            .flatten()
            .map(str::to_owned)
            .collect()
    }

    fn text_of(ctx: &Context) -> String {
        all_text(ctx).join(" | ")
    }

    fn bounds_of(ctx: &Context, label: &str) -> (f64, f64, f64, f64) {
        let (_, node) = ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, node)| node.label() == Some(label) || node.value() == Some(label))
            .unwrap_or_else(|| panic!("no accessible node labelled {label}"));
        let b = node.bounds().expect("accessible bounds");
        (b.x0, b.y0, b.x1, b.y1)
    }

    fn click_at(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, at: (f32, f32)) {
        app.action = None;
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(target, app);
        assert_eq!(app.action, None, "a press alone must not act");
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(target, app);
        ctx.input.pointer = None;
        ctx.input.released = false;
        ctx.frame(target, app);
    }

    #[test]
    fn empty_terminal_is_honest_and_clear_is_disabled() {
        let model = TerminalModel::new();
        for dark in [false, true] {
            let (mut ctx, mut target, mut app) = setup(&model, dark, 520.0, 330.0);
            ctx.frame(&mut target, &mut app);
            let text = text_of(&ctx);
            assert!(text.contains("共 0 条"), "{text}");
            assert!(text.contains(TERMINAL_CLEAR_LABEL));
            for removed in [
                "暂无运行日志",
                "发送结果与 CPUI 运行事件会实时显示在这里",
                "内存上限",
                "自动跟随最新",
                "运行日志",
            ] {
                assert!(
                    !text.contains(removed),
                    "long/removed copy {removed}: {text}"
                );
            }
            for forbidden in ["发送完成", "已发送", "合成", "receiver.log"] {
                assert!(
                    !text.contains(forbidden),
                    "empty view invented {forbidden}: {text}"
                );
            }
            assert_eq!(app.action, None);
            let (x0, y0, x1, y1) = bounds_of(&ctx, TERMINAL_CLEAR_LABEL);
            click_at(
                &mut ctx,
                &mut target,
                &mut app,
                (((x0 + x1) / 2.0) as f32, ((y0 + y1) / 2.0) as f32),
            );
            assert_eq!(app.action, None, "disabled clear must not emit");
            assert_eq!(app.actions_emitted, 0);
            assert!(model.is_empty());
        }
    }

    #[test]
    fn levels_render_in_both_themes_and_clear_emits_only_a_local_intent() {
        let mut model = TerminalModel::with_capacity(8);
        model.push_at("19:07:42.001", TerminalLevel::Info, "合成运行信息");
        model.push_at(
            "19:07:42.002",
            TerminalLevel::Success,
            "发送完成 · 手机已确认校验一致",
        );
        model.push_at("19:07:42.003", TerminalLevel::Warn, "合成投影警告");
        model.push_at(
            "19:07:42.004",
            TerminalLevel::Error,
            "发送失败 · 手机明确报告失败",
        );
        model.push_at("19:07:42.005", TerminalLevel::Debug, "合成调试信息");
        for dark in [false, true] {
            let (mut ctx, mut target, mut app) = setup(&model, dark, 560.0, 330.0);
            ctx.frame(&mut target, &mut app);
            let text = text_of(&ctx);
            for entry in model.entries() {
                assert!(
                    text.contains(entry.level.label()),
                    "missing level tag: {text}"
                );
                assert!(
                    text.contains(entry.text.as_str()),
                    "missing text {}: {text}",
                    entry.text
                );
                assert!(
                    text.contains(entry.time.as_str()),
                    "missing time {}: {text}",
                    entry.time
                );
                let (x0, y0, x1, y1) = bounds_of(&ctx, &line_for(entry));
                assert!(
                    x0 >= -0.5 && x1 <= 560.5 && y0 >= -0.5 && y1 <= 330.5,
                    "entry outside terminal at dark={dark}: {x0},{y0},{x1},{y1}"
                );
            }
            assert!(text.contains("共 5 条"), "{text}");
            assert!(!text.contains("内存上限") && !text.contains("自动跟随最新"));
            assert_eq!(app.action, None);
            assert_eq!(app.actions_emitted, 0);
            let (x0, y0, x1, y1) = bounds_of(&ctx, TERMINAL_CLEAR_LABEL);
            assert!(
                x1 <= 560.5 && y0 >= 0.0 && y1 <= 330.5,
                "clear button clipped at dark={dark}: {x0},{y0},{x1},{y1}"
            );
            click_at(
                &mut ctx,
                &mut target,
                &mut app,
                (((x0 + x1) / 2.0) as f32, ((y0 + y1) / 2.0) as f32),
            );
            assert_eq!(app.action, Some(TerminalAction::Clear));
            assert_eq!(app.actions_emitted, 1);
            assert_eq!(
                model.len(),
                5,
                "the view itself never clears host-owned state"
            );
        }
    }

    fn line_for(entry: &TerminalEntry) -> String {
        format!(
            "{:<12}  [{}]  {}",
            entry.time,
            entry.level.label(),
            entry.text
        )
    }

    #[test]
    fn narrow_view_wraps_long_lines_and_keeps_latest_entries_in_view() {
        let mut model = TerminalModel::with_capacity(MAX_TERMINAL_ENTRIES);
        for index in 0..40u64 {
            let text = if index == 39 {
                format!(
                    "最后一条合成日志 {} {}",
                    index,
                    "很长的中文内容用于验证自动换行不会越过右侧边界并保持可滚动".repeat(3)
                )
            } else {
                format!("较早的合成日志 {index}")
            };
            model.push_at(
                format!("19:08:{:02}.000", index % 60),
                if index % 7 == 0 {
                    TerminalLevel::Warn
                } else {
                    TerminalLevel::Info
                },
                text,
            );
        }
        let (mut ctx, mut target, mut app) = setup(&model, true, 520.0, 330.0);
        ctx.frame(&mut target, &mut app);
        let text = text_of(&ctx);
        assert!(text.contains("共 40 条"), "{text}");
        assert!(!text.contains("内存上限") && !text.contains("自动跟随最新"));
        let last = model.entries().last().expect("entries");
        let line = line_for(last);
        assert!(
            text.contains(last.text.as_str()),
            "latest real line must be rendered"
        );
        let (x0, y0, x1, y1) = bounds_of(&ctx, &line);
        assert!(
            x0 >= -0.5 && x1 <= 520.5 && y0 >= -0.5 && y1 <= 330.5,
            "wrapped latest line outside viewport: {x0},{y0},{x1},{y1}"
        );
        assert!(y1 <= 330.5, "stick_to_end keeps the newest line in view");
        let _ = (app.action, app.actions_emitted);
    }

    #[test]
    fn eviction_is_disclosed_in_header_and_host_clear_returns_to_empty_state() {
        let mut model = TerminalModel::with_capacity(3);
        for index in 0..5u64 {
            model.push_at(
                format!("19:09:0{index}.000"),
                TerminalLevel::Info,
                format!("合成滚动行 {index}"),
            );
        }
        let (mut ctx, mut target, mut app) = setup(&model, false, 520.0, 330.0);
        ctx.frame(&mut target, &mut app);
        let text = text_of(&ctx);
        assert!(text.contains("共 3 条 · 已移除旧 2 条"), "{text}");
        assert!(!text.contains("内存上限") && !text.contains("自动跟随最新"));
        assert!(!text.contains("合成滚动行 0") && !text.contains("合成滚动行 1"));
        assert!(text.contains("合成滚动行 2") && text.contains("合成滚动行 4"));
        drop(app);
        model.clear();
        let (mut ctx2, mut target2, mut app2) = setup(&model, false, 520.0, 330.0);
        ctx2.frame(&mut target2, &mut app2);
        let cleared = text_of(&ctx2);
        assert!(cleared.contains("共 0 条"), "{cleared}");
        for removed in ["暂无运行日志", "内存上限", "自动跟随最新"] {
            assert!(!cleared.contains(removed), "{removed}: {cleared}");
        }
        for gone in ["合成滚动行 2", "合成滚动行 3", "合成滚动行 4"] {
            assert!(!cleared.contains(gone), "cleared entry lingered: {gone}");
        }
    }
}
