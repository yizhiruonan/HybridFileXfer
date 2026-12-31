//! Logical sizes projected from the locked tabbed Slint snapshot.
//! This only models the size request; it does not prove native window geometry.

pub(super) const MIN_WIDTH: f32 = 520.0;
pub(super) const MAX_WIDTH: f32 = 1600.0;
pub(super) const MIN_HEIGHT: f32 = 247.0;
pub(super) const MAX_HEIGHT: f32 = 1200.0;
const BASE_PAGE: f32 = 146.0;
const WINDOW_CHROME: f32 = 101.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Page {
    #[default]
    Receive,
    Devices,
    Settings,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum UpdateRow {
    #[default]
    Hidden,
    DownloadAction,
    StatusOnly,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Inputs {
    pub page: Page,
    pub device_count: usize,
    pub trust_list_height: f32,
    pub trust_cleanup: bool,
    pub trust_notice: bool,
    pub pin_hint: bool,
    pub choosing_receive_device: bool,
    pub status_message: bool,
    pub operation_notice: bool,
    pub connection_settings: bool,
    pub fixed_ip: bool,
    pub update_row: UpdateRow,
}

impl Default for Inputs {
    fn default() -> Self {
        Self {
            page: Page::Receive,
            device_count: 0,
            trust_list_height: 68.0,
            trust_cleanup: false,
            trust_notice: false,
            pin_hint: false,
            choosing_receive_device: false,
            status_message: false,
            operation_notice: false,
            connection_settings: false,
            fixed_ip: false,
            update_row: UpdateRow::Hidden,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Heights {
    pub page: f32,
    pub window: f32,
}

fn when(condition: bool, pixels: f32) -> f32 {
    if condition {
        pixels
    } else {
        0.0
    }
}

pub(super) fn heights(input: Inputs) -> Heights {
    let rows = input.device_count.div_ceil(2) as f32;
    let device_growth = if rows == 0.0 {
        0.0
    } else {
        (55.0 + rows * 68.0 + (rows - 1.0) * 6.0 + 21.0 - BASE_PAGE).max(0.0)
    };
    let page = BASE_PAGE
        + match input.page {
            Page::Receive => when(input.pin_hint, 82.0),
            Page::Devices => {
                device_growth
                    + 161.0
                    + (input.trust_list_height - 68.0)
                    + when(input.trust_cleanup, 98.0)
                    + when(input.trust_notice, 26.0)
            }
            Page::Settings => 0.0,
        };
    // Keep both growth terms as in the baseline host. The selected page and
    // the native window are distinct sizes; deduplicating these terms changes
    // the baseline at the second connected-device row.
    let window = page
        + WINDOW_CHROME
        + when(input.page != Page::Devices, device_growth)
        + when(input.choosing_receive_device, 60.0)
        + when(input.status_message, 26.0)
        + when(input.operation_notice, 26.0)
        + device_growth
        + when(
            input.page == Page::Settings && input.connection_settings && input.fixed_ip,
            37.0,
        )
        + match input.update_row {
            UpdateRow::Hidden => 0.0,
            UpdateRow::DownloadAction => 36.0,
            UpdateRow::StatusOnly => 22.0,
        };
    Heights { page, window }
}

pub(super) fn width_to_preserve(current_logical_width: f32) -> f32 {
    current_logical_width.max(MIN_WIDTH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_size_and_first_frame_width_match_reference() {
        assert_eq!(
            heights(Inputs::default()),
            Heights {
                page: 146.0,
                window: MIN_HEIGHT
            }
        );
        assert_eq!(width_to_preserve(286.0), MIN_WIDTH);
        assert_eq!(width_to_preserve(617.0), 617.0);
        assert_eq!(width_to_preserve(MAX_WIDTH), MAX_WIDTH);
        assert!(MAX_HEIGHT > MIN_HEIGHT);
    }

    #[test]
    fn a_second_device_row_and_the_trust_card_follow_host_formula() {
        let mut input = Inputs {
            device_count: 2,
            ..Inputs::default()
        };
        assert_eq!(heights(input).window, 247.0);
        input.device_count = 3;
        assert_eq!(
            heights(input),
            Heights {
                page: 146.0,
                window: 391.0
            }
        );
        input.page = Page::Devices;
        assert_eq!(
            heights(input),
            Heights {
                page: 379.0,
                window: 552.0
            }
        );
        input.trust_list_height = 100.0;
        input.trust_cleanup = true;
        input.trust_notice = true;
        assert_eq!(heights(input).window, 708.0);
    }

    #[test]
    fn ip_height_only_applies_to_connection_settings() {
        let mut input = Inputs {
            fixed_ip: true,
            connection_settings: true,
            ..Inputs::default()
        };
        assert_eq!(heights(input).window, 247.0);
        input.page = Page::Settings;
        assert_eq!(heights(input).window, 284.0);
        input.connection_settings = false;
        assert_eq!(heights(input).window, 247.0);
    }

    #[test]
    fn pin_banner_status_notice_and_update_rows_have_distinct_heights() {
        let mut input = Inputs {
            pin_hint: true,
            choosing_receive_device: true,
            status_message: true,
            operation_notice: true,
            update_row: UpdateRow::DownloadAction,
            ..Inputs::default()
        };
        assert_eq!(
            heights(input),
            Heights {
                page: 228.0,
                window: 477.0
            }
        );
        input.update_row = UpdateRow::StatusOnly;
        assert_eq!(heights(input).window, 463.0);
    }
}
