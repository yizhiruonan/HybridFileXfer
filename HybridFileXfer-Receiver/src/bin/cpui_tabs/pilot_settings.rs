//! Isolated CPUI trial adapter for settings and per-device rate intents.
//!
//! This is the only place where trial view intents become Config edits and
//! live limiter changes. SendTo/autostart toggles now call the isolated
//! `pilot_system` adapter, which writes only the CPUI trial's own HKCU Run
//! value and `%APPDATA%\\Microsoft\\Windows\\SendTo` shortcut; it never touches
//! the production receiver's entries. This module still never handles
//! trusted-device storage or browser/update actions. Production `PilotApp`
//! intercepts tray toggle intents before this generic adapter and routes them
//! to the real experimental `TrayHost`; the generic `Tray` refusal below is
//! only the legacy direct-call surface used by unit tests. The host supplies
//! `system_dark` and the already contrast-fitted optional system accent.
//!
//! Config edits go through `EngineLifecycle::edit_config`, which saves a
//! candidate and only publishes it on success. Each closure changes just its
//! own field, so every unrelated Config field is carried through unchanged.
//! Live limiter calls happen only for a real aggregate/device edit that was
//! accepted for saving, or from the explicit helper a host calls immediately
//! before starting the engine.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use cpui::Color;
use hfx_receiver::config::Config;
use hfx_receiver::engine::EngineState;
use hfx_receiver::log;
use hfx_receiver::ratelimit;

use super::devices::{DevicesAction, DevicesModel};
use super::lifecycle::EngineLifecycle;
use super::limit_intents::{self, OnlineLimit};
use super::pilot_system::{self, IntegrationState};
use super::settings::{SettingsAction, SettingsModel, SettingsValues, ThemeMode};
use super::shell::ShellModel;

const ACCENT_UNAVAILABLE: &str = "读不到系统强调色，主色保持品牌蓝；未启用系统强调色。";
const TRAY_UNAVAILABLE: &str = "试用版暂不支持最小化到托盘；未修改设置。";
const UPDATE_UNAVAILABLE: &str = "试用版暂不打开浏览器或下载更新；未修改设置。";
const TRUST_REMOVE_UNAVAILABLE: &str = "试用版暂未接入可信设备管理；未移除任何可信设备。";
const TRUST_CLEANUP_UNAVAILABLE: &str = "试用版暂未接入可信设备清理；未删除任何可信设备。";
const INVALID_LIMIT: &str = "限速须为 0–1000 的整数（0 表示不限速）。";

/// The narrow side-effect surface of the adapter. Production binds it to
/// `EngineLifecycle` and `hfx_receiver::ratelimit`; tests bind it to an
/// in-memory fake, so no global limiter or real config is touched.
trait Host {
    fn config(&self) -> &Config;
    fn edit_config(&mut self, edit: &mut dyn FnMut(&mut Config)) -> io::Result<()>;
    fn apply_aggregate(&mut self, mb: u32);
    fn online_limit(&self, key: &str) -> Option<OnlineLimit>;
    fn apply_device(&mut self, key: &str, mb: u32);
    fn current_exe(&self) -> io::Result<PathBuf>;
    fn probe_system(&self) -> IntegrationState;
    fn set_sendto(&mut self, exe: &Path, enabled: bool) -> Result<IntegrationState, String>;
    fn set_autostart(&mut self, exe: &Path, enabled: bool) -> Result<IntegrationState, String>;
}

struct LifecycleHost<'a> {
    lifecycle: &'a mut EngineLifecycle,
}

impl Host for LifecycleHost<'_> {
    fn config(&self) -> &Config {
        self.lifecycle.config()
    }

    fn edit_config(&mut self, edit: &mut dyn FnMut(&mut Config)) -> io::Result<()> {
        self.lifecycle.edit_config(|config| edit(config))
    }

    fn apply_aggregate(&mut self, mb: u32) {
        ratelimit::set_configured_mb(i64::from(mb));
        // 审计线索：总限速是纯本机聚合账本，不走线；r10 真机日志用它区分「改了总限速」
        // 与「改了某台设备的逐台限速」。随后的只读快照直接显示配置值与生效 B/s：
        // 0 明确是「不限速/0 B/s、无未来排程债务」，便于用户核对热更新是否真的落地。
        let snapshot = ratelimit::aggregate_snapshot();
        log::info(&format!(
            "CPUI 限速：本机总限速已提交到实时账本：{}｜总账本：{}",
            limit_label(mb),
            snapshot_text(&snapshot)
        ));
    }

    fn online_limit(&self, key: &str) -> Option<OnlineLimit> {
        let snapshot = self.lifecycle.snapshot();
        let config = self.lifecycle.config();
        online_limit_from(
            &snapshot.sessions,
            config,
            |key| {
                let mb = ratelimit::device_limit(key).configured_mb();
                mb.max(0) as u32
            },
            key,
        )
    }

    fn apply_device(&mut self, key: &str, mb: u32) {
        // key 必须是 DevicesAction 带来的完整会话键（ADB 串号或 ip:port）；这里原样记账，
        // 不截断、不按前缀/显示名匹配，也不广播给别的设备。会话线程只在该账本的协议 epoch
        // 实际变化时才会把新值同步给这台手机的会话（聚合值永不进 SPEED_LIMIT）。
        let limit = ratelimit::device_limit(key);
        let epoch_before = limit.configured_epoch();
        limit.set_configured_mb(i64::from(mb));
        let epoch_after = limit.configured_epoch();
        let device_snapshot = limit.snapshot();
        let aggregate_snapshot = ratelimit::aggregate_snapshot();
        if epoch_after != epoch_before {
            log::info(&format!(
                "CPUI 限速：设备 {} 的逐台限速已应用到实时账本并提升代次 {}→{}：{}｜设备账本：{}｜总账本：{}",
                key,
                epoch_before,
                epoch_after,
                limit_label(mb),
                snapshot_text(&device_snapshot),
                snapshot_text(&aggregate_snapshot)
            ));
        } else {
            // 同值再次提交（configured 与 explicit 都没变）：不提升 epoch、不会触发会话重发。
            // 不能记成「热更新为…」以免 r10 审计把这次提交误认成一次真实速率变更。
            log::info(&format!(
                "CPUI 限速：设备 {} 提交 {}，实时账本已是该值（代次保持 {}，未改动）｜设备账本：{}｜总账本：{}",
                key,
                limit_label(mb),
                epoch_after,
                snapshot_text(&device_snapshot),
                snapshot_text(&aggregate_snapshot)
            ));
        }
    }

    fn current_exe(&self) -> io::Result<PathBuf> {
        std::env::current_exe()
    }

    fn probe_system(&self) -> IntegrationState {
        pilot_system::probe()
    }

    fn set_sendto(&mut self, exe: &Path, enabled: bool) -> Result<IntegrationState, String> {
        pilot_system::set_sendto(exe, enabled)
    }

    fn set_autostart(&mut self, exe: &Path, enabled: bool) -> Result<IntegrationState, String> {
        pilot_system::set_autostart(exe, enabled)
    }
}

