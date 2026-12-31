#![cfg(all(windows, feature = "cpui-pilot"))]

// Compile the production-side modules without creating any native windows or
// initializing the receiving service. Every test must use synthetic state.
#[path = "../src/bin/cpui_tabs/cancel.rs"]
mod cancel;
#[path = "../src/bin/cpui_tabs/cancel_intent.rs"]
mod cancel_intent;
#[path = "../src/bin/cpui_tabs/devices.rs"]
mod devices;
#[path = "../src/bin/cpui_tabs/layout.rs"]
mod layout;
#[path = "../src/bin/cpui_tabs/lifecycle.rs"]
mod lifecycle;
#[path = "../src/bin/cpui_tabs/limit_intents.rs"]
mod limit_intents;
#[path = "../src/bin/cpui_tabs/main_view.rs"]
mod main_view;
#[path = "../src/bin/cpui_tabs/pair_view.rs"]
mod pair_view;
#[path = "../src/bin/cpui_tabs/picker.rs"]
mod picker;
#[path = "../src/bin/cpui_tabs/pilot_devices.rs"]
mod pilot_devices;
#[path = "../src/bin/cpui_tabs/pilot_pair.rs"]
mod pilot_pair;
#[path = "../src/bin/cpui_tabs/pilot_pair_scope.rs"]
mod pilot_pair_scope;
#[path = "../src/bin/cpui_tabs/pilot_pin.rs"]
mod pilot_pin;
#[path = "../src/bin/cpui_tabs/pilot_profile.rs"]
mod pilot_profile;
#[path = "../src/bin/cpui_tabs/pilot_qr.rs"]
mod pilot_qr;
#[path = "../src/bin/cpui_tabs/pilot_receive.rs"]
mod pilot_receive;
#[path = "../src/bin/cpui_tabs/pilot_receive_receipts.rs"]
mod pilot_receive_receipts;
#[path = "../src/bin/cpui_tabs/pilot_send.rs"]
mod pilot_send;
#[path = "../src/bin/cpui_tabs/pilot_send_draft.rs"]
mod pilot_send_draft;
#[path = "../src/bin/cpui_tabs/pilot_send_entry.rs"]
mod pilot_send_entry;
#[path = "../src/bin/cpui_tabs/pilot_settings.rs"]
mod pilot_settings;
#[path = "../src/bin/cpui_tabs/pilot_terminal.rs"]
mod pilot_terminal;
#[path = "../src/bin/cpui_tabs/pilot_tick.rs"]
mod pilot_tick;
#[path = "../src/bin/cpui_tabs/pilot_tray.rs"]
mod pilot_tray;
#[path = "../src/bin/cpui_tabs/pilot_tray_policy.rs"]
mod pilot_tray_policy;
#[path = "../src/bin/cpui_tabs/pilot_trust.rs"]
mod pilot_trust;
#[path = "../src/bin/cpui_tabs/pilot_windows.rs"]
mod pilot_windows;
#[path = "../src/bin/cpui_tabs/receive_request.rs"]
mod receive_request;
#[path = "../src/bin/cpui_tabs/settings.rs"]
mod settings;
#[path = "../src/bin/cpui_tabs/shell.rs"]
mod shell;
#[path = "../src/bin/cpui_tabs/status_projection.rs"]
mod status_projection;
#[path = "support/tabs_capture.rs"]
mod tabs_capture;
#[path = "../src/bin/cpui_tabs/transfer.rs"]
mod transfer;

mod slint_baseline {
    slint::include_modules!();
}

/// Captures the locked tabbed AppWindow, not the older single-page baseline.
/// This test exports only static fixtures and does not start a native host.
#[test]
fn capture_same_state_tabbed_reference() {
    use slint::ComponentHandle as _;

    let Some(capture) = tabs_capture::Captures::from_env() else {
        return;
    };

    struct Main(main_view::MainView);

    impl cpui::App for Main {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            let intent = self.0.show(ui);
            assert!(
                intent.shell.is_none()
                    && intent.settings.is_empty()
                    && intent.devices.is_empty()
                    && intent.terminal.is_none(),
                "a static capture must not trigger host work"
            );
        }
    }

    use settings::SettingsPane::{Connection, General};
    use shell::MainTab::{Devices, Receive, Settings};
    for (name, tab, pane, slint_tab, slint_pane) in [
        ("receive-idle", Receive, General, 0, 0),
        ("devices-empty", Devices, General, 1, 0),
        ("settings-general", Settings, General, 2, 0),
        ("settings-connection", Settings, Connection, 2, 1),
    ] {
        for (tone, dark) in [("light", false), ("dark", true)] {
            let reference = slint_baseline::AppWindow::new().expect("real tabbed Slint window");
            reference
                .global::<slint_baseline::HfxTheme>()
                .set_mode(if dark { 2 } else { 1 });
            let directory = r"D:\接收文件夹";
            reference.set_dir_text(directory.into());
            reference.set_tab(slint_tab);
            reference.set_settings_tab(slint_pane);
            let mut view = Main(main_view::MainView::default());
            view.0.shell.tab = tab;
            view.0.shell.dir_text = directory.to_owned();
            view.0.shell.dark = dark;
            view.0.shell.accent = settings::SettingsModel::brand_accent(dark);
            view.0.settings.theme = if dark {
                settings::ThemeMode::Dark
            } else {
                settings::ThemeMode::Light
            };
            view.0.settings.pane = pane;
            let heights = view.0.heights();
            reference.set_page_h(heights.page);
            capture.pair(
                &format!("{name}-{tone}"),
                (layout::MIN_WIDTH as u32, heights.window as u32),
                &reference,
                // `changed tab` runs during the first Slint update and resets
                // page-fade. Match the settled state the real host reaches,
                // rather than measuring its transparent transition frame.
                |reference| reference.set_page_fade(1.0),
                &mut view,
                if dark {
                    cpui::Theme::dark()
                } else {
                    cpui::Theme::light()
                },
            );
        }
    }
}
