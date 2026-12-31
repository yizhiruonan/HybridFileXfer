//! Read-only projection of the lifecycle snapshot and the existing CPUI pilot
//! telemetry into the main view (task-15).
//!
//! Two layers, deliberately separated:
//!
//! * Pure dynamic projection: project(snapshot, telemetry) -> DeviceProjection.
//!   DeviceTelemetry is only display input (names, received/session bytes and
//!   effective per-device limit) keyed by the exact full session key. It can be
//!   built by a mock in tests or by the host from any future read-only source.
//! * Production adapter: read_production_telemetry(snapshot) reads the existing
//!   hfx_receiver receiver/ratelimit telemetry without changing any value. The
//!   required entry point refresh(view, snapshot) runs that adapter and applies
//!   the projection to MainView.
//!
//! State rules kept from the locked Slint snapshot:
//! * Only snapshot.is_running() is live. Stopped and Stopping remove every
//!   device row, clear the channel summary and show the idle receive header.
//!   An EngineState::Stopped entry inside an otherwise Running snapshot is not
//!   a live device and is omitted as well.
//! * EngineState is the only source of DeviceState. Waiting, Retrying and
//!   Blocked are never Connected and never get an editable limit box.
//! * Progress bytes are display-only. They format the card's rate text exactly
//!   like the baseline human(session_bytes). There is no total/completion
//!   input here, and bytes received never upgrade a state or mark a transfer
//!   finished.
//! * Device rows keep the full, untrimmed session key. Display names may fall
//!   back to the IP/first eight characters, but telemetry and draft matching
//!   always use the complete key.
//! * The trusted-device table and its cleanup state are never written here.
//!   Unrelated shell/settings fields (tab, message, notice, pin hint, receive
//!   directory draft, theme) are left alone. Device limit drafts inside
//!   DevicesModel are preserved across live refreshes by sync_devices; only
//!   ordinary live rows are sent to it, so a truly stopped process detaches
//!   its device slots (and, per DevicesModel's own contract, drafts attached
//!   to slots that disappear).
//!
//! Peer names: the locked hfx_receiver crate exposes no live, read-only peer
//! name feed. Adb::device_name starts an adb process and the pairing handshake
//! name is not live telemetry, so this module never calls either and starts no
//! lookup thread. Production rows use the already implemented IP/serial
//! fallback. A host that later obtains names through an existing cache can use
//! refresh_with_names or fill DeviceTelemetry.names for the pure path.

use std::collections::BTreeMap;

use hfx_receiver::engine::EngineState;
use hfx_receiver::ratelimit;
use hfx_receiver::receiver;

use super::devices::{DeviceRow, DeviceState};
use super::lifecycle::LifecycleSnapshot;
use super::main_view::MainView;
use super::status_projection::{self, Header};

/// Dynamic, read-only inputs for one projection frame. All maps are keyed by
/// the complete session key. Missing entries mean: no resolved display name
/// (use fallback), zero received bytes, effective limit 0 MB/s.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct DeviceTelemetry {
    /// Optional resolved display names, keyed by the exact full session key.
    pub names: BTreeMap<String, String>,
    /// Session bytes received for the card's rate/amount text. This is the
    /// fourth element of ProgressState::snapshot() (received during this
    /// session, including the resume baseline). It is never a completion flag.
    pub received_bytes: BTreeMap<String, u64>,
    /// Current effective per-device configured limit in MB/s (never a draft).
    pub limit_mb: BTreeMap<String, i32>,
}

/// Pure result of one projection. rows are in full-key sorted order (BTreeMap)
/// and are empty unless the lifecycle phase is Running. header is the existing
/// status_projection::header result for the receive title/subtitle/kind and the
/// channel summary shown at the bottom of the Devices page.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct DeviceProjection {
    pub rows: Vec<DeviceRow>,
    pub header: Header,
}