/// 只读限速快照的日志文本：明确区分配置值、生效字节率、排程等待与在途计数。
fn snapshot_text(snapshot: &ratelimit::LimitSnapshot) -> String {
    let effective = if snapshot.effective_bps <= 0 {
        "不限速(0 B/s)".to_owned()
    } else {
        format!(
            "{} B/s({} MB/s)",
            snapshot.effective_bps,
            snapshot.effective_bps / (1024 * 1024)
        )
    };
    let schedule = match snapshot.next_in_ms {
        Some(ms) => format!("尚有排程等待约{ms}ms"),
        None => "无未来排程债务".to_owned(),
    };
    format!(
        "配置={}，生效={}，账本代次={}，{}，未结清预约 当前代{}/旧代{}",
        limit_label(snapshot.configured_mb.max(0) as u32),
        effective,
        snapshot.generation,
        schedule,
        snapshot.outstanding_current,
        snapshot.outstanding_older
    )
}

fn limit_label(mb: u32) -> String {
    if mb == 0 {
        "不限速".to_owned()
    } else {
        format!("{mb} MB/s")
    }
}

/// A live rate is eligible only for the exact session key the engine reports
/// as `Connected`. Waiting/Retrying/Blocked/Stopped, prefixes, padded keys and
/// keys from another generation are not identities for a write.
fn online_limit_from(
    sessions: &BTreeMap<String, EngineState>,
    config: &Config,
    current_mb: impl FnOnce(&str) -> u32,
    key: &str,
) -> Option<OnlineLimit> {
    if !matches!(sessions.get(key), Some(EngineState::Connected(_))) {
        return None;
    }
    Some(OnlineLimit {
        current_mb: current_mb(key),
        stored_mb: config.device_speed_limits.get(key).copied(),
    })
}

/// Trial startup/resync: project the isolated Config into the settings view
/// and shell tone. It writes nothing and does not touch the live limiter.
/// SendTo/autostart are read from the real user-level integration state (the
/// trial's own HKCU Run value and SendTo shortcut), never from stale Config
/// flags. In production `PilotApp::update` overlays `model.settings.tray` with
/// the actual `TrayHost` state (default off), so this adapter itself never
/// owns tray registration or writes.
pub(super) fn hydrate_settings(
    lifecycle: &EngineLifecycle,
    model: &mut SettingsModel,
    shell: &mut ShellModel,
    system_dark: bool,
    accent: Option<Color>,
) {
    let integration = pilot_system::probe();
    hydrate_from_config_with_integration(
        lifecycle.config(),
        model,
        shell,
        system_dark,
        accent,
        integration,
    );
}

#[cfg(test)]
fn hydrate_from_config(
    config: &Config,
    model: &mut SettingsModel,
    shell: &mut ShellModel,
    system_dark: bool,
    accent: Option<Color>,
) {
    hydrate_from_config_with_integration(
        config,
        model,
        shell,
        system_dark,
        accent,
        IntegrationState::default(),
    );
}

fn hydrate_from_config_with_integration(
    config: &Config,
    model: &mut SettingsModel,
    shell: &mut ShellModel,
    system_dark: bool,
    accent: Option<Color>,
    integration: IntegrationState,
) {
    model.allow_system_writes = true;
    model.refresh(SettingsValues {
        theme: ThemeMode::from_config(config.theme_mode),
        use_system_accent: config.use_system_accent && accent.is_some(),
        // Tray is overlaid by PilotApp from TrayHost.enabled on every update;
        // SendTo/autostart come from the real current-user integration probe.
        tray: false,
        sendto: integration.sendto,
        autostart: integration.autostart,
        speed_limit_mb: config.speed_limit_mb,
        port: config.port,
    });
    let accent_missing = apply_from_config(config, model, shell, system_dark, accent);
    settle_appearance_feedback(shell, accent_missing);
}

/// Explicit Start hook: apply the accepted Config's aggregate and per-device
/// limits through the existing ratelimit API just before `lifecycle.start`.
/// Never call this from hydration or rendering.
pub(super) fn apply_start_limits(lifecycle: &EngineLifecycle) {
    let config = lifecycle.config();
    apply_config_limits(
        config,
        |mb| ratelimit::set_configured_mb(i64::from(mb)),
        |key, mb| {
            ratelimit::device_limit(key).set_configured_mb(i64::from(mb));
        },
    );
    // 启动只读诊断（每次启动仅一行总账本 + 每个持久化逐台值一行）：r10 旧日志无法区分
    // 「总限速持久化值非 0」与「网络本身慢」，这里把实际装载到实时账本的配置/生效 B/s/
    // 排程状态直接写出来，下一次手测可从日志确认总限速是否真为不限速。
    let aggregate = ratelimit::aggregate_snapshot();
    log::info(&format!(
        "CPUI 限速启动：本机总限速账本已装载：{}｜总账本：{}",
        limit_label(aggregate.configured_mb.max(0) as u32),
        snapshot_text(&aggregate)
    ));
    for (key, mb) in &config.device_speed_limits {
        if key.trim().is_empty() {
            continue;
        }
        let snapshot = ratelimit::device_limit(key).snapshot();
        log::info(&format!(
            "CPUI 限速启动：设备 {} 装载逐台限速 {}｜设备账本：{}",
            key,
            limit_label(*mb),
            snapshot_text(&snapshot)
        ));
    }
}

fn apply_config_limits(
    config: &Config,
    mut aggregate: impl FnMut(u32),
    mut device: impl FnMut(&str, u32),
) {
    aggregate(config.speed_limit_mb);
    for (key, &mb) in &config.device_speed_limits {
        if !key.trim().is_empty() {
            device(key, mb);
        }
    }
}

/// Applies one settings intent from the trial view.
///
/// Theme/accent changes persist only their existing `theme_mode` /
/// `use_system_accent` fields and update the provided appearance state.
/// Aggregate limit edits are parsed/clamped by `limit_intents::aggregate`,
/// saved, then applied. SendTo/autostart call the narrowly scoped user-level
/// integration adapter and update the view only from its real probed result;
/// a failure never optimistically flips the switch. Tray and update actions
/// remain owned elsewhere / unavailable in this generic adapter.
pub(super) fn handle_settings(
    action: SettingsAction,
    lifecycle: &mut EngineLifecycle,
    model: &mut SettingsModel,
    shell: &mut ShellModel,
    system_dark: bool,
    accent: Option<Color>,
) {
    let mut host = LifecycleHost { lifecycle };
    handle_settings_with(&mut host, action, model, shell, system_dark, accent);
}

