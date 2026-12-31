//! Pin-aware projection and explicit local clearing for the isolated trial.
//!
//! The shared multi-device engine may fall back to LAN discovery even when
//! `Config.device` names an ADB serial. The trial therefore never claims that
//! a pinned device is verified or connected, never switches devices, and the
//! host refuses new starts while a pin is configured. This module only
//! projects that honest pin state into the shell and lets the user explicitly
//! clear the pin while the lifecycle is completely stopped. Clearing edits
//! only the isolated Config through `EngineLifecycle::edit_config`; it never
//! starts or stops an engine, reconnects, switches devices, runs ADB, uses the
//! network, or reads a production config.

use std::io;

use hfx_receiver::config::Config;
use hfx_receiver::engine::EngineState;

use super::lifecycle::{EngineLifecycle, LifecyclePhase, LifecycleSnapshot};
use super::shell::ShellModel;

/// Shown in the shell while stopped; `{pin}` is the trimmed configured serial.
const STOPPED_WARNING: &str =
    "当前试用不保证按此串号建立连接；可显式清除后再启动，未自动切换设备。";
const RUNNING_WAIT_INSTRUCTION: &str = "请先停止接收，再清除指定设备。";
const CLEARED_NOTICE: &str = "已清除指定设备；不会自动重连或切换设备，将在下次显式开始接收时生效。";
const REFUSE_RUNNING: &str = "正在接收中，请先停止接收，再清除指定设备；未修改指定设备。";
const REFUSE_STOPPING: &str = "正在停止接收，请等待完全停止后再清除指定设备；未修改指定设备。";
const REFUSE_UNJOINED: &str = "接收引擎尚未完全停止，暂不能清除指定设备；未修改指定设备。";
const REFUSE_SWITCH_RUNNING: &str = "正在接收中，请先停止接收，再改用其它设备；未修改指定设备。";
const REFUSE_SWITCH_STOPPING: &str =
    "正在停止接收，请等待完全停止后再改用其它设备；未修改指定设备。";
const NO_SWITCH_CANDIDATE: &str = "当前没有唯一可用的 ADB 设备，未修改指定设备。";

/// The configured ADB serial, trimmed exactly like the engine's pin matching.
/// `None` or a blank value means no pin is configured.
pub(super) fn configured_pin(configured: Option<&str>) -> Option<&str> {
    let pin = configured?.trim();
    (!pin.is_empty()).then_some(pin)
}

/// The narrow side-effect surface of this adapter. Production binds it to
/// `EngineLifecycle`; tests bind it to an in-memory fake so no global state or
/// real config is touched.
trait PinHost {
    fn config(&self) -> &Config;
    fn snapshot(&self) -> LifecycleSnapshot;
    fn edit_config(&mut self, edit: &mut dyn FnMut(&mut Config)) -> io::Result<()>;
}

struct LifecycleHost<'a> {
    lifecycle: &'a mut EngineLifecycle,
}

impl PinHost for LifecycleHost<'_> {
    fn config(&self) -> &Config {
        self.lifecycle.config()
    }

    fn snapshot(&self) -> LifecycleSnapshot {
        self.lifecycle.snapshot()
    }

    fn edit_config(&mut self, edit: &mut dyn FnMut(&mut Config)) -> io::Result<()> {
        self.lifecycle.edit_config(|config| edit(config))
    }
}

/// Project only the pinned-device controls into the shell.
///
/// * Stopped (without a live generation) and a valid pin: offer Clear in every
///   connection mode, with the trial's honest guarantee warning. Clear must
///   stay available even for Specified IP, otherwise a pin would be a trap.
/// * Running and Auto: show a designation hint only when the session map has an
///   existing `Waiting` entry under the exact trimmed pin key. The localized
///   waiting text is never inspected. Ask the user to stop first; no Clear is
///   offered while running, and no device is described as verified/connected.
/// * Stopping, non-Auto while running, malformed snapshots, or no valid pin:
///   no pin hint and no action.
/// * `pin_can_switch` is always false: this round never switches devices.
pub(super) fn refresh(
    shell: &mut ShellModel,
    snapshot: &LifecycleSnapshot,
    configured: Option<&str>,
    uses_auto: bool,
) {
    project(shell, snapshot, configured, uses_auto);
}