/// Pure dynamic projection: no globals, no I/O, no clocks, no threads. The
/// same snapshot and telemetry always produce the same rows and header.
pub(super) fn project(
    snapshot: &LifecycleSnapshot,
    telemetry: &DeviceTelemetry,
) -> DeviceProjection {
    let header = status_projection::header(snapshot, &telemetry.names);
    let mut rows = Vec::new();

    if snapshot.is_running() {
        // LifecycleSnapshot.sessions is a BTreeMap, so iteration is already
        // sorted by the complete session key, matching the baseline tick.
        for (key, engine_state) in &snapshot.sessions {
            let state = match engine_state {
                EngineState::Connected(_) => DeviceState::Connected,
                EngineState::Waiting(_) => DeviceState::Waiting,
                EngineState::Retrying(_) => DeviceState::Retrying,
                EngineState::Blocked(_) => DeviceState::Blocked,
                // Lifecycle normally removes Stopped keys itself. Never show a
                // terminal callback as a live device even in a synthetic map.
                EngineState::Stopped => continue,
            };

            let name = telemetry
                .names
                .get(key)
                .filter(|name| !name.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| status_projection::fallback_name(key));

            // Baseline card text is human(session_bytes): received/session
            // bytes, not a speed and not a completion percentage. The state
            // above is never derived from these bytes.
            let received = telemetry.received_bytes.get(key).copied().unwrap_or(0);
            let rate = receiver::human_bytes(received);

            // Only a genuinely Connected row exposes the editable host limit.
            // For every other state the baseline passes an empty limit_text
            // so the disabled box shows the placeholder. Missing/negative
            // telemetry is normalized to unlimited (0) for a Connected row.
            let limit_text = if state.is_connected() {
                telemetry
                    .limit_mb
                    .get(key)
                    .copied()
                    .unwrap_or(0)
                    .max(0)
                    .to_string()
            } else {
                String::new()
            };

            rows.push(DeviceRow::new(key.clone(), name, state, rate, limit_text));
        }
    }

    DeviceProjection { rows, header }
}

/// Production telemetry adapter. Reads only existing public, read-only
/// telemetry for live keys while the lifecycle is Running:
/// * receiver::progress_for(key).snapshot().3 is the session bytes shown by the
///   baseline device card. The file name/progress/total tuple members are
///   intentionally ignored here.
/// * ratelimit::device_limit(key).configured_mb() is the effective limit, read
///   only for Connected rows (the only rows that display it).
///
/// Both existing accessors lazily create their default entry for an unseen
/// key; this adapter never calls any setter/adopt/reset and never persists
/// anything. It does not run ADB, network, filesystem or worker-thread work.
/// For Stopped/Stopping it returns empty telemetry without touching either
/// registry, because no row is live and only the idle header is projected.
pub(super) fn read_production_telemetry(snapshot: &LifecycleSnapshot) -> DeviceTelemetry {
    let mut telemetry = DeviceTelemetry::default();
    if !snapshot.is_running() {
        return telemetry;
    }
    for (key, engine_state) in &snapshot.sessions {
        if matches!(engine_state, EngineState::Stopped) {
            continue;
        }
        let progress = receiver::progress_for(key);
        let (_, _, _, session_bytes, _) = progress.snapshot();
        telemetry.received_bytes.insert(key.clone(), session_bytes);
        if matches!(engine_state, EngineState::Connected(_)) {
            telemetry
                .limit_mb
                .insert(key.clone(), ratelimit::device_limit(key).configured_mb());
        }
    }
    // names stays empty: see module docs; rows fall back to IP/serial.
    telemetry
}

/// Pure application step: projects then writes only the receive header fields
/// of ShellModel, the channel summary and the device rows. It never touches
/// the trusted list, cleanup confirmation, trust notice, shell navigation or
/// drafts, dir text, messages, pins or theme, and it never touches settings.
pub(super) fn apply_projection(
    view: &mut MainView,
    snapshot: &LifecycleSnapshot,
    telemetry: &DeviceTelemetry,
) -> DeviceProjection {
    let projection = project(snapshot, telemetry);
    let running = snapshot.is_running();

    view.shell.running = running;
    view.shell.status_kind = projection.header.kind;
    view.shell.status_title.clone_from(&projection.header.title);
    view.shell
        .status_sub
        .clone_from(&projection.header.subtitle);
    view.devices
        .set_channel_summary(projection.header.channel_summary.clone());
    view.devices.sync_devices(projection.rows.iter().cloned());

    projection
}

/// Pure-application helper for callers/tests that already have dynamic
/// telemetry (mocks included). Production uses refresh below.
pub(super) fn refresh_with_telemetry(
    view: &mut MainView,
    snapshot: &LifecycleSnapshot,
    telemetry: &DeviceTelemetry,
) {
    let _ = apply_projection(view, snapshot, telemetry);
}

