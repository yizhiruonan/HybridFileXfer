//! Validate GUI limit intents before saving or changing a running limiter.
//! Joining a device, committing a setting, and writing config are distinct actions.

const MAX_MB: u32 = 1000;

fn parse_mb(raw: &str) -> Option<u32> {
    let text = raw.trim();
    if text.is_empty() {
        Some(0)
    } else {
        text.parse::<u32>().ok().map(|mb| mb.min(MAX_MB))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Aggregate {
    pub effective_mb: u32,
    pub changed: bool,
}

pub(super) fn aggregate(raw: &str, current_mb: u32) -> Aggregate {
    let effective_mb = parse_mb(raw).unwrap_or(current_mb);
    Aggregate {
        effective_mb,
        changed: effective_mb != current_mb,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OnlineLimit {
    pub current_mb: u32,
    pub stored_mb: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Device {
    Ignore,
    Restore(u32),
    Apply { mb: u32, persist: bool },
}

/// `online` must use an exact lookup in the current live session map and accept
/// only Connected states. Display labels, truncated serials and row slots are
/// not identities. Calling again after a refresh always rechecks connection.
pub(super) fn device(
    key: &str,
    raw: &str,
    online: impl FnOnce(&str) -> Option<OnlineLimit>,
) -> Device {
    if key.trim().is_empty() {
        return Device::Ignore;
    }
    let Some(OnlineLimit {
        current_mb,
        stored_mb,
    }) = online(key)
    else {
        return Device::Ignore;
    };
    match parse_mb(raw) {
        Some(mb) => Device::Apply {
            mb,
            persist: stored_mb != Some(mb),
        },
        None => Device::Restore(current_mb),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_uses_baseline_parsing_and_never_applies_invalid_input() {
        assert_eq!(
            aggregate("1200", 30),
            Aggregate {
                effective_mb: 1000,
                changed: true
            }
        );
        assert_eq!(
            aggregate(" 	", 30),
            Aggregate {
                effective_mb: 0,
                changed: true
            }
        );
        for raw in ["12x", "-1", "4294967296", " 30 "] {
            assert_eq!(
                aggregate(raw, 30),
                Aggregate {
                    effective_mb: 30,
                    changed: false
                }
            );
        }
    }

    #[test]
    fn explicit_zero_overrides_an_absent_device_value_but_not_an_existing_zero() {
        assert_eq!(
            device("same-prefix-A", "0", |_| Some(OnlineLimit {
                current_mb: 0,
                stored_mb: None
            })),
            Device::Apply {
                mb: 0,
                persist: true
            },
        );
        assert_eq!(
            device("same-prefix-A", "", |_| Some(OnlineLimit {
                current_mb: 25,
                stored_mb: Some(0)
            })),
            Device::Apply {
                mb: 0,
                persist: false
            },
        );
    }

    #[test]
    fn exact_keys_are_not_replaced_by_prefixes_or_other_sessions() {
        let look_up = |key: &str| {
            (key == "same-prefix-B").then_some(OnlineLimit {
                current_mb: 25,
                stored_mb: Some(10),
            })
        };
        for key in ["", " ", "same-prefix-", "same-prefix-B ", "same-prefix-A"] {
            assert_eq!(device(key, "50", look_up), Device::Ignore);
        }
        assert_eq!(device("same-prefix-B", "bad", look_up), Device::Restore(25));
        assert_eq!(
            device("same-prefix-B", "1200", look_up),
            Device::Apply {
                mb: 1000,
                persist: true
            }
        );
    }
}