fn project(
    shell: &mut ShellModel,
    snapshot: &LifecycleSnapshot,
    configured: Option<&str>,
    uses_auto: bool,
) {
    // Always reset first so a stale hint/button from an earlier frame cannot
    // survive a phase, mode or configuration change.
    shell.pin_can_switch = false;
    shell.pin_can_clear = false;
    shell.pin_hint.clear();

    let Some(pin) = configured_pin(configured) else {
        return;
    };

    match snapshot.phase {
        LifecyclePhase::Stopped if snapshot.generation.is_none() => {
            shell.pin_hint = format!("已指定 ADB 串号：{pin}。{STOPPED_WARNING}");
            shell.pin_can_clear = true;
        }
        LifecyclePhase::Running
            if uses_auto
                && snapshot.generation.is_some()
                && matches!(snapshot.sessions.get(pin), Some(EngineState::Waiting(_))) =>
        {
            // Identity is only the exact session-map key plus the Waiting
            // variant. The Waiting payload is localized display text, never
            // parsed, and no other session is treated as the pinned device.
            shell.pin_hint = format!("已指定 ADB 串号：{pin}。{RUNNING_WAIT_INSTRUCTION}");
        }
        LifecyclePhase::Stopped | LifecyclePhase::Running | LifecyclePhase::Stopping => {}
    }
}

/// Pick the only alternative ADB candidate while fully stopped. Returns the
/// single serial different from `configured` (sorted/deduped by caller input).
pub(super) fn switch_candidate(
    snapshot: &LifecycleSnapshot,
    configured: Option<&str>,
    uses_auto: bool,
    candidates: &[String],
) -> Option<String> {
    if !uses_auto || snapshot.phase != LifecyclePhase::Stopped || snapshot.generation.is_some() {
        return None;
    }
    let pin = configured_pin(configured)?;
    // Original Slint semantics: only when the pinned device is absent and
    // there is exactly one other ready ADB device does 「改用这台」 appear.
    if candidates.iter().any(|serial| serial == pin) {
        return None;
    }
    let mut alternatives: Vec<&str> = candidates
        .iter()
        .map(String::as_str)
        .filter(|serial| !serial.is_empty())
        .collect();
    alternatives.sort_unstable();
    alternatives.dedup();
    (alternatives.len() == 1).then(|| alternatives[0].to_owned())
}

/// Project the switch button state computed by [`switch_candidate`].
pub(super) fn apply_switch_candidate(shell: &mut ShellModel, candidate: Option<&str>) {
    shell.pin_can_switch = candidate.is_some();
}

/// 「改用这台」: replace the configured ADB serial with the only alternative
/// ready ADB device while the engine is fully stopped. The caller supplies the
/// freshly queried ADB candidates. No reconnect or start is triggered; the new
/// pin takes effect on the next explicit Start.
pub(super) fn switch_to(
    lifecycle: &mut EngineLifecycle,
    shell: &mut ShellModel,
    candidates: &[String],
    uses_auto: bool,
) {
    let mut host = LifecycleHost { lifecycle };
    switch_with(&mut host, shell, candidates, uses_auto);
}

fn switch_with<H: PinHost>(
    host: &mut H,
    shell: &mut ShellModel,
    candidates: &[String],
    uses_auto: bool,
) {
    let snapshot = host.snapshot();
    if snapshot.phase != LifecyclePhase::Stopped || snapshot.generation.is_some() {
        shell.notice_text.clear();
        shell.message = match snapshot.phase {
            LifecyclePhase::Stopping => REFUSE_SWITCH_STOPPING,
            _ => REFUSE_SWITCH_RUNNING,
        }
        .to_owned();
        let snapshot = host.snapshot();
        project(shell, &snapshot, host.config().device.as_deref(), uses_auto);
        return;
    }
    let configured = host.config().device.clone();
    let Some(pin) = configured_pin(configured.as_deref()) else {
        return;
    };
    let mut alternatives: Vec<&str> = candidates
        .iter()
        .map(String::as_str)
        .filter(|serial| !serial.is_empty() && *serial != pin)
        .collect();
    alternatives.sort_unstable();
    alternatives.dedup();
    if alternatives.len() != 1 {
        shell.notice_text.clear();
        shell.message = NO_SWITCH_CANDIDATE.to_owned();
        let snapshot = host.snapshot();
        project(shell, &snapshot, host.config().device.as_deref(), uses_auto);
        return;
    }
    let serial = alternatives[0].to_owned();
    let mut edit = |config: &mut Config| {
        config.device = Some(serial.clone());
    };
    match host.edit_config(&mut edit) {
        Ok(()) => {
            shell.message.clear();
            shell.notice_text = format!("已改用指定设备：{serial}；将在下次显式开始接收时生效。");
        }
        Err(error) => {
            shell.notice_text.clear();
            shell.message = format!("改用指定设备失败，仍保留原指定设备：{error}");
        }
    }
    let snapshot = host.snapshot();
    project(shell, &snapshot, host.config().device.as_deref(), uses_auto);
}

