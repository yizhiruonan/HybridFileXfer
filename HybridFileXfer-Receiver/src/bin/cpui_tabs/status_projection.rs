//! Map observed engine state to the CPUI receive header without touching it.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use hfx_receiver::engine::EngineState;

use super::lifecycle::LifecycleSnapshot;
use super::shell::StatusKind;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Header {
    pub kind: StatusKind,
    pub title: String,
    pub subtitle: String,
    pub channel_summary: String,
}

pub(super) fn fallback_name(key: &str) -> String {
    if let Ok(addr) = key.parse::<SocketAddr>() {
        return addr.ip().to_string();
    }
    key.chars().take(8).collect()
}

pub(super) fn header(snapshot: &LifecycleSnapshot, _names: &BTreeMap<String, String>) -> Header {
    if !snapshot.is_running() {
        return Header {
            kind: StatusKind::Idle,
            title: "未开始接收".to_owned(),
            subtitle: "点「开始接收」等待手机连接".to_owned(),
            channel_summary: String::new(),
        };
    }
    let mut devices = 0;
    let mut channels = Vec::new();
    let mut waiting = false;
    let mut retrying = false;
    for state in snapshot.sessions.values() {
        match state {
            EngineState::Connected(names) => {
                devices += 1;
                channels.extend(names.iter().map(String::as_str));
            }
            EngineState::Waiting(_) => {
                waiting = true;
            }
            EngineState::Retrying(_) | EngineState::Blocked(_) => {
                retrying = true;
            }
            EngineState::Stopped => {}
        }
    }
    let (kind, title, subtitle) = if !channels.is_empty() {
        let count = channels.len();
        let others = snapshot.sessions.len().saturating_sub(devices);
        let title = if devices > 1 {
            format!("已连接 {devices} 台设备")
        } else {
            "已连接设备".to_owned()
        };
        let subtitle = if others > 0 {
            format!("{devices} 台已连接 · {others} 台等待 · {count} 条通道")
        } else {
            format!("{devices} 台设备 · {count} 条通道")
        };
        (StatusKind::Connected, title, subtitle)
    } else if retrying {
        // The card is a concise state, not an error surface: never render the
        // raw device key/reason here (that was ellipsized and duplicated the
        // error window). Full details stay in logs/error reports and rows.
        (
            StatusKind::Trouble,
            "连接有问题，正在重试".to_owned(),
            String::new(),
        )
    } else if waiting {
        (
            StatusKind::Waiting,
            "等待手机连接".to_owned(),
            String::new(),
        )
    } else {
        (
            StatusKind::Waiting,
            "正在找手机…".to_owned(),
            "没有发现可连的手机：插线、开无线调试，或改用「指定 IP」".to_owned(),
        )
    };
    let channel_summary = if channels.is_empty() {
        String::new()
    } else {
        format!("通道：{}", channels.join(", "))
    };
    Header {
        kind,
        title,
        subtitle,
        channel_summary,
    }
}

#[cfg(test)]
mod tests {
    use super::super::lifecycle::LifecyclePhase;
    use super::*;

    #[test]
    fn stopping_cannot_report_a_leftover_connection() {
        let frame = LifecycleSnapshot {
            phase: LifecyclePhase::Stopping,
            generation: Some(1),
            sessions: [(
                "serial-1".to_owned(),
                EngineState::Connected(vec!["usb".to_owned()]),
            )]
            .into(),
        };
        let status = header(&frame, &BTreeMap::new());
        assert_eq!(status.kind, StatusKind::Idle);
        assert!(status.channel_summary.is_empty());
    }

    #[test]
    fn search_wait_error_and_connected_are_distinct() {
        let mut frame = LifecycleSnapshot {
            phase: LifecyclePhase::Running,
            generation: Some(1),
            sessions: BTreeMap::new(),
        };
        let names = [("exact-key-A".to_owned(), "手机 A".to_owned())].into();
        assert_eq!(header(&frame, &names).title, "正在找手机…");
        frame.sessions.insert(
            "exact-key-A".to_owned(),
            EngineState::Waiting("连接中".to_owned()),
        );
        let waiting = header(&frame, &names);
        assert_eq!(waiting.title, "等待手机连接");
        assert!(
            waiting.subtitle.is_empty(),
            "raw waiting reason must stay out of the status card"
        );
        frame.sessions.insert(
            "exact-key-A".to_owned(),
            EngineState::Blocked("需要配对".to_owned()),
        );
        let blocked = header(&frame, &names);
        assert_eq!(blocked.kind, StatusKind::Trouble);
        assert_eq!(blocked.title, "连接有问题，正在重试");
        assert!(blocked.subtitle.is_empty());
        frame.sessions.insert(
            "exact-key-B".to_owned(),
            EngineState::Connected(vec!["usb".to_owned()]),
        );
        let status = header(&frame, &names);
        assert_eq!(status.kind, StatusKind::Connected);
        assert_eq!(status.subtitle, "1 台已连接 · 1 台等待 · 1 条通道");
        assert_eq!(status.channel_summary, "通道：usb");
    }

    #[test]
    fn retrying_never_projects_device_key_or_long_reason_into_the_card() {
        let mut frame = LifecycleSnapshot {
            phase: LifecyclePhase::Running,
            generation: Some(1),
            sessions: BTreeMap::new(),
        };
        let raw_key = "adb-HUHES8F6TO5X69H6-B3IqnS._adb-tls-connect._tcp";
        frame.sessions.insert(
            raw_key.to_owned(),
            EngineState::Retrying("该设备当前不可用，请稍后重试".repeat(8)),
        );
        let status = header(&frame, &BTreeMap::new());
        assert_eq!(status.kind, StatusKind::Trouble);
        assert_eq!(status.title, "连接有问题，正在重试");
        assert!(status.subtitle.is_empty());
        assert!(status.channel_summary.is_empty());
        for leaked in [raw_key, "该设备当前不可用", "稍后重试"] {
            assert!(!status.title.contains(leaked));
            assert!(!status.subtitle.contains(leaked));
            assert!(!status.channel_summary.contains(leaked));
        }
    }

    #[test]
    fn fallback_preserves_the_whole_network_address_for_display_only() {
        assert_eq!(fallback_name("192.168.3.117:5740"), "192.168.3.117");
        assert_eq!(fallback_name("192.168.3.123:5740"), "192.168.3.123");
        assert_eq!(fallback_name("ADB11111-extra"), "ADB11111");
    }
}