/// Production refresh with externally supplied resolved names (for example a
/// host-owned device_names cache). Telemetry numbers still come from the real
/// read-only engine accessors; names are matched only by exact full key.
pub(super) fn refresh_with_names(
    view: &mut MainView,
    snapshot: &LifecycleSnapshot,
    names: &BTreeMap<String, String>,
) {
    let mut telemetry = read_production_telemetry(snapshot);
    telemetry.names.clone_from(names);
    let _ = apply_projection(view, snapshot, &telemetry);
}

/// Required production entry point: read existing read-only telemetry and
/// project it into the real main view model. No Cargo/host/OS side effects.
pub(super) fn refresh(view: &mut MainView, snapshot: &LifecycleSnapshot) {
    let telemetry = read_production_telemetry(snapshot);
    let _ = apply_projection(view, snapshot, &telemetry);
}

#[cfg(test)]
mod tests {
    use super::super::devices::{DevicesAction, TrustedRecord};
    use super::super::lifecycle::LifecyclePhase;
    use super::super::shell::{MainTab, StatusKind};
    use super::*;
    use cpui::Color;

    fn snapshot(
        phase: LifecyclePhase,
        generation: Option<u64>,
        sessions: &[(&str, EngineState)],
    ) -> LifecycleSnapshot {
        LifecycleSnapshot {
            phase,
            generation,
            sessions: sessions
                .iter()
                .map(|(key, state)| ((*key).to_owned(), state.clone()))
                .collect(),
        }
    }

    fn running(sessions: &[(&str, EngineState)]) -> LifecycleSnapshot {
        snapshot(LifecyclePhase::Running, Some(7), sessions)
    }

    fn telemetry(
        names: &[(&str, &str)],
        bytes: &[(&str, u64)],
        limits: &[(&str, i32)],
    ) -> DeviceTelemetry {
        DeviceTelemetry {
            names: names
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            received_bytes: bytes
                .iter()
                .map(|(key, value)| ((*key).to_owned(), *value))
                .collect(),
            limit_mb: limits
                .iter()
                .map(|(key, value)| ((*key).to_owned(), *value))
                .collect(),
        }
    }