/// Explicitly clear the isolated Config's pinned device while fully stopped.
///
/// Every guard is re-read from the live lifecycle, never from the view's
/// button flags. `uses_auto` is kept in the signature for the host's hygiene
/// and for re-projecting after the attempt; it deliberately does not gate
/// clearing, because Stopped + valid pin must be clearable in every mode.
/// `EngineLifecycle::edit_config` saves a candidate first and publishes it only
/// on success, so a failed save leaves the in-memory pin untouched. This never
/// starts or reconnects anything: the change applies only to the next explicit
/// start.
pub(super) fn clear(lifecycle: &mut EngineLifecycle, shell: &mut ShellModel, uses_auto: bool) {
    let mut host = LifecycleHost { lifecycle };
    clear_with(&mut host, shell, uses_auto);
}

fn clear_with<H: PinHost>(host: &mut H, shell: &mut ShellModel, uses_auto: bool) {
    let snapshot = host.snapshot();

    if snapshot.phase != LifecyclePhase::Stopped || snapshot.generation.is_some() {
        let refusal = match snapshot.phase {
            LifecyclePhase::Stopping => REFUSE_STOPPING,
            LifecyclePhase::Stopped => REFUSE_UNJOINED,
            LifecyclePhase::Running => REFUSE_RUNNING,
        };
        shell.notice_text.clear();
        shell.message = refusal.to_owned();
        let snapshot = host.snapshot();
        project(shell, &snapshot, host.config().device.as_deref(), uses_auto);
        return;
    }

    let configured = host.config().device.clone();
    if configured_pin(configured.as_deref()).is_none() {
        // Nothing valid to clear: no write and no feedback change. A second
        // click after success must not erase the success notice.
        let snapshot = host.snapshot();
        project(shell, &snapshot, host.config().device.as_deref(), uses_auto);
        return;
    }

    let mut edit = |config: &mut Config| {
        config.device = None;
    };
    match host.edit_config(&mut edit) {
        Ok(()) => {
            shell.message.clear();
            shell.notice_text = CLEARED_NOTICE.to_owned();
        }
        Err(error) => {
            shell.notice_text.clear();
            shell.message = format!("清除指定设备失败，仍保留原指定设备：{error}");
        }
    }

    // Re-project from the actual post-attempt config and lifecycle: on success
    // the hint/button disappear; on failure the pin hint and Clear remain so
    // the user can retry.
    let snapshot = host.snapshot();
    project(shell, &snapshot, host.config().device.as_deref(), uses_auto);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PIN: &str = "ADB-SYNTH-A1";
    const OTHER: &str = "ADB-SYNTH-B2";
    const LOCALIZED_REASON: &str = "本地化等待原因-不能作为身份";

    fn snapshot(
        phase: LifecyclePhase,
        generation: Option<u64>,
        sessions: &[(&str, EngineState)],
    ) -> LifecycleSnapshot {
        let mut map = BTreeMap::new();
        for (key, state) in sessions {
            map.insert((*key).to_owned(), state.clone());
        }
        LifecycleSnapshot {
            phase,
            generation,
            sessions: map,
        }
    }

    fn stopped() -> LifecycleSnapshot {
        snapshot(LifecyclePhase::Stopped, None, &[])
    }

    fn running(sessions: &[(&str, EngineState)]) -> LifecycleSnapshot {
        snapshot(LifecyclePhase::Running, Some(7), sessions)
    }

    fn stopping() -> LifecycleSnapshot {
        snapshot(LifecyclePhase::Stopping, Some(7), &[])
    }

    fn waiting(reason: &str) -> EngineState {
        EngineState::Waiting(reason.to_owned())
    }

    /// Synthetic config with distinctive unrelated fields so every test can
    /// prove that only `device` changes. No path here exists or is read.
    fn pinned_config(pin: &str) -> Config {
        let mut config = Config::default();
        config.receive_dir = PathBuf::from("Z:/synthetic-pin-fixture/never-created/receive");
        config.port = 6123;
        config.adb_path = Some(PathBuf::from("Z:/synthetic-pin-fixture/adb.exe"));
        config.device = Some(pin.to_owned());
        config.service_component = "synthetic.pin.fixture/.Service".to_owned();
        config.minimize_to_tray = false;
        config.max_devices = 4;
        config.sendto = false;
        config.speed_limit_mb = 17;
        config
            .device_speed_limits
            .insert("limit-key-A".to_owned(), 9);
        config
            .device_speed_limits
            .insert("limit-key-B".to_owned(), 0);
        config.secure_pairing = true;
        config.xfer_win_pos = Some((12, 34));
        config.theme_mode = 2;
        config.use_system_accent = true;
        config
    }

    fn same_config(a: &Config, b: &Config) -> bool {
        format!("{a:?}") == format!("{b:?}")
    }

    /// View state left behind by an earlier frame that allowed both buttons.
    fn stale_shell() -> ShellModel {
        let mut shell = ShellModel::default();
        shell.pin_hint = "stale pin hint from an earlier frame".to_owned();
        shell.pin_can_switch = true;
        shell.pin_can_clear = true;
        shell
    }

    fn assert_no_pin_controls(
        snapshot: &LifecycleSnapshot,
        configured: Option<&str>,
        uses_auto: bool,
    ) {
        let mut shell = stale_shell();
        shell.message = "existing message".to_owned();
        shell.notice_text = "existing notice".to_owned();
        refresh(&mut shell, snapshot, configured, uses_auto);
        assert_eq!(shell.pin_hint, "");
        assert!(!shell.pin_can_clear);
        assert!(!shell.pin_can_switch);
        // Projection never fabricates or erases unrelated operation feedback.
        assert_eq!(shell.message, "existing message");
        assert_eq!(shell.notice_text, "existing notice");
    }

    struct FakeHost {
        config: Config,
        snapshot: LifecycleSnapshot,
        save_error: Option<String>,
        save_attempts: usize,
    }

    impl FakeHost {
        fn stopped(device: Option<&str>, snapshot: LifecycleSnapshot) -> Self {
            let mut config = pinned_config("");
            config.device = device.map(str::to_owned);
            Self {
                config,
                snapshot,
                save_error: None,
                save_attempts: 0,
            }
        }
    }

    impl PinHost for FakeHost {
        fn config(&self) -> &Config {
            &self.config
        }

        fn snapshot(&self) -> LifecycleSnapshot {
            self.snapshot.clone()
        }

        fn edit_config(&mut self, edit: &mut dyn FnMut(&mut Config)) -> io::Result<()> {
            self.save_attempts += 1;
            if let Some(message) = &self.save_error {
                return Err(io::Error::other(message.clone()));
            }
            // Same transaction shape as EngineLifecycle::edit_config: edit a
            // candidate and publish only after the save would succeed.
            let mut candidate = self.config.clone();
            edit(&mut candidate);
            self.config = candidate;
            Ok(())
        }
    }

    struct TempFixture {
        root: PathBuf,
    }

    impl TempFixture {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let base = std::env::temp_dir();
            loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let root = base.join(format!("hfx-cpui-pin-{tag}-{}-{id}", std::process::id()));
                match std::fs::create_dir(&root) {
                    Ok(()) => return Self { root },
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => panic!("could not prepare synthetic temp fixture: {error}"),
                }
            }
        }
    }

    impl Drop for TempFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn configured_pin_trims_like_the_engine_and_rejects_only_blank_values() {
        assert_eq!(configured_pin(Some(" ADB-SYNTH-A1 ")), Some(PIN));
        assert_eq!(configured_pin(Some("\tADB-SYNTH-A1\r\n")), Some(PIN));
        assert_eq!(configured_pin(Some(PIN)), Some(PIN));
        assert_eq!(configured_pin(Some("adb-synth-a1")), Some("adb-synth-a1"));
        assert_eq!(
            configured_pin(Some("192.168.1.5:5555")),
            Some("192.168.1.5:5555")
        );
        assert_eq!(configured_pin(Some("emulator-5554")), Some("emulator-5554"));
        for blank in [None, Some(""), Some(" "), Some("\t\r\n"), Some("  \t  ")] {
            assert_eq!(configured_pin(blank), None, "{blank:?} is not a pin");
        }
    }

    #[test]
    fn stopped_projection_offers_clear_in_every_connection_mode_and_states_the_risk() {
        for uses_auto in [true, false] {
            for configured in [Some(PIN), Some("  ADB-SYNTH-A1  ")] {
                let mut shell = stale_shell();
                shell.message = "existing message".to_owned();
                shell.notice_text = "existing notice".to_owned();
                refresh(&mut shell, &stopped(), configured, uses_auto);
                assert_eq!(
                    shell.pin_hint,
                    format!("已指定 ADB 串号：{PIN}。{STOPPED_WARNING}")
                );
                for required in [
                    PIN,
                    "当前试用不保证按此串号建立连接；可显式清除后再启动，未自动切换设备。",
                ] {
                    assert!(shell.pin_hint.contains(required), "missing {required:?}");
                }
                for forbidden in ["已验证", "已连接", "成功"] {
                    assert!(!shell.pin_hint.contains(forbidden));
                }
                assert!(shell.pin_can_clear, "stopped clear must not depend on mode");
                assert!(!shell.pin_can_switch);
                assert_eq!(shell.message, "existing message");
                assert_eq!(shell.notice_text, "existing notice");
            }
        }
    }

    #[test]
    fn missing_or_blank_pin_never_offers_a_hint_or_clear() {
        for configured in [None, Some(""), Some(" "), Some("\t\r\n")] {
            for uses_auto in [true, false] {
                assert_no_pin_controls(&stopped(), configured, uses_auto);
                assert_no_pin_controls(
                    &running(&[(PIN, waiting(LOCALIZED_REASON))]),
                    configured,
                    uses_auto,
                );
            }
        }
        // A padded value is the same trimmed pin the engine uses.
        let mut shell = stale_shell();
        refresh(&mut shell, &stopped(), Some("  ADB-SYNTH-A1  "), false);
        assert!(shell.pin_can_clear);
        assert!(shell.pin_hint.contains(PIN));
    }

    #[test]
    fn running_auto_hint_requires_exact_pin_key_waiting_and_never_echoes_localized_text() {
        let snapshots = [
            running(&[(PIN, waiting(&format!("{LOCALIZED_REASON} {OTHER}")))]),
            running(&[
                (OTHER, EngineState::Connected(vec!["USB".to_owned()])),
                (PIN, waiting(LOCALIZED_REASON)),
            ]),
        ];
        for state in &snapshots {
            for configured in [Some(PIN), Some("  ADB-SYNTH-A1  ")] {
                let mut shell = stale_shell();
                shell.message = "existing message".to_owned();
                shell.notice_text = "existing notice".to_owned();
                refresh(&mut shell, state, configured, true);
                assert_eq!(
                    shell.pin_hint,
                    format!("已指定 ADB 串号：{PIN}。{RUNNING_WAIT_INSTRUCTION}")
                );
                assert!(shell.pin_hint.contains("请先停止接收"));
                assert!(shell.pin_hint.contains(PIN));
                assert!(!shell.pin_hint.contains(LOCALIZED_REASON));
                assert!(!shell.pin_hint.contains(OTHER));
                for claim in ["已验证", "已连接", "已就绪", "连接成功", "成功"] {
                    assert!(!shell.pin_hint.contains(claim), "must not claim {claim}");
                }
                assert!(!shell.pin_can_clear, "no clear while running");
                assert!(!shell.pin_can_switch);
                assert_eq!(shell.message, "existing message");
                assert_eq!(shell.notice_text, "existing notice");
            }
        }
    }

    #[test]
    fn running_hint_is_withheld_for_other_keys_states_modes_and_malformed_snapshots() {
        let exact_waiting = waiting(LOCALIZED_REASON);
        // Same prefix, padded, different case and empty keys are not the pin.
        for key in [
            "ADB-SYNTH-A1-2",
            "ADB-SYNTH-A1 ",
            " ADB-SYNTH-A1",
            "adb-synth-a1",
            "",
            OTHER,
        ] {
            assert_no_pin_controls(&running(&[(key, exact_waiting.clone())]), Some(PIN), true);
        }
        // A localized reason naming the pin under another key is not identity.
        assert_no_pin_controls(
            &running(&[(
                OTHER,
                waiting(&format!("配置里指定的是 {PIN}，当前 adb 里没有任何手机")),
            )]),
            Some(PIN),
            true,
        );
        // Only an existing Waiting variant at the pin key qualifies.
        for state in [
            EngineState::Connected(vec!["USB".to_owned()]),
            EngineState::Retrying("retry".to_owned()),
            EngineState::Blocked("blocked".to_owned()),
            EngineState::Stopped,
        ] {
            assert_no_pin_controls(&running(&[(PIN, state)]), Some(PIN), true);
        }
        // uses_auto limits only the Running hint; Stopped clear is separate.
        assert_no_pin_controls(&running(&[(PIN, exact_waiting.clone())]), Some(PIN), false);
        // Running without a live generation is not a trustworthy snapshot.
        assert_no_pin_controls(
            &snapshot(LifecyclePhase::Running, None, &[(PIN, exact_waiting)]),
            Some(PIN),
            true,
        );
    }

    #[test]
    fn stopping_and_inconsistent_stopped_generation_never_offer_pin_controls() {
        let cases = [
            stopping(),
            snapshot(
                LifecyclePhase::Stopping,
                Some(7),
                &[(PIN, waiting(LOCALIZED_REASON))],
            ),
            snapshot(LifecyclePhase::Stopping, Some(7), &[]),
            snapshot(LifecyclePhase::Stopped, Some(9), &[]),
            snapshot(
                LifecyclePhase::Stopped,
                Some(9),
                &[(PIN, waiting(LOCALIZED_REASON))],
            ),
        ];
        for state in &cases {
            for uses_auto in [true, false] {
                assert_no_pin_controls(state, Some(PIN), uses_auto);
            }
        }
    }

    #[test]
    fn clear_refuses_live_stopping_or_unjoined_state_without_saving_and_resyncs_view() {
        let exact = waiting(LOCALIZED_REASON);
        let cases = [
            (running(&[(PIN, exact.clone())]), true, REFUSE_RUNNING),
            (running(&[(PIN, exact.clone())]), false, REFUSE_RUNNING),
            (
                running(&[(OTHER, EngineState::Connected(vec!["USB".to_owned()]))]),
                true,
                REFUSE_RUNNING,
            ),
            (stopping(), true, REFUSE_STOPPING),
            (stopping(), false, REFUSE_STOPPING),
            (
                snapshot(LifecyclePhase::Stopping, Some(7), &[(PIN, exact.clone())]),
                true,
                REFUSE_STOPPING,
            ),
            (
                snapshot(LifecyclePhase::Stopped, Some(9), &[]),
                true,
                REFUSE_UNJOINED,
            ),
            (
                snapshot(LifecyclePhase::Stopped, Some(9), &[]),
                false,
                REFUSE_UNJOINED,
            ),
        ];
        for (state, uses_auto, expected_message) in cases {
            let original = pinned_config(PIN);
            let mut host = FakeHost::stopped(Some(PIN), state.clone());
            // Stale view left by a previous stopped frame offered both buttons.
            let mut shell = stale_shell();
            shell.notice_text = "stale prior result".to_owned();
            clear_with(&mut host, &mut shell, uses_auto);
            assert_eq!(
                host.save_attempts, 0,
                "no save attempt in {:?}",
                state.phase
            );
            assert!(
                same_config(&host.config, &original),
                "config must be untouched"
            );
            assert_eq!(host.config.device.as_deref(), Some(PIN));
            assert_eq!(shell.message, expected_message);
            assert!(!shell.message.contains("已清除"));
            assert!(!shell.message.contains("成功"));
            assert_eq!(
                shell.notice_text, "",
                "stale success must not survive refusal"
            );
            assert!(!shell.pin_can_clear, "refused state must resync Clear off");
            assert!(!shell.pin_can_switch);
            if state.phase == LifecyclePhase::Running
                && uses_auto
                && matches!(state.sessions.get(PIN), Some(EngineState::Waiting(_)))
            {
                assert_eq!(
                    shell.pin_hint,
                    format!("已指定 ADB 串号：{PIN}。{RUNNING_WAIT_INSTRUCTION}")
                );
            } else {
                assert_eq!(shell.pin_hint, "");
            }
        }
    }

    #[test]
    fn clear_without_a_valid_pin_is_a_silent_noop_and_preserves_feedback_and_config() {
        for device in [None, Some(""), Some("   "), Some("\t\r\n")] {
            let mut config = pinned_config(PIN);
            config.device = device.map(str::to_owned);
            let original = config.clone();
            let mut host = FakeHost {
                config,
                snapshot: stopped(),
                save_error: Some("must not be called".to_owned()),
                save_attempts: 0,
            };
            for uses_auto in [true, false] {
                let mut shell = stale_shell();
                shell.message = "existing message".to_owned();
                shell.notice_text = "existing unrelated notice".to_owned();
                clear_with(&mut host, &mut shell, uses_auto);
                assert_eq!(host.save_attempts, 0);
                assert!(same_config(&host.config, &original));
                assert_eq!(host.config.device.as_deref(), device);
                assert_eq!(shell.message, "existing message");
                assert_eq!(shell.notice_text, "existing unrelated notice");
                assert_eq!(shell.pin_hint, "");
                assert!(!shell.pin_can_clear);
                assert!(!shell.pin_can_switch);
            }
        }
    }

    #[test]
    fn failed_save_keeps_every_field_and_pin_controls_for_retry() {
        for uses_auto in [true, false] {
            let original = pinned_config(PIN);
            let mut host = FakeHost {
                config: original.clone(),
                snapshot: stopped(),
                save_error: Some("disk full (synthetic)".to_owned()),
                save_attempts: 0,
            };
            let mut shell = stale_shell();
            refresh(
                &mut shell,
                &host.snapshot,
                host.config.device.as_deref(),
                uses_auto,
            );
            assert!(shell.pin_can_clear);
            shell.notice_text = "stale prior success".to_owned();
            shell.message = "stale prior error".to_owned();
            clear_with(&mut host, &mut shell, uses_auto);
            assert_eq!(host.save_attempts, 1, "the save was attempted");
            assert!(
                same_config(&host.config, &original),
                "failed save must not change memory"
            );
            assert_eq!(host.config.device.as_deref(), Some(PIN));
            assert!(shell.message.contains("disk full (synthetic)"));
            assert!(shell.message.contains("仍保留原指定设备"));
            assert!(!shell.message.contains("已清除"));
            assert!(!shell.message.contains("成功"));
            assert_eq!(
                shell.notice_text, "",
                "no success notice may survive failure"
            );
            assert_eq!(
                shell.pin_hint,
                format!("已指定 ADB 串号：{PIN}。{STOPPED_WARNING}")
            );
            assert!(
                shell.pin_can_clear,
                "failed clear stays retryable while stopped"
            );
            assert!(!shell.pin_can_switch);
        }
    }

    #[test]
    fn clear_saves_only_device_none_in_every_mode_and_announces_next_explicit_start() {
        for uses_auto in [true, false] {
            let original = pinned_config(PIN);
            let mut expected = original.clone();
            expected.device = None;
            let mut host = FakeHost {
                config: original.clone(),
                snapshot: stopped(),
                save_error: None,
                save_attempts: 0,
            };
            let mut shell = stale_shell();
            refresh(
                &mut shell,
                &stopped(),
                host.config.device.as_deref(),
                uses_auto,
            );
            assert!(
                shell.pin_can_clear,
                "even Specified IP/non-Auto may clear while stopped"
            );
            assert_eq!(
                shell.pin_hint,
                format!("已指定 ADB 串号：{PIN}。{STOPPED_WARNING}")
            );
            shell.message = "stale prior error".to_owned();
            clear_with(&mut host, &mut shell, uses_auto);
            assert_eq!(host.save_attempts, 1);
            assert!(
                same_config(&host.config, &expected),
                "only device changes to None"
            );
            assert_eq!(host.config.device, None);
            assert_eq!(host.snapshot.phase, LifecyclePhase::Stopped);
            assert_eq!(host.snapshot.generation, None);
            assert_eq!(shell.message, "");
            assert_eq!(shell.notice_text, CLEARED_NOTICE);
            assert!(shell.notice_text.contains("下次显式开始接收时生效"));
            assert!(shell.notice_text.contains("不会自动重连或切换设备"));
            assert!(!shell.notice_text.contains("成功"));
            assert_eq!(shell.pin_hint, "", "cleared pin hint disappears on success");
            assert!(!shell.pin_can_clear);
            assert!(!shell.pin_can_switch);

            // A duplicated click after success is a no-op: no second save and
            // the success notice from the first click is still visible.
            clear_with(&mut host, &mut shell, uses_auto);
            assert_eq!(host.save_attempts, 1);
            assert!(same_config(&host.config, &expected));
            assert_eq!(shell.notice_text, CLEARED_NOTICE);
            assert_eq!(shell.message, "");
            assert_eq!(shell.pin_hint, "");
            assert!(!shell.pin_can_clear);
            assert!(!shell.pin_can_switch);
        }
    }

    #[test]
    fn real_lifecycle_clear_persists_only_device_none_to_a_synthetic_isolated_profile() {
        let fixture = TempFixture::new("save-ok");
        let path = fixture.root.join("config.ini");
        let original = pinned_config(PIN);
        let mut expected = original.clone();
        expected.device = None;
        let mut lifecycle = EngineLifecycle::new(
            original.clone(),
            &path,
            fixture.root.join("unused-adb-search-dir"),
        );
        let mut shell = stale_shell();
        refresh(
            &mut shell,
            &lifecycle.snapshot(),
            lifecycle.config().device.as_deref(),
            false,
        );
        assert!(
            shell.pin_can_clear,
            "Stopped clear is independent of uses_auto"
        );
        shell.message = "stale prior error".to_owned();

        clear(&mut lifecycle, &mut shell, false);

        assert_eq!(lifecycle.config().device, None);
        assert!(same_config(lifecycle.config(), &expected));
        let after = lifecycle.snapshot();
        assert_eq!(after.phase, LifecyclePhase::Stopped);
        assert_eq!(after.generation, None);
        assert!(after.sessions.is_empty());
        assert_eq!(shell.message, "");
        assert_eq!(shell.notice_text, CLEARED_NOTICE);
        assert_eq!(shell.pin_hint, "");
        assert!(!shell.pin_can_clear);
        assert!(!shell.pin_can_switch);

        let saved = std::fs::read_to_string(&path).expect("synthetic isolated config was saved");
        assert!(
            saved.lines().any(|line| line.trim() == "device ="),
            "saved device line must be empty: {saved}"
        );
        assert!(
            !saved.contains(PIN),
            "cleared serial must not remain in the saved profile"
        );
        assert!(saved.lines().any(|line| line.trim() == "speed_limit = 17"));
        let reloaded = Config::load(&path);
        assert_eq!(reloaded.device, None);
        assert_eq!(reloaded.port, 6123);
        assert_eq!(reloaded.speed_limit_mb, 17);
        assert_eq!(reloaded.device_speed_limits.get("limit-key-A"), Some(&9));
        assert_eq!(reloaded.device_speed_limits.get("limit-key-B"), Some(&0));
        assert!(reloaded.secure_pairing);
        assert_eq!(reloaded.theme_mode, 2);
        assert_eq!(reloaded.xfer_win_pos, Some((12, 34)));
    }

    #[test]
    fn real_lifecycle_save_failure_keeps_memory_and_pin_controls_without_a_false_success() {
        let fixture = TempFixture::new("save-fail");
        // The destination is a directory, so the real fs::write in Config::save
        // fails. Only this synthetic temp path is involved.
        let path = fixture.root.join("config.ini");
        std::fs::create_dir(&path).expect("synthetic failing destination");
        let original = pinned_config(PIN);
        let mut lifecycle = EngineLifecycle::new(
            original.clone(),
            &path,
            fixture.root.join("unused-adb-search-dir"),
        );
        let mut shell = ShellModel::default();
        refresh(
            &mut shell,
            &lifecycle.snapshot(),
            lifecycle.config().device.as_deref(),
            true,
        );
        assert!(shell.pin_can_clear);
        shell.notice_text = "stale prior success".to_owned();

        clear(&mut lifecycle, &mut shell, true);

        assert!(
            same_config(lifecycle.config(), &original),
            "EngineLifecycle::edit_config must not publish a failed candidate"
        );
        assert_eq!(lifecycle.config().device.as_deref(), Some(PIN));
        let after = lifecycle.snapshot();
        assert_eq!(after.phase, LifecyclePhase::Stopped);
        assert_eq!(after.generation, None);
        assert!(!shell.message.is_empty(), "the save error must be surfaced");
        assert!(shell.message.contains("仍保留原指定设备"));
        assert!(!shell.message.contains("已清除"));
        assert!(!shell.message.contains("成功"));
        assert_eq!(
            shell.notice_text, "",
            "failure must not leave a green notice"
        );
        assert_eq!(
            shell.pin_hint,
            format!("已指定 ADB 串号：{PIN}。{STOPPED_WARNING}")
        );
        assert!(
            shell.pin_can_clear,
            "retry remains possible after a failed save"
        );
        assert!(!shell.pin_can_switch);
        assert!(
            std::fs::read_dir(&path).unwrap().next().is_none(),
            "the synthetic destination directory must remain untouched"
        );
    }

    #[test]
    fn switch_replaces_pin_only_for_one_alternative_while_stopped() {
        let mut host = FakeHost::stopped(Some(PIN), stopped());
        let mut shell = stale_shell();
        // No candidate / multiple candidates / only the current pin: refuse and keep config.
        let reject_cases: [Vec<String>; 3] = [
            vec![],
            vec![OTHER.to_owned(), "ADB-SYNTH-C3".to_owned()],
            vec![PIN.to_owned()],
        ];
        for candidates in reject_cases {
            switch_with(&mut host, &mut shell, &candidates, true);
            assert_eq!(host.config.device.as_deref(), Some(PIN));
            assert_eq!(host.save_attempts, 0);
            assert!(!shell.message.is_empty());
            assert!(shell.notice_text.is_empty());
        }
        // Exactly one other ready ADB device: switch pin, keep unrelated config intact.
        switch_with(&mut host, &mut shell, &[OTHER.to_owned()], true);
        assert_eq!(host.config.device.as_deref(), Some(OTHER));
        assert_eq!(host.save_attempts, 1);
        assert!(shell.message.is_empty());
        assert!(shell.notice_text.contains("已改用指定设备"));
        assert!(shell.notice_text.contains(OTHER));
        assert!(same_config(&pinned_config(PIN), &host.config) == false);
        // Stop guard: rendering/switch must not touch config while running.
        let mut running_host = FakeHost::stopped(Some(PIN), running(&[]));
        let mut running_shell = stale_shell();
        switch_with(
            &mut running_host,
            &mut running_shell,
            &[OTHER.to_owned()],
            true,
        );
        assert_eq!(running_host.config.device.as_deref(), Some(PIN));
        assert_eq!(running_host.save_attempts, 0);
        assert!(running_shell.message.contains("正在接收中"));
    }

    #[test]
    fn switch_candidate_is_offered_only_for_one_distinct_ready_serial() {
        let stopped = stopped();
        assert_eq!(
            switch_candidate(&stopped, Some(PIN), true, &[OTHER.to_owned()]),
            Some(OTHER.to_owned())
        );
        // Current pin still present + another device => ambiguous, no switch.
        assert_eq!(
            switch_candidate(
                &stopped,
                Some(PIN),
                true,
                &[PIN.to_owned(), OTHER.to_owned()]
            ),
            None
        );
        assert_eq!(
            switch_candidate(&stopped, Some(PIN), true, &[PIN.to_owned()]),
            None
        );
        // Not offered while running/stopping, in non-Auto mode, or with no pin.
        assert_eq!(
            switch_candidate(&running(&[]), Some(PIN), true, &[OTHER.to_owned()]),
            None
        );
        assert_eq!(
            switch_candidate(&stopped, Some(PIN), false, &[OTHER.to_owned()]),
            None
        );
        assert_eq!(
            switch_candidate(&stopped, None, true, &[OTHER.to_owned()]),
            None
        );
        let mut shell = stale_shell();
        apply_switch_candidate(&mut shell, Some(OTHER));
        assert!(shell.pin_can_switch);
        apply_switch_candidate(&mut shell, None);
        assert!(!shell.pin_can_switch);
        // Rendering function itself still resets to no switch until the host projects candidates.
        refresh(&mut shell, &stopped, Some(PIN), true);
        assert!(!shell.pin_can_switch);
    }
}