fn handle_settings_with<H: Host>(
    host: &mut H,
    action: SettingsAction,
    model: &mut SettingsModel,
    shell: &mut ShellModel,
    system_dark: bool,
    accent: Option<Color>,
) {
    match action {
        SettingsAction::ThemeMode(mode) => {
            select_theme(host, mode, model, shell, system_dark, accent);
        }
        SettingsAction::UseSystemAccent(enabled) => {
            select_system_accent(host, enabled, model, shell, system_dark, accent);
        }
        SettingsAction::SpeedLimit(raw) => {
            submit_aggregate_limit(host, &raw, model, shell);
        }
        // Generic adapter never registers a tray. Production PilotApp intercepts
        // Tray intents before this match and delegates to TrayHost::set_requested.
        SettingsAction::Tray(_) => refuse(shell, TRAY_UNAVAILABLE),
        SettingsAction::SendTo(enabled) => toggle_sendto(host, enabled, model, shell),
        SettingsAction::Autostart(enabled) => toggle_autostart(host, enabled, model, shell),
        SettingsAction::OpenUpdate => refuse(shell, UPDATE_UNAVAILABLE),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SystemToggle {
    SendTo,
    Autostart,
}

fn toggle_sendto<H: Host>(
    host: &mut H,
    enabled: bool,
    model: &mut SettingsModel,
    shell: &mut ShellModel,
) {
    let result = host
        .current_exe()
        .map_err(|error| format!("无法确定 CPUI 试用程序路径：{error}"))
        .and_then(|exe| host.set_sendto(&exe, enabled));
    apply_system_toggle(host, SystemToggle::SendTo, enabled, result, model, shell);
}

fn toggle_autostart<H: Host>(
    host: &mut H,
    enabled: bool,
    model: &mut SettingsModel,
    shell: &mut ShellModel,
) {
    let result = host
        .current_exe()
        .map_err(|error| format!("无法确定 CPUI 试用程序路径：{error}"))
        .and_then(|exe| host.set_autostart(&exe, enabled));
    apply_system_toggle(host, SystemToggle::Autostart, enabled, result, model, shell);
}

fn apply_system_toggle<H: Host>(
    host: &H,
    toggle: SystemToggle,
    enabled: bool,
    result: Result<IntegrationState, String>,
    model: &mut SettingsModel,
    shell: &mut ShellModel,
) {
    match result {
        Ok(state) => {
            model.sendto = state.sendto;
            model.autostart = state.autostart;
            let actual = match toggle {
                SystemToggle::SendTo => state.sendto,
                SystemToggle::Autostart => state.autostart,
            };
            // A successful toggle is visible in the switch itself. Keep the
            // settings page free of extra success toasts/feedback lines; only
            // a real failure or unconfirmed change may surface a message.
            if actual == enabled {
                shell.message.clear();
            } else {
                shell.message = "系统未确认本次更改，请查看试用日志或重试".to_owned();
            }
        }
        Err(error) => {
            // Never optimistically flip the switch on failure: reflect the
            // real state again so a partly-applied change cannot be concealed.
            let state = host.probe_system();
            model.sendto = state.sendto;
            model.autostart = state.autostart;
            let action = match toggle {
                SystemToggle::SendTo => "设置发送到快捷方式失败",
                SystemToggle::Autostart => "设置开机自启动失败",
            };
            shell.message = format!("{action}：{error}");
        }
    }
}

/// Applies one devices-page intent from the trial view.
///
/// A device limit is written only for the exact key that the lifecycle
/// snapshot currently reports as `Connected`. Empty input means explicit 0;
/// out-of-range digits clamp to 1000; invalid text restores the live value
/// without any write. Persisted changes are saved first and then applied.
/// Trust removal/cleanup are not wired: they never erase records or touch the
/// trusted store; the view only gets an explicit unavailable notice.
pub(super) fn handle_device(
    action: DevicesAction,
    lifecycle: &mut EngineLifecycle,
    model: &mut DevicesModel,
) {
    let mut host = LifecycleHost { lifecycle };
    handle_device_with(&mut host, action, model);
}

fn handle_device_with<H: Host>(host: &mut H, action: DevicesAction, model: &mut DevicesModel) {
    match action {
        DevicesAction::DeviceLimitChanged { key, text } => {
            match limit_intents::device(&key, &text, |key| host.online_limit(key)) {
                limit_intents::Device::Ignore => {}
                // Invalid text: no config or live write. The view already
                // released its edited flag; the next host projection refresh
                // restores this row's canonical accepted limit.
                limit_intents::Device::Restore(_current_mb) => {}
                limit_intents::Device::Apply { mb, persist } => {
                    let saved = if persist {
                        let mut edit = |config: &mut Config| {
                            config.device_speed_limits.insert(key.clone(), mb);
                        };
                        host.edit_config(&mut edit)
                    } else {
                        Ok(())
                    };
                    match saved {
                        Ok(()) => host.apply_device(&key, mb),
                        Err(error) => {
                            // Previously this persistence failure was silently
                            // swallowed. Keep the error visible and logged so it
                            // reaches the error window instead of pretending the
                            // per-device limit was saved.
                            let message =
                                format!("保存设备限速失败（设备 {key}，{mb} MB/s）：{error}");
                            log::warn(&format!("CPUI {message}"));
                            model.trust_notice = message;
                        }
                    }
                }
            }
        }
        DevicesAction::RemoveTrusted { .. } => {
            model.trust_notice = TRUST_REMOVE_UNAVAILABLE.to_owned();
        }
        DevicesAction::ConfirmCleanup => {
            model.trust_notice = TRUST_CLEANUP_UNAVAILABLE.to_owned();
        }
    }
}

fn refuse(shell: &mut ShellModel, message: &str) {
    shell.message = message.to_owned();
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Appearance {
    dark: bool,
    use_system_accent: bool,
    accent: Color,
    accent_missing: bool,
}

/// Resolve the effective tone without any registry/theme read. An enabled
/// system accent is honoured only when the host actually supplied its fitted
/// colour; otherwise the brand fill for the resolved dark mode is used.
fn resolve_appearance(
    config: &Config,
    system_dark: bool,
    requested_accent: Option<Color>,
) -> Appearance {
    let dark = match ThemeMode::from_config(config.theme_mode) {
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
        ThemeMode::System => system_dark,
    };
    let brand = SettingsModel::brand_accent(dark);
    let (accent, use_system_accent) = if config.use_system_accent {
        match requested_accent {
            Some(fitted) => (fitted, true),
            None => (brand, false),
        }
    } else {
        (brand, false)
    };
    Appearance {
        dark,
        use_system_accent,
        accent,
        accent_missing: config.use_system_accent && requested_accent.is_none(),
    }
}

fn apply_from_config(
    config: &Config,
    model: &mut SettingsModel,
    shell: &mut ShellModel,
    system_dark: bool,
    accent: Option<Color>,
) -> bool {
    let look = resolve_appearance(config, system_dark, accent);
    model.theme = ThemeMode::from_config(config.theme_mode);
    model.use_system_accent = look.use_system_accent;
    model.set_appearance(look.dark, look.accent);
    shell.dark = look.dark;
    shell.accent = look.accent;
    // Only the fitted base accent is supplied here; clear any previous exact
    // custom hover/on-accent override so the shell derives them for this tone.
    shell.accent_hover = None;
    shell.on_accent = None;
    look.accent_missing
}

fn settle_appearance_feedback(shell: &mut ShellModel, accent_missing: bool) {
    if accent_missing {
        shell.message = ACCENT_UNAVAILABLE.to_owned();
    } else {
        shell.message.clear();
    }
}

fn select_theme<H: Host>(
    host: &mut H,
    mode: ThemeMode,
    model: &mut SettingsModel,
    shell: &mut ShellModel,
    system_dark: bool,
    accent: Option<Color>,
) {
    let target = mode.config_value();
    if host.config().theme_mode == target {
        let missing = apply_from_config(host.config(), model, shell, system_dark, accent);
        settle_appearance_feedback(shell, missing);
        return;
    }
    let mut edit = |config: &mut Config| {
        config.theme_mode = target;
    };
    match host.edit_config(&mut edit) {
        Ok(()) => {
            let missing = apply_from_config(host.config(), model, shell, system_dark, accent);
            settle_appearance_feedback(shell, missing);
        }
        Err(error) => {
            shell.message = format!("保存外观设置失败：{error}");
        }
    }
}

fn select_system_accent<H: Host>(
    host: &mut H,
    enabled: bool,
    model: &mut SettingsModel,
    shell: &mut ShellModel,
    system_dark: bool,
    accent: Option<Color>,
) {
    if enabled && accent.is_none() {
        // Cannot honour the request: keep the confirmed config, show the
        // effective brand tone and never persist a lying `true`.
        let _ = apply_from_config(host.config(), model, shell, system_dark, accent);
        shell.message = ACCENT_UNAVAILABLE.to_owned();
        return;
    }
    if host.config().use_system_accent == enabled {
        let missing = apply_from_config(host.config(), model, shell, system_dark, accent);
        settle_appearance_feedback(shell, missing);
        return;
    }
    let mut edit = |config: &mut Config| {
        config.use_system_accent = enabled;
    };
    match host.edit_config(&mut edit) {
        Ok(()) => {
            let missing = apply_from_config(host.config(), model, shell, system_dark, accent);
            settle_appearance_feedback(shell, missing);
        }
        Err(error) => {
            shell.message = format!("保存外观设置失败：{error}");
        }
    }
}

fn raw_limit_is_invalid(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && trimmed.parse::<u32>().is_err()
}

fn submit_aggregate_limit<H: Host>(
    host: &mut H,
    raw: &str,
    model: &mut SettingsModel,
    shell: &mut ShellModel,
) {
    let stored = host.config().speed_limit_mb;
    let decision = limit_intents::aggregate(raw, stored);
    if !decision.changed {
        // Invalid or same-value input: nothing to save or apply, just restore
        // the canonical accepted text so the field cannot keep a rejected draft.
        model.accept_speed_limit(stored);
        if raw_limit_is_invalid(raw) {
            shell.message = INVALID_LIMIT.to_owned();
        } else {
            shell.message.clear();
        }
        return;
    }
    let mb = decision.effective_mb;
    let mut edit = |config: &mut Config| {
        config.speed_limit_mb = mb;
    };
    match host.edit_config(&mut edit) {
        Ok(()) => {
            host.apply_aggregate(mb);
            model.accept_speed_limit(mb);
            shell.message.clear();
        }
        Err(error) => {
            model.accept_speed_limit(stored);
            shell.message = format!("保存限速失败，仍使用 {stored} MB/s：{error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::devices::TrustedRecord;
    use super::super::settings;
    use super::*;

    struct FakeHost {
        config: Config,
        sessions: BTreeMap<String, EngineState>,
        current: BTreeMap<String, u32>,
        save_error: Option<String>,
        save_attempts: usize,
        aggregate_applied: Vec<u32>,
        device_applied: Vec<(String, u32)>,
        exe: PathBuf,
        system: IntegrationState,
        system_error: Option<String>,
        system_writes: Vec<(SystemToggle, PathBuf, bool)>,
    }

    impl FakeHost {
        fn new(config: Config) -> Self {
            Self {
                config,
                sessions: BTreeMap::new(),
                current: BTreeMap::new(),
                save_error: None,
                save_attempts: 0,
                aggregate_applied: Vec::new(),
                device_applied: Vec::new(),
                exe: PathBuf::from("Z:/fake-cpui/HybridFileXfer-Receiver-cpui-pilot.exe"),
                system: IntegrationState::default(),
                system_error: None,
                system_writes: Vec::new(),
            }
        }

        fn with_session(mut self, key: &str, state: EngineState, current_mb: u32) -> Self {
            self.current.insert(key.to_owned(), current_mb);
            self.sessions.insert(key.to_owned(), state);
            self
        }

        fn failing(mut self, message: &str) -> Self {
            self.save_error = Some(message.to_owned());
            self
        }
    }

    impl Host for FakeHost {
        fn config(&self) -> &Config {
            &self.config
        }

        fn edit_config(&mut self, edit: &mut dyn FnMut(&mut Config)) -> io::Result<()> {
            self.save_attempts += 1;
            if let Some(message) = &self.save_error {
                return Err(io::Error::other(message.clone()));
            }
            let mut candidate = self.config.clone();
            edit(&mut candidate);
            self.config = candidate;
            Ok(())
        }

        fn apply_aggregate(&mut self, mb: u32) {
            self.aggregate_applied.push(mb);
        }

        fn online_limit(&self, key: &str) -> Option<OnlineLimit> {
            online_limit_from(
                &self.sessions,
                &self.config,
                |key| self.current.get(key).copied().unwrap_or(0),
                key,
            )
        }

        fn apply_device(&mut self, key: &str, mb: u32) {
            self.device_applied.push((key.to_owned(), mb));
            self.current.insert(key.to_owned(), mb);
        }

        fn current_exe(&self) -> io::Result<PathBuf> {
            Ok(self.exe.clone())
        }

        fn probe_system(&self) -> IntegrationState {
            self.system
        }

        fn set_sendto(&mut self, exe: &Path, enabled: bool) -> Result<IntegrationState, String> {
            self.system_writes
                .push((SystemToggle::SendTo, exe.to_path_buf(), enabled));
            if let Some(error) = &self.system_error {
                return Err(error.clone());
            }
            self.system.sendto = enabled;
            Ok(self.system)
        }

        fn set_autostart(&mut self, exe: &Path, enabled: bool) -> Result<IntegrationState, String> {
            self.system_writes
                .push((SystemToggle::Autostart, exe.to_path_buf(), enabled));
            if let Some(error) = &self.system_error {
                return Err(error.clone());
            }
            self.system.autostart = enabled;
            Ok(self.system)
        }
    }

    fn connected() -> EngineState {
        EngineState::Connected(vec!["USB".to_owned()])
    }

    fn trial_config() -> Config {
        let mut config = Config::default();
        config.receive_dir = std::path::PathBuf::from("Z:/fake-isolated/receive");
        config.port = 6001;
        config.adb_path = Some(std::path::PathBuf::from("Z:/fake/adb.exe"));
        config.device = Some("keep-pinned-device".to_owned());
        config.service_component = "keep/fake.component".to_owned();
        config.minimize_to_tray = false;
        config.max_devices = 5;
        config.sendto = false;
        config.speed_limit_mb = 7;
        config
            .device_speed_limits
            .insert("stored-phone".to_owned(), 12);
        config
            .device_speed_limits
            .insert("zero-phone".to_owned(), 0);
        config.secure_pairing = true;
        config.xfer_win_pos = Some((12, 34));
        config.theme_mode = 0;
        config.use_system_accent = false;
        config
    }

    fn same(a: &Config, b: &Config) -> bool {
        format!("{a:?}") == format!("{b:?}")
    }

    #[test]
    fn hydrate_reads_config_and_injected_tone_without_writing_or_resetting_ui_state() {
        let mut config = trial_config();
        config.theme_mode = 2;
        config.use_system_accent = true;
        config.speed_limit_mb = 33;
        config.port = 6000;
        // Old candidate Config flags must not show system features as active;
        // the real user-level integration state is the only source of truth.
        config.minimize_to_tray = true;
        config.sendto = true;
        let before = format!("{config:?}");
        let custom = Color::hex(0x12AB34);
        let mut model = SettingsModel::default();
        model.pane = settings::SettingsPane::Connection;
        model.mode = settings::ConnectionMode::SpecifiedIp;
        model.ip = "10.1.2.3".to_owned();
        model.set_update(settings::UpdateState::Available, "fake update");
        let mut shell = ShellModel::default();
        hydrate_from_config(&config, &mut model, &mut shell, false, Some(custom));
        assert_eq!(model.theme, ThemeMode::Dark);
        assert!(model.use_system_accent);
        assert!(
            !model.tray && !model.sendto && !model.autostart,
            "stale Config flags do not enable tray, SendTo or autostart"
        );
        assert_eq!(model.speed_limit_mb, 33);
        assert_eq!(model.speed_limit_text(), "33");
        assert_eq!(model.speed_draft(), None);
        assert_eq!(model.port, 6000);
        assert_eq!(model.port_text(), "6000");
        assert!(
            model.allow_system_writes,
            "SendTo/autostart controls are enabled in the trial"
        );
        // View state and the pending update notice are not reset by hydration.
        assert_eq!(model.pane, settings::SettingsPane::Connection);
        assert_eq!(model.mode, settings::ConnectionMode::SpecifiedIp);
        assert_eq!(model.ip, "10.1.2.3");
        assert_eq!(model.update_state, settings::UpdateState::Available);
        assert_eq!(model.update_text, "fake update");
        // Injected readable accent wins only while the saved toggle is on.
        assert_eq!(model.dark, true);
        assert_eq!(model.accent, custom);
        assert!(shell.dark);
        assert_eq!(shell.accent, custom);
        assert_eq!(shell.accent_hover, None);
        assert_eq!(shell.on_accent, None);
        assert_eq!(shell.message, "");
        assert_eq!(format!("{config:?}"), before);

        // The host injects the real OS state: enabled entries show as checked
        // even when the isolated Config flag says otherwise.
        let mut model = SettingsModel::default();
        let mut shell = ShellModel::default();
        hydrate_from_config_with_integration(
            &config,
            &mut model,
            &mut shell,
            false,
            Some(custom),
            IntegrationState {
                sendto: true,
                autostart: true,
            },
        );
        assert!(model.sendto && model.autostart && model.allow_system_writes);
        assert!(!model.tray, "tray is overlaid by the host on update");
        assert_eq!(format!("{config:?}"), before);

        // Toggle requested but no fitted colour supplied: show effective off
        // with brand dark fill, set a warning, and leave the config untouched.
        let mut missing = trial_config();
        missing.theme_mode = 0;
        missing.use_system_accent = true;
        let before = format!("{missing:?}");
        let mut model = SettingsModel::default();
        let mut shell = ShellModel::default();
        hydrate_from_config(&missing, &mut model, &mut shell, true, None);
        assert!(model.dark);
        assert!(!model.use_system_accent);
        assert_eq!(model.accent, SettingsModel::brand_accent(true));
        assert_eq!(shell.accent, SettingsModel::brand_accent(true));
        assert_eq!(shell.message, ACCENT_UNAVAILABLE);
        assert_eq!(format!("{missing:?}"), before);
    }

    #[test]
    fn theme_selection_persists_only_theme_mode_and_rebinds_the_tone() {
        let mut host = FakeHost::new(trial_config());
        let original = host.config.clone();
        let mut model = SettingsModel::default();
        let mut shell = ShellModel::default();
        hydrate_from_config(&host.config, &mut model, &mut shell, true, None);
        assert!(shell.dark, "跟随系统 follows the host-provided system_dark");

        handle_settings_with(
            &mut host,
            SettingsAction::ThemeMode(ThemeMode::Light),
            &mut model,
            &mut shell,
            true,
            None,
        );
        let mut expected = original.clone();
        expected.theme_mode = 1;
        assert!(same(&host.config, &expected), "only theme_mode changed");
        assert_eq!(host.save_attempts, 1);
        assert!(host.aggregate_applied.is_empty() && host.device_applied.is_empty());
        assert_eq!(model.theme, ThemeMode::Light);
        assert!(!shell.dark);
        assert_eq!(model.dark, false);
        assert_eq!(shell.accent, SettingsModel::brand_accent(false));
        assert_eq!(model.accent, SettingsModel::brand_accent(false));
        assert_eq!(shell.message, "");

        // Same selection again: no second save.
        handle_settings_with(
            &mut host,
            SettingsAction::ThemeMode(ThemeMode::Light),
            &mut model,
            &mut shell,
            true,
            None,
        );
        assert_eq!(host.save_attempts, 1);

        handle_settings_with(
            &mut host,
            SettingsAction::ThemeMode(ThemeMode::Dark),
            &mut model,
            &mut shell,
            false,
            None,
        );
        expected.theme_mode = 2;
        assert!(same(&host.config, &expected));
        assert_eq!(host.save_attempts, 2);
        assert!(shell.dark);
        assert_eq!(shell.accent, SettingsModel::brand_accent(true));

        handle_settings_with(
            &mut host,
            SettingsAction::ThemeMode(ThemeMode::System),
            &mut model,
            &mut shell,
            false,
            None,
        );
        expected.theme_mode = 0;
        assert!(same(&host.config, &expected));
        assert!(!shell.dark, "跟随系统 with system_dark=false is light");
        assert_eq!(host.save_attempts, 3);
        assert!(host.aggregate_applied.is_empty() && host.device_applied.is_empty());
    }

    #[test]
    fn system_accent_needs_the_host_fitted_colour_and_a_successful_save() {
        let custom = Color::hex(0x008080);
        // No fitted colour: refuse without writing, stay on brand tone.
        let mut host = FakeHost::new(trial_config());
        let original = host.config.clone();
        let mut model = SettingsModel::default();
        let mut shell = ShellModel::default();
        hydrate_from_config(&host.config, &mut model, &mut shell, true, None);
        handle_settings_with(
            &mut host,
            SettingsAction::UseSystemAccent(true),
            &mut model,
            &mut shell,
            true,
            None,
        );
        assert_eq!(host.save_attempts, 0);
        assert!(same(&host.config, &original));
        assert!(!model.use_system_accent);
        assert_eq!(shell.accent, SettingsModel::brand_accent(true));
        assert_eq!(shell.message, ACCENT_UNAVAILABLE);

        // Save failure: no live state is published and no success is claimed.
        let mut failing = FakeHost::new(trial_config()).failing("disk full (fake)");
        let original = failing.config.clone();
        let mut model = SettingsModel::default();
        let mut shell = ShellModel::default();
        hydrate_from_config(&failing.config, &mut model, &mut shell, false, Some(custom));
        handle_settings_with(
            &mut failing,
            SettingsAction::UseSystemAccent(true),
            &mut model,
            &mut shell,
            false,
            Some(custom),
        );
        assert_eq!(failing.save_attempts, 1);
        assert!(same(&failing.config, &original));
        assert!(!model.use_system_accent);
        assert_eq!(shell.accent, SettingsModel::brand_accent(false));
        assert!(shell.message.contains("disk full (fake)"));
        assert!(!shell.message.contains("成功"));
        assert_eq!(shell.notice_text, "");

        // Success: persist use_system_accent, then publish the fitted colour.
        let mut ok = FakeHost::new(trial_config());
        let original = ok.config.clone();
        let mut model = SettingsModel::default();
        let mut shell = ShellModel::default();
        hydrate_from_config(&ok.config, &mut model, &mut shell, false, Some(custom));
        assert_eq!(shell.accent, SettingsModel::brand_accent(false));
        handle_settings_with(
            &mut ok,
            SettingsAction::UseSystemAccent(true),
            &mut model,
            &mut shell,
            false,
            Some(custom),
        );
        let mut expected = original.clone();
        expected.use_system_accent = true;
        assert!(same(&ok.config, &expected));
        assert_eq!(ok.save_attempts, 1);
        assert!(model.use_system_accent);
        assert_eq!(model.accent, custom);
        assert_eq!(shell.accent, custom);
        assert!(!shell.dark);
        assert_eq!(shell.message, "");

        handle_settings_with(
            &mut ok,
            SettingsAction::UseSystemAccent(false),
            &mut model,
            &mut shell,
            false,
            Some(custom),
        );
        expected.use_system_accent = false;
        assert!(same(&ok.config, &expected));
        assert_eq!(ok.save_attempts, 2);
        assert!(!model.use_system_accent);
        assert_eq!(shell.accent, SettingsModel::brand_accent(false));
        assert_eq!(ok.save_attempts, 2, "no limiter operations for appearance");
        assert!(ok.aggregate_applied.is_empty() && ok.device_applied.is_empty());
    }

    #[test]
    fn unavailable_trial_actions_write_nothing_and_never_report_success() {
        let cases = [
            (SettingsAction::Tray(true), TRAY_UNAVAILABLE),
            (SettingsAction::OpenUpdate, UPDATE_UNAVAILABLE),
        ];
        for (action, expected) in cases {
            let mut host = FakeHost::new(trial_config());
            let original = host.config.clone();
            let mut model = SettingsModel::default();
            let mut shell = ShellModel::default();
            hydrate_from_config_with_integration(
                &host.config,
                &mut model,
                &mut shell,
                false,
                None,
                IntegrationState {
                    sendto: true,
                    autostart: true,
                },
            );
            assert!(!model.tray && model.sendto && model.autostart);
            assert!(model.allow_system_writes);
            model.set_update(settings::UpdateState::Available, "发现新版本 v9.9.9");
            shell.notice_text = "existing unrelated notice".to_owned();
            handle_settings_with(&mut host, action, &mut model, &mut shell, false, None);
            assert_eq!(host.save_attempts, 0);
            assert!(same(&host.config, &original));
            assert!(host.aggregate_applied.is_empty() && host.device_applied.is_empty());
            assert!(host.system_writes.is_empty());
            assert_eq!(shell.message, expected);
            assert!(!shell.message.is_empty());
            for claim in ["成功", "已保存", "已启用", "已关闭", "已打开"] {
                assert!(
                    !shell.message.contains(claim),
                    "must not claim {claim}: {}",
                    shell.message
                );
            }
            assert_eq!(shell.notice_text, "existing unrelated notice");
            assert!(!model.tray && model.sendto && model.autostart);
            assert_eq!(model.update_state, settings::UpdateState::Available);
        }
    }

    #[test]
    fn sendto_and_autostart_toggles_use_only_the_users_own_entries_and_reflect_the_probe() {
        let mut host = FakeHost::new(trial_config());
        let original = host.config.clone();
        let mut model = SettingsModel::default();
        let mut shell = ShellModel::default();
        hydrate_from_config(&host.config, &mut model, &mut shell, false, None);
        assert!(model.allow_system_writes);
        assert!(!model.sendto && !model.autostart);

        handle_settings_with(
            &mut host,
            SettingsAction::SendTo(true),
            &mut model,
            &mut shell,
            false,
            None,
        );
        assert_eq!(
            host.system_writes,
            vec![(SystemToggle::SendTo, host.exe.clone(), true)]
        );
        assert!(model.sendto && !model.autostart);
        assert!(
            shell.message.is_empty(),
            "successful toggle shows no prompt"
        );
        assert!(
            same(&host.config, &original),
            "integration is not a Config edit"
        );
        assert_eq!(host.save_attempts, 0);

        shell.message = "先前的无关提示".to_owned();
        handle_settings_with(
            &mut host,
            SettingsAction::Autostart(true),
            &mut model,
            &mut shell,
            false,
            None,
        );
        assert_eq!(
            host.system_writes.last(),
            Some(&(SystemToggle::Autostart, host.exe.clone(), true))
        );
        assert!(model.sendto && model.autostart);
        assert!(
            shell.message.is_empty(),
            "successful toggle clears feedback"
        );
        assert!(same(&host.config, &original));

        handle_settings_with(
            &mut host,
            SettingsAction::SendTo(false),
            &mut model,
            &mut shell,
            false,
            None,
        );
        assert!(!model.sendto && model.autostart);
        assert!(shell.message.is_empty());
        handle_settings_with(
            &mut host,
            SettingsAction::Autostart(false),
            &mut model,
            &mut shell,
            false,
            None,
        );
        assert!(!model.sendto && !model.autostart);
        assert!(shell.message.is_empty());

        // A failing write never optimistically flips the switch; the view is
        // restored from the real probe and the neutral failure is surfaced.
        host.system_error = Some("拒绝访问 (synthetic)".to_owned());
        handle_settings_with(
            &mut host,
            SettingsAction::SendTo(true),
            &mut model,
            &mut shell,
            false,
            None,
        );
        assert!(!model.sendto && !model.autostart);
        assert!(shell.message.contains("设置发送到快捷方式失败"));
        assert!(shell.message.contains("拒绝访问"));
        assert!(same(&host.config, &original));
        assert_eq!(host.save_attempts, 0);
        assert!(host.aggregate_applied.is_empty() && host.device_applied.is_empty());
    }

    #[test]
    fn aggregate_limit_saves_first_then_applies_and_failures_restore_the_accepted_value() {
        let mut host = FakeHost::new(trial_config());
        let original = host.config.clone();
        let mut model = SettingsModel::default();
        let mut shell = ShellModel::default();
        hydrate_from_config(&host.config, &mut model, &mut shell, false, None);
        assert_eq!(model.speed_limit_text(), "7");

        // Valid but unchanged: canonicalise, no save, no limiter call.
        handle_settings_with(
            &mut host,
            SettingsAction::SpeedLimit(" 7 ".to_owned()),
            &mut model,
            &mut shell,
            false,
            None,
        );
        assert_eq!(host.save_attempts, 0);
        assert!(host.aggregate_applied.is_empty());
        assert_eq!(model.speed_limit_text(), "7");
        assert_eq!(shell.message, "");

        // Invalid text: no write/apply, accepted text restored, warning shown.
        handle_settings_with(
            &mut host,
            SettingsAction::SpeedLimit("12x".to_owned()),
            &mut model,
            &mut shell,
            false,
            None,
        );
        assert_eq!(host.save_attempts, 0);
        assert!(host.aggregate_applied.is_empty());
        assert!(same(&host.config, &original));
        assert_eq!(model.speed_limit_mb, 7);
        assert_eq!(model.speed_limit_text(), "7");
        assert_eq!(model.speed_draft(), None);
        assert_eq!(shell.message, INVALID_LIMIT);

        // 1200 clamps to 1000; saved Config is visible before limiter apply.
        handle_settings_with(
            &mut host,
            SettingsAction::SpeedLimit("1200".to_owned()),
            &mut model,
            &mut shell,
            false,
            None,
        );
        let mut expected = original.clone();
        expected.speed_limit_mb = 1000;
        assert!(same(&host.config, &expected), "only speed_limit_mb changed");
        assert_eq!(host.save_attempts, 1);
        assert_eq!(host.aggregate_applied, vec![1000]);
        assert_eq!(model.speed_limit_mb, 1000);
        assert_eq!(model.speed_limit_text(), "1000");
        assert_eq!(model.speed_draft(), None);
        assert_eq!(shell.message, "");

        // Whitespace-only is explicit 0, which saves and applies.
        handle_settings_with(
            &mut host,
            SettingsAction::SpeedLimit("   ".to_owned()),
            &mut model,
            &mut shell,
            false,
            None,
        );
        expected.speed_limit_mb = 0;
        assert!(same(&host.config, &expected));
        assert_eq!(host.save_attempts, 2);
        assert_eq!(host.aggregate_applied, vec![1000, 0]);
        assert_eq!(model.speed_limit_mb, 0);
        assert_eq!(model.speed_limit_text(), "0");
        assert!(host.device_applied.is_empty());

        // Save failure: neither accepted value nor live limiter changes; the
        // draft is replaced by the old accepted value and no success is shown.
        let mut failing = FakeHost::new(trial_config()).failing("disk full (fake)");
        let original = failing.config.clone();
        let mut model = SettingsModel::default();
        let mut shell = ShellModel::default();
        hydrate_from_config(&failing.config, &mut model, &mut shell, false, None);
        handle_settings_with(
            &mut failing,
            SettingsAction::SpeedLimit("25".to_owned()),
            &mut model,
            &mut shell,
            false,
            None,
        );
        assert_eq!(failing.save_attempts, 1);
        assert!(same(&failing.config, &original));
        assert!(failing.aggregate_applied.is_empty());
        assert_eq!(failing.device_applied.len(), 0);
        assert_eq!(model.speed_limit_mb, 7);
        assert_eq!(model.speed_limit_text(), "7");
        assert_eq!(model.speed_draft(), None);
        assert!(shell.message.contains("disk full (fake)"));
        assert!(shell.message.contains('7'));
        assert!(!shell.message.contains("成功"));
        assert_eq!(shell.notice_text, "");
    }

    #[test]
    fn only_exact_connected_sessions_are_online_for_device_writes() {
        let config = trial_config();
        let mut sessions = BTreeMap::new();
        sessions.insert("stored-phone".to_owned(), connected());
        for (key, state) in [
            ("waiting-phone", EngineState::Waiting("scanning".to_owned())),
            ("retry-phone", EngineState::Retrying("timeout".to_owned())),
            ("blocked-phone", EngineState::Blocked("denied".to_owned())),
            ("stopped-phone", EngineState::Stopped),
        ] {
            sessions.insert(key.to_owned(), state);
        }
        let current = |key: &str| if key == "stored-phone" { 25 } else { 99 };
        assert_eq!(
            online_limit_from(&sessions, &config, current, "stored-phone"),
            Some(OnlineLimit {
                current_mb: 25,
                stored_mb: Some(12)
            })
        );
        for key in [
            "waiting-phone",
            "retry-phone",
            "blocked-phone",
            "stopped-phone",
            "stored-phon",
            "stored-phone ",
            " stored-phone",
            "STORED-PHONE",
            "",
            "unknown-phone",
        ] {
            assert_eq!(
                online_limit_from(&sessions, &config, current, key),
                None,
                "{key:?}"
            );
        }
    }

    #[test]
    fn device_limit_persists_only_for_exact_connected_key_then_applies() {
        let mut host = FakeHost::new(trial_config())
            .with_session("phone-A", connected(), 0)
            .with_session("phone-B", connected(), 0)
            .with_session(
                "waiting-phone",
                EngineState::Waiting("scanning".to_owned()),
                3,
            )
            .with_session(
                "retry-phone",
                EngineState::Retrying("timeout".to_owned()),
                4,
            )
            .with_session(
                "blocked-phone",
                EngineState::Blocked("denied".to_owned()),
                5,
            )
            .with_session("stopped-phone", EngineState::Stopped, 6);
        let original = host.config.clone();
        let mut expected = original.clone();
        let mut model = DevicesModel::new();

        // Absent stored key + explicit 25: save, then apply.
        handle_device_with(
            &mut host,
            DevicesAction::DeviceLimitChanged {
                key: "phone-A".to_owned(),
                text: "25".to_owned(),
            },
            &mut model,
        );
        expected
            .device_speed_limits
            .insert("phone-A".to_owned(), 25);
        assert!(
            same(&host.config, &expected),
            "only this device entry changed"
        );
        assert_eq!(host.save_attempts, 1);
        assert_eq!(host.device_applied, vec![("phone-A".to_owned(), 25)]);
        assert!(host.aggregate_applied.is_empty());

        // Same value again: already stored, still a real operation -> apply once, no save.
        handle_device_with(
            &mut host,
            DevicesAction::DeviceLimitChanged {
                key: "phone-A".to_owned(),
                text: "25".to_owned(),
            },
            &mut model,
        );
        assert!(same(&host.config, &expected));
        assert_eq!(host.save_attempts, 1);
        assert_eq!(host.device_applied.len(), 2);
        assert_eq!(host.device_applied[1], ("phone-A".to_owned(), 25));

        // Invalid text: no save, no live apply; accepted effective value remains.
        handle_device_with(
            &mut host,
            DevicesAction::DeviceLimitChanged {
                key: "phone-A".to_owned(),
                text: "bad".to_owned(),
            },
            &mut model,
        );
        assert!(same(&host.config, &expected));
        assert_eq!(host.save_attempts, 1);
        assert_eq!(host.device_applied.len(), 2);
        assert_eq!(host.current.get("phone-A"), Some(&25));

        // Empty text on a stored nonzero value is explicit 0: save and apply.
        handle_device_with(
            &mut host,
            DevicesAction::DeviceLimitChanged {
                key: "phone-A".to_owned(),
                text: "  ".to_owned(),
            },
            &mut model,
        );
        expected.device_speed_limits.insert("phone-A".to_owned(), 0);
        assert!(same(&host.config, &expected));
        assert_eq!(host.save_attempts, 2);
        assert_eq!(host.device_applied.last(), Some(&("phone-A".to_owned(), 0)));

        // Explicit 0 for an absent key must persist (0 differs from never configured).
        handle_device_with(
            &mut host,
            DevicesAction::DeviceLimitChanged {
                key: "phone-B".to_owned(),
                text: "0".to_owned(),
            },
            &mut model,
        );
        expected.device_speed_limits.insert("phone-B".to_owned(), 0);
        assert!(same(&host.config, &expected));
        assert_eq!(host.save_attempts, 3);
        assert_eq!(host.device_applied.last(), Some(&("phone-B".to_owned(), 0)));

        // Out of range clamps to 1000 and persists the clamped value.
        handle_device_with(
            &mut host,
            DevicesAction::DeviceLimitChanged {
                key: "phone-B".to_owned(),
                text: "1200".to_owned(),
            },
            &mut model,
        );
        expected
            .device_speed_limits
            .insert("phone-B".to_owned(), 1000);
        assert!(same(&host.config, &expected));
        assert_eq!(host.save_attempts, 4);
        assert_eq!(
            host.device_applied.last(),
            Some(&("phone-B".to_owned(), 1000))
        );

        // Non-Connected states, prefixes/padding and empty keys never write.
        let saves = host.save_attempts;
        let applied = host.device_applied.len();
        for key in [
            "phone-A ",
            " phone-A",
            "phone-",
            "",
            "   ",
            "waiting-phone",
            "retry-phone",
            "blocked-phone",
            "stopped-phone",
            "unknown-phone",
        ] {
            handle_device_with(
                &mut host,
                DevicesAction::DeviceLimitChanged {
                    key: key.to_owned(),
                    text: "50".to_owned(),
                },
                &mut model,
            );
            assert_eq!(host.save_attempts, saves, "{key:?} must not save");
            assert_eq!(host.device_applied.len(), applied, "{key:?} must not apply");
            assert!(same(&host.config, &expected));
        }
        assert_eq!(model.trust_notice, "");

        // Save failure applies nothing and leaves Config untouched.
        let mut failing = FakeHost::new(trial_config())
            .with_session("fail-phone", connected(), 10)
            .failing("disk full (fake)");
        let original = failing.config.clone();
        handle_device_with(
            &mut failing,
            DevicesAction::DeviceLimitChanged {
                key: "fail-phone".to_owned(),
                text: "30".to_owned(),
            },
            &mut model,
        );
        assert_eq!(failing.save_attempts, 1);
        assert!(same(&failing.config, &original));
        assert!(failing.device_applied.is_empty());
        assert_eq!(failing.current.get("fail-phone"), Some(&10));
    }

    #[test]
    fn trust_actions_are_explicitly_unwired_and_never_erase_records_or_config() {
        let mut host = FakeHost::new(trial_config());
        let original = host.config.clone();
        let mut model = DevicesModel::new();
        model.set_trusted(vec![
            TrustedRecord::new("fp-A", "Phone A", "fingerprint-hint-A", "seen A"),
            TrustedRecord::new("fp-B", "Phone B", "fingerprint-hint-B", "seen B"),
        ]);
        model.set_cleanup_candidates(vec!["fp-B".to_owned()]);
        assert_eq!(model.trusted_count(), 2);

        handle_device_with(
            &mut host,
            DevicesAction::RemoveTrusted {
                fingerprint: "fp-A".to_owned(),
            },
            &mut model,
        );
        assert_eq!(model.trusted_count(), 2, "no trusted record is removed");
        assert_eq!(model.trust_notice, TRUST_REMOVE_UNAVAILABLE);
        assert!(!model.trust_notice.contains("成功"));
        assert_eq!(host.save_attempts, 0);
        assert!(same(&host.config, &original));
        assert!(host.device_applied.is_empty() && host.aggregate_applied.is_empty());

        handle_device_with(&mut host, DevicesAction::ConfirmCleanup, &mut model);
        assert_eq!(
            model.trusted_count(),
            2,
            "cleanup never erases trusted records"
        );
        assert_eq!(model.trust_notice, TRUST_CLEANUP_UNAVAILABLE);
        assert!(!model.trust_notice.contains("成功"));
        assert_eq!(host.save_attempts, 0);
        assert!(same(&host.config, &original));
        assert!(host.device_applied.is_empty() && host.aggregate_applied.is_empty());
    }

    #[test]
    fn explicit_start_applies_configured_aggregate_and_nonempty_device_entries_only_when_called() {
        let mut config = trial_config();
        config.speed_limit_mb = 25;
        config.device_speed_limits.clear();
        config.device_speed_limits.insert("dev-A".to_owned(), 10);
        config.device_speed_limits.insert(" ".to_owned(), 5);
        config.device_speed_limits.insert(String::new(), 7);
        config.device_speed_limits.insert("dev-B".to_owned(), 0);
        config.device_speed_limits.insert("dev-C".to_owned(), 1200);
        let before = format!("{config:?}");
        let mut aggregate = Vec::new();
        let mut devices = Vec::new();
        apply_config_limits(
            &config,
            |mb| aggregate.push(mb),
            |key, mb| devices.push((key.to_owned(), mb)),
        );
        assert_eq!(aggregate, vec![25]);
        assert_eq!(
            devices,
            vec![
                ("dev-A".to_owned(), 10),
                ("dev-B".to_owned(), 0),
                ("dev-C".to_owned(), 1200),
            ],
            "blank keys are skipped; persisted values pass through"
        );
        assert_eq!(
            format!("{config:?}"),
            before,
            "applying limits never edits Config"
        );
    }

    /// r9 现场回归：同一轮同时连着 ADB（串号键）与扫码 LAN（ip:port 键）。在运行中反复
    /// 调高/调低/清零 LAN 会话的逐台限速，只允许 LAN 精确键收到保存与生效调用；ADB 键和
    /// 本机聚合值都不许被带着改（聚合总限速走单独入口，不进任何逐台账本）。
    #[test]
    fn runtime_limit_edits_for_active_lan_key_never_touch_adb_or_aggregate() {
        const ADB: &str = "a6eb08a5";
        const LAN: &str = "192.168.3.123:5740";
        let mut host = FakeHost::new(trial_config())
            .with_session(ADB, connected(), 0)
            .with_session(LAN, connected(), 0);
        let mut model = DevicesModel::new();
        for text in ["9", "3", "0"] {
            handle_device_with(
                &mut host,
                DevicesAction::DeviceLimitChanged {
                    key: LAN.to_owned(),
                    text: text.to_owned(),
                },
                &mut model,
            );
        }
        assert_eq!(
            host.device_applied,
            vec![
                (LAN.to_owned(), 9),
                (LAN.to_owned(), 3),
                (LAN.to_owned(), 0),
            ],
            "每次保存后都要立刻把新值应用到同一个 LAN 账本（含显式清零）"
        );
        assert!(
            host.device_applied.iter().all(|(key, _)| key != ADB),
            "活跃的是 LAN 会话，ADB 的账本不能被路由成目标"
        );
        assert_eq!(host.config.device_speed_limits.get(LAN), Some(&0));
        assert_eq!(host.config.device_speed_limits.get(ADB), None);
        assert_eq!(host.current.get(ADB), Some(&0));
        assert_eq!(host.current.get(LAN), Some(&0));
        assert!(
            host.aggregate_applied.is_empty(),
            "逐台限速不得改本机总限速账本"
        );
        assert_eq!(host.config.speed_limit_mb, 7, "总限速配置也保持不变");
    }
}