    fn row<'a>(projection: &'a DeviceProjection, key: &str) -> &'a DeviceRow {
        projection
            .rows
            .iter()
            .find(|row| row.key == key)
            .unwrap_or_else(|| panic!("missing device row for full key {key:?}"))
    }

    #[test]
    fn pure_projection_maps_all_states_by_exact_full_key_with_telemetry() {
        const ADB_A: &str = "R5CT1234ABC";
        const ADB_B: &str = "R5CT1234XYZ"; // same first eight chars as ADB_A
        const LAN: &str = "192.168.3.117:5740";
        const MANUAL: &str = "192.168.3.117:5741"; // same IP, different full key
        let frame = running(&[
            (
                ADB_A,
                EngineState::Connected(vec!["USB_ADB".into(), "wlan0#1".into()]),
            ),
            (ADB_B, EngineState::Waiting("等待手机确认".into())),
            (LAN, EngineState::Retrying("连接超时".into())),
            (MANUAL, EngineState::Blocked("需要配对".into())),
        ]);
        let dynamic = telemetry(
            &[(ADB_A, "Pixel 9 Pro"), (ADB_B, "   "), (LAN, "书房平板")],
            &[
                (ADB_A, 2_048),
                (ADB_B, 1_048_576),
                (LAN, 512),
                // Deliberately keyed only by the bare IP/other partial keys:
                ("192.168.3.117", 9_999_999),
                ("R5CT1234", 4_096),
            ],
            &[
                (ADB_A, 25),
                (ADB_B, 99),
                (LAN, 7),
                (MANUAL, 0),
                ("192.168.3.117", 88),
            ],
        );

        let projected = project(&frame, &dynamic);
        let expected_order: Vec<String> = frame.sessions.keys().cloned().collect();
        let actual_order: Vec<String> = projected.rows.iter().map(|row| row.key.clone()).collect();
        assert_eq!(
            actual_order, expected_order,
            "rows stay sorted by complete key"
        );
        assert_eq!(projected.rows.len(), 4, "one row per live full session key");

        assert_eq!(
            row(&projected, ADB_A),
            &DeviceRow::new(ADB_A, "Pixel 9 Pro", DeviceState::Connected, "2 KB", "25")
        );
        // Blank configured name falls back to the serial prefix, and because
        // lookups use the full key it does not inherit ADB_A's telemetry/name.
        assert_eq!(
            row(&projected, ADB_B),
            &DeviceRow::new(
                ADB_B,
                status_projection::fallback_name(ADB_B),
                DeviceState::Waiting,
                "1.0 MB",
                ""
            )
        );
        assert_eq!(status_projection::fallback_name(ADB_B), "R5CT1234");
        // Real peer name resolved by exact full key; bytes/rate are its own.
        assert_eq!(
            row(&projected, LAN),
            &DeviceRow::new(LAN, "书房平板", DeviceState::Retrying, "512 B", "")
        );
        // No name under the full manual key: bare-IP name is ignored and the
        // existing IP fallback is used. No bytes/limit leak from LAN or bare IP.
        assert_eq!(
            row(&projected, MANUAL),
            &DeviceRow::new(MANUAL, "192.168.3.117", DeviceState::Blocked, "0 B", "")
        );

        assert_eq!(projected.header.kind, StatusKind::Connected);
        assert_eq!(projected.header.title, "已连接设备");
        assert_eq!(
            projected.header.subtitle,
            "1 台已连接 · 3 台等待 · 2 条通道"
        );
        assert_eq!(projected.header.channel_summary, "通道：USB_ADB, wlan0#1");
    }

    #[test]
    fn waiting_retrying_blocked_are_not_connected_and_bytes_never_finish_them() {
        let frame = running(&[
            ("key-block", EngineState::Blocked("需要配对".into())),
            ("key-retry", EngineState::Retrying("连接超时".into())),
            ("key-wait", EngineState::Waiting("连接中".into())),
        ]);
        let huge = 9_000_000_000_u64;
        let dynamic = telemetry(
            &[
                ("key-block", "手机 A"),
                ("key-retry", "手机 B"),
                ("key-wait", "手机 C"),
            ],
            &[("key-block", huge), ("key-retry", huge), ("key-wait", huge)],
            &[("key-block", 50), ("key-retry", 50), ("key-wait", 50)],
        );
        let projected = project(&frame, &dynamic);
        assert_eq!(projected.rows.len(), 3);
        for r in &projected.rows {
            assert_ne!(r.state, DeviceState::Connected, "{} is not live", r.key);
            assert!(!r.state.is_connected());
            assert_eq!(
                r.limit_text, "",
                "non-Connected rows never display host limit"
            );
            assert_eq!(
                r.rate,
                receiver::human_bytes(huge),
                "bytes still format as amount"
            );
        }
        assert_eq!(row(&projected, "key-block").state, DeviceState::Blocked);
        assert_eq!(row(&projected, "key-retry").state, DeviceState::Retrying);
        assert_eq!(row(&projected, "key-wait").state, DeviceState::Waiting);
        assert_ne!(projected.header.kind, StatusKind::Connected);
        assert_eq!(projected.header.title, "连接有问题，正在重试");
        assert!(
            projected.header.subtitle.is_empty(),
            "retry reasons are not rendered in the main status card"
        );
        assert!(
            projected.header.channel_summary.is_empty(),
            "bytes are not channels"
        );

        // Even with many received bytes a sole Waiting row remains Waiting.
        let waiting_only = running(&[("key-wait", EngineState::Waiting("连接中".into()))]);
        let waited = project(
            &waiting_only,
            &telemetry(&[("key-wait", "手机 C")], &[("key-wait", 88_000)], &[]),
        );
        assert_eq!(waited.rows.len(), 1);
        assert_eq!(waited.rows[0].state, DeviceState::Waiting);
        assert_eq!(waited.rows[0].rate, "86 KB");
        assert_eq!(waited.header.kind, StatusKind::Waiting);
        assert_eq!(waited.header.title, "等待手机连接");
        assert!(waited.header.subtitle.is_empty());

        // Conversely zero received bytes and no limit entry do not stop a
        // Connected state from being Connected; only EngineState decides it.
        let connected = running(&[("key-conn", EngineState::Connected(vec!["USB_ADB".into()]))]);
        let fresh = project(&connected, &DeviceTelemetry::default());
        assert_eq!(fresh.rows.len(), 1);
        assert_eq!(fresh.rows[0].state, DeviceState::Connected);
        assert_eq!(fresh.rows[0].rate, "0 B");
        assert_eq!(fresh.rows[0].limit_text, "0");
        assert_eq!(fresh.header.kind, StatusKind::Connected);
        assert_eq!(fresh.header.title, "已连接设备");
    }

    #[test]
    fn stopped_and_stopping_detach_live_rows_and_project_idle_header() {
        let key = "R5CT1234ABC";
        let stale_sessions = [(key, EngineState::Connected(vec!["USB_ADB".into()]))];
        let dynamic = telemetry(&[(key, "Pixel 9")], &[(key, 2_048)], &[(key, 25)]);

        for (phase, generation) in [
            (LifecyclePhase::Stopping, Some(9)),
            (LifecyclePhase::Stopped, None),
        ] {
            let live = running(&stale_sessions);
            let mut view = MainView::default();
            let projected_live = apply_projection(&mut view, &live, &dynamic);
            assert_eq!(projected_live.rows.len(), 1);
            assert!(view.shell.running);
            assert_eq!(view.shell.status_kind, StatusKind::Connected);
            assert_eq!(view.devices.device_count(), 1);

            // The snapshot may still carry late Connected callbacks while the
            // worker is draining. Neither Stopping nor Stopped is live.
            let leaving = snapshot(phase, generation, &stale_sessions);
            let projected = project(&leaving, &dynamic);
            assert!(projected.rows.is_empty(), "{phase:?} must not project rows");
            assert_eq!(projected.header.kind, StatusKind::Idle);
            assert_eq!(projected.header.title, "未开始接收");
            assert_eq!(projected.header.subtitle, "点「开始接收」等待手机连接");
            assert!(projected.header.channel_summary.is_empty());

            let applied = apply_projection(&mut view, &leaving, &dynamic);
            assert!(applied.rows.is_empty());
            assert!(
                !view.shell.running,
                "{phase:?} must release running/Stop button"
            );
            assert_eq!(view.shell.status_kind, StatusKind::Idle);
            assert_eq!(view.shell.status_title, "未开始接收");
            assert_eq!(view.shell.status_sub, "点「开始接收」等待手机连接");
            assert_eq!(
                view.devices.device_count(),
                0,
                "{phase:?} must remove live cards"
            );
        }
    }

    #[test]
    fn live_refresh_preserves_edited_limit_drafts_and_only_user_edits_emit_actions() {
        let key = "R5CT1234ABC";
        let connected = running(&[(key, EngineState::Connected(vec!["USB_ADB".into()]))]);
        let mut dynamic = telemetry(&[(key, "Pixel 9")], &[(key, 0)], &[(key, 0)]);
        let mut view = MainView::default();

        refresh_with_telemetry(&mut view, &connected, &dynamic);
        assert_eq!(view.devices.device_count(), 1);
        assert_eq!(
            view.devices.commit_limit(key),
            None,
            "synced host value is not a user edit"
        );
        assert!(
            view.devices.note_limit_edit(key),
            "Connected row accepts a real edit"
        );

        // Host effective limit changes while the user's draft ("0") is dirty.
        dynamic.limit_mb.insert(key.into(), 77);
        refresh_with_telemetry(&mut view, &connected, &dynamic);
        assert_eq!(
            view.devices.commit_limit(key),
            Some(DevicesAction::DeviceLimitChanged {
                key: key.into(),
                text: "0".into()
            }),
            "refresh must not overwrite the edited draft or its full session key"
        );

        // After commit clears the edited flag, the next clean sync follows the
        // host's normative value again.
        refresh_with_telemetry(&mut view, &connected, &dynamic);
        assert_eq!(view.devices.commit_limit(key), None);
        assert!(view.devices.note_limit_edit(key));

        // A transient non-Connected tick hides the editor and refuses commit,
        // but keeps the dirty draft in the slot.
        let waiting = running(&[(key, EngineState::Waiting("连接中".into()))]);
        dynamic.limit_mb.insert(key.into(), 99);
        dynamic.received_bytes.insert(key.into(), 4_096);
        refresh_with_telemetry(&mut view, &waiting, &dynamic);
        assert_eq!(
            view.devices.device_count(),
            1,
            "live Waiting row remains listed"
        );
        assert_eq!(
            view.devices.commit_limit(key),
            None,
            "not Connected -> no editable action"
        );
        assert_eq!(view.devices.flush_device_limit_edits(), Vec::new());

        // Reconnected with yet another host value: the still-dirty draft is
        // the old "77", not the host's 48 and not the transient 99.
        dynamic.limit_mb.insert(key.into(), 48);
        refresh_with_telemetry(&mut view, &connected, &dynamic);
        assert_eq!(
            view.devices.commit_limit(key),
            Some(DevicesAction::DeviceLimitChanged {
                key: key.into(),
                text: "77".into()
            })
        );
    }

    #[test]
    fn refresh_preserves_unrelated_view_state_and_never_writes_trust_store() {
        // Unique TEST-NET-2 key: production accessors only create a default
        // in-process entry; no network/ADB/device is touched by this module.
        let key = "198.51.100.41:5740";
        let live = running(&[(key, EngineState::Connected(vec!["USB_ADB".into()]))]);
        let mut view = MainView::default();

        view.shell.tab = MainTab::Devices;
        view.shell.message = "端口号不正确".into();
        view.shell.notice_text = "已保留进度".into();
        view.shell.pin_hint = "配置里指定的设备不在当前连接里".into();
        view.shell.pin_can_switch = true;
        view.shell.dir_text = "D:\\incoming-draft-not-from-engine".into();
        view.shell.dark = true;
        view.shell.accent = Color::hex(0x123456);
        view.shell.accent_hover = Some(Color::hex(0x234567));
        view.shell.on_accent = Some(Color::hex(0xFFFFFF));
        view.choosing_receive_device = true;
        view.settings.ip = "10.9.8.7".into();
        view.settings.dark = true;
        view.settings.accent = Color::hex(0x123456);
        view.settings.allow_system_writes = false;

        view.devices.sync_trusted(
            vec![
                TrustedRecord::new("fp-new-full", "SameName", "a7a7c4d1", "2026-12-25 14:00"),
                TrustedRecord::new("fp-old-full", "SameName", "b126182d", "2026-11-28 15:19"),
            ],
            vec!["fp-old-full".into()],
        );
        assert!(view.devices.begin_cleanup());
        let pending_text = view.devices.cleanup_text().to_owned();
        view.devices.set_trust_notice("keep this notice");
        assert!(view.devices.cleanup_pending());

        refresh(&mut view, &live);

        assert!(view.shell.running);
        assert_eq!(view.shell.status_kind, StatusKind::Connected);
        assert_eq!(view.shell.status_title, "已连接设备");
        assert_eq!(view.shell.status_sub, "1 台设备 · 1 条通道");
        assert_eq!(view.devices.device_count(), 1);

        // Navigation, transient shell copy, the receive-directory draft, tone
        // and the subpage model are not projection outputs.
        assert_eq!(view.shell.tab, MainTab::Devices);
        assert_eq!(view.shell.message, "端口号不正确");
        assert_eq!(view.shell.notice_text, "已保留进度");
        assert_eq!(view.shell.pin_hint, "配置里指定的设备不在当前连接里");
        assert!(view.shell.pin_can_switch);
        assert_eq!(view.shell.dir_text, "D:\\incoming-draft-not-from-engine");
        assert!(view.shell.dark);
        assert_eq!(view.shell.accent, Color::hex(0x123456));
        assert_eq!(view.shell.accent_hover, Some(Color::hex(0x234567)));
        assert_eq!(view.shell.on_accent, Some(Color::hex(0xFFFFFF)));
        assert!(view.choosing_receive_device);
        assert_eq!(view.settings.ip, "10.9.8.7");
        assert!(view.settings.dark);
        assert_eq!(view.settings.accent, Color::hex(0x123456));
        assert!(!view.settings.allow_system_writes);

        // Trusted records, pending cleanup and notices belong to the host and
        // the Devices page, never to this telemetry projection.
        assert_eq!(view.devices.trusted_count(), 2);
        assert!(view.devices.cleanup_pending());
        assert_eq!(view.devices.cleanup_text(), pending_text);
        assert_eq!(view.devices.trust_notice, "keep this notice");
        assert_eq!(
            view.devices.request_remove_trusted("fp-new-full"),
            Some(DevicesAction::RemoveTrusted {
                fingerprint: "fp-new-full".into()
            }),
            "the original full fingerprint is still present"
        );
        assert_eq!(
            view.devices.confirm_cleanup(),
            Some(DevicesAction::ConfirmCleanup),
            "queued cleanup confirmation survives the refresh"
        );

        // Stopping removes live cards/header but still leaves those unrelated
        // fields and trust state intact.
        let stopping = snapshot(
            LifecyclePhase::Stopping,
            Some(1),
            &[(key, EngineState::Connected(vec!["USB_ADB".into()]))],
        );
        refresh(&mut view, &stopping);
        assert!(!view.shell.running);
        assert_eq!(view.shell.status_kind, StatusKind::Idle);
        assert_eq!(view.shell.status_title, "未开始接收");
        assert_eq!(view.devices.device_count(), 0);
        assert_eq!(view.shell.dir_text, "D:\\incoming-draft-not-from-engine");
        assert_eq!(view.shell.message, "端口号不正确");
        assert_eq!(view.devices.trusted_count(), 2);
        assert_eq!(view.devices.trust_notice, "keep this notice");
        assert_eq!(view.settings.ip, "10.9.8.7");
    }

    #[test]
    fn production_adapter_is_read_only_and_falls_back_to_ip_without_peer_names() {
        // TEST-NET-2 documentation address. Fresh unique full key: the only
        // effect of the real accessors is their documented lazy default entry.
        let key = "198.51.100.77:5740";
        let live = running(&[(key, EngineState::Connected(vec!["USB_ADB".into()]))]);

        let dynamic = read_production_telemetry(&live);
        assert!(
            dynamic.names.is_empty(),
            "no live peer-name API is wired; no ADB was started"
        );
        assert_eq!(dynamic.received_bytes.get(key), Some(&0));
        assert_eq!(dynamic.limit_mb.get(key), Some(&0));

        let projected = project(&live, &dynamic);
        assert_eq!(
            projected.rows,
            vec![DeviceRow::new(
                key,
                "198.51.100.77",
                DeviceState::Connected,
                "0 B",
                "0"
            )]
        );
        assert_eq!(projected.header.kind, StatusKind::Connected);
        assert_eq!(projected.header.title, "已连接设备");
        assert_eq!(projected.header.channel_summary, "通道：USB_ADB");

        let mut view = MainView::default();
        refresh(&mut view, &live);
        assert!(view.shell.running);
        assert_eq!(view.shell.status_kind, StatusKind::Connected);
        assert_eq!(view.shell.status_title, "已连接设备");
        assert_eq!(view.shell.status_sub, "1 台设备 · 1 条通道");
        assert_eq!(view.devices.device_count(), 1);

        // External name cache hook: exact full key only; numbers stay real.
        let mut names = BTreeMap::new();
        names.insert(key.to_owned(), "Pixel From Host Cache".to_owned());
        names.insert("198.51.100.77".to_owned(), "WRONG SHORT KEY".to_owned());
        refresh_with_names(&mut view, &live, &names);
        let with_names = project(&live, &read_production_telemetry(&live));
        assert_eq!(
            with_names.rows[0].name, "198.51.100.77",
            "names not injected into this pure read"
        );
        let mut injected = dynamic.clone();
        injected.names.clone_from(&names);
        let named = project(&live, &injected);
        assert_eq!(named.rows[0].name, "Pixel From Host Cache");
        assert_eq!(named.rows[0].key, key);

        // Non-running phase: the production adapter returns default empty
        // telemetry without reading either lazy registry, and refresh clears.
        let stopping = snapshot(
            LifecyclePhase::Stopping,
            Some(42),
            &[(key, EngineState::Connected(vec!["USB_ADB".into()]))],
        );
        assert_eq!(
            read_production_telemetry(&stopping),
            DeviceTelemetry::default()
        );
        refresh(&mut view, &stopping);
        assert!(!view.shell.running);
        assert_eq!(view.shell.status_kind, StatusKind::Idle);
        assert_eq!(view.shell.status_title, "未开始接收");
        assert_eq!(view.devices.device_count(), 0);
    }

    #[test]
    fn a_running_empty_snapshot_is_searching_not_idle_or_connected() {
        let empty = running(&[]);
        let projected = project(&empty, &DeviceTelemetry::default());
        assert!(projected.rows.is_empty());
        assert_eq!(projected.header.kind, StatusKind::Waiting);
        assert_eq!(projected.header.title, "正在找手机…");
        assert_eq!(
            projected.header.subtitle,
            "没有发现可连的手机：插线、开无线调试，或改用「指定 IP」"
        );
        assert!(projected.header.channel_summary.is_empty());

        let mut view = MainView::default();
        apply_projection(&mut view, &empty, &DeviceTelemetry::default());
        assert!(
            view.shell.running,
            "Running with no rows still shows Stop, not idle Start"
        );
        assert_eq!(view.shell.status_kind, StatusKind::Waiting);
        assert_eq!(view.shell.status_title, "正在找手机…");
        assert_eq!(view.devices.device_count(), 0);
    }
}
