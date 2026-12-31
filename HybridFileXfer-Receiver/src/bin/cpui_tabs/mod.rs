//! Runtime wiring for the explicit CPUI trial, separate from the Slint binary.

mod cancel;
mod cancel_intent;
mod devices;
mod layout;
mod lifecycle;
mod limit_intents;
mod main_view;
mod pair_view;
mod picker;
mod pilot_app;
mod pilot_devices;
mod pilot_error;
mod pilot_handoff;
mod pilot_pair;
mod pilot_pair_scope;
mod pilot_pin;
mod pilot_profile;
mod pilot_qr;
mod pilot_receive;
mod pilot_receive_close;
mod pilot_receive_receipts;
mod pilot_send;
mod pilot_send_close;
mod pilot_send_draft;
mod pilot_send_entry;
mod pilot_send_history;
mod pilot_send_host;
mod pilot_send_job;
mod pilot_send_location;
mod pilot_send_progress;
mod pilot_send_receipts;
mod pilot_send_window;
mod pilot_sendto_menu;
mod pilot_settings;
mod pilot_system;
mod pilot_terminal;
mod pilot_tick;
mod pilot_tray;
mod pilot_tray_host;
mod pilot_tray_policy;
mod pilot_trust;
mod pilot_update;
mod pilot_windows;
mod receive_request;
mod settings;
mod shell;
mod status_projection;
mod transfer;

/// Product display name used in the main window and diagnostics.
#[cfg(feature = "formal-release")]
pub(super) const PRODUCT_NAME: &str = "多轨快传";
#[cfg(not(feature = "formal-release"))]
pub(super) const PRODUCT_NAME: &str = "多轨快传 · CPUI 试用";

/// Strict startup-argument gate for the trial binary (arguments exclude
/// argv[0]). Accepts no arguments (double-click), `--cpui-receiver-pilot`,
/// `--cpui-receiver-pilot --autostart`, and
/// `--cpui-receiver-pilot --send <path>...`; performs no I/O and does not
/// expose any other pilot_profile item.
pub(crate) fn startup_args_valid(args: &[std::ffi::OsString]) -> bool {
    pilot_profile::startup_args_valid(args)
}

pub(super) fn run(args: Vec<std::ffi::OsString>) -> Result<(), Box<dyn std::error::Error>> {
    pilot_app::launch(args)
}
