//! Compose the real CPUI tabs without any application or OS side effects.
//! The host owns the resulting intents and decides which integration features
//! are enabled in a given build.

use cpui::Ui;

use super::{devices, layout, pilot_terminal, settings, shell};
use devices::{DevicesAction, DevicesModel};
use pilot_terminal::TerminalModel;
use settings::{ConnectionMode, SettingsAction, SettingsModel, SettingsPane, UpdateState};
use shell::{MainTab, ShellAction, ShellModel};

#[derive(Default)]
pub(super) struct MainView {
    pub shell: ShellModel,
    pub settings: SettingsModel,
    pub devices: DevicesModel,
    /// Bounded in-memory terminal log ring kept as the host's internal
    /// console diagnostic buffer (used for error export); it is no longer
    /// shown as a main tab page.
    pub terminal: TerminalModel,
    pub choosing_receive_device: bool,
}

#[derive(Default)]
pub(super) struct Intents {
    pub shell: Option<ShellAction>,
    pub settings: Vec<SettingsAction>,
    pub devices: Vec<DevicesAction>,
}

impl MainView {
    pub(super) fn show(&mut self, ui: &mut Ui<'_>) -> Intents {
        let before = self.shell.tab;
        self.settings.dark = self.shell.dark;
        self.settings.accent = self.shell.accent;
        self.devices.set_theme(self.shell.dark, self.shell.accent);

        let mut intents = Intents::default();
        intents.shell = shell::show(ui, &mut self.shell, |ui, tab| match tab {
            MainTab::Devices => {
                intents.devices.extend(devices::show(ui, &mut self.devices));
                intents.devices.extend(self.devices.drain_pending_actions());
            }
            MainTab::Settings => {
                intents
                    .settings
                    .extend(settings::show(ui, &mut self.settings));
                intents
                    .settings
                    .extend(self.settings.drain_pending_actions());
            }
            MainTab::Receive => {}
        });
        if before == MainTab::Settings && self.shell.tab != MainTab::Settings {
            intents
                .settings
                .extend(self.settings.drain_pending_actions());
            intents.settings.extend(self.settings.leave_main_tab());
        }
        if before == MainTab::Devices && self.shell.tab != MainTab::Devices {
            self.devices.discard_device_limit_edits();
        }
        intents
    }

    pub(super) fn heights(&self) -> layout::Heights {
        let page = match self.shell.tab {
            MainTab::Receive => layout::Page::Receive,
            MainTab::Devices => layout::Page::Devices,
            MainTab::Settings => layout::Page::Settings,
        };
        let update_row = match self.settings.update_state {
            UpdateState::Available => layout::UpdateRow::DownloadAction,
            UpdateState::Downloading | UpdateState::Failed | UpdateState::Succeeded => {
                layout::UpdateRow::StatusOnly
            }
            _ => layout::UpdateRow::Hidden,
        };
        layout::heights(layout::Inputs {
            page,
            device_count: self.devices.device_count(),
            trust_list_height: self.devices.trust_list_height(),
            trust_cleanup: self.devices.cleanup_pending(),
            trust_notice: !self.devices.trust_notice.is_empty(),
            pin_hint: !self.shell.pin_hint.is_empty(),
            choosing_receive_device: self.choosing_receive_device,
            status_message: !self.shell.message.is_empty(),
            operation_notice: !self.shell.notice_text.is_empty(),
            connection_settings: self.settings.pane == SettingsPane::Connection,
            fixed_ip: self.settings.mode == ConnectionMode::SpecifiedIp,
            update_row,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, Offscreen, Theme};

    struct Harness {
        view: MainView,
        last: Option<Intents>,
    }

    impl App for Harness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let intents = self.view.show(ui);
            if intents.shell.is_some()
                || !intents.settings.is_empty()
                || !intents.devices.is_empty()
            {
                self.last = Some(intents);
            }
        }
    }

    fn text_of(ctx: &Context) -> String {
        ctx.accessibility()
            .nodes
            .iter()
            .flat_map(|(_, node)| [node.label(), node.value()])
            .flatten()
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .join(" | ")
    }

    fn centre_of(ctx: &Context, label: &str) -> (f32, f32) {
        let (_, node) = ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, node)| node.label() == Some(label) || node.value() == Some(label))
            .unwrap_or_else(|| panic!("no accessible node labelled {label}"));
        let b = node.bounds().expect("accessible bounds");
        (((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32)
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

    fn click(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, label: &str) {
        let at = centre_of(ctx, label);
        app.last = None;
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(target, app);
        assert!(app.last.is_none(), "press alone must not act");
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(target, app);
        ctx.input.pointer = None;
        ctx.input.released = false;
        ctx.frame(target, app);
    }

    #[test]
    fn main_view_exposes_only_three_tabs_and_keeps_terminal_ring_internal() {
        let mut view = MainView::default();
        view.shell.tab = MainTab::Receive;
        // The bounded terminal ring stays available to the host for internal
        // diagnostics (error export) even though no tab renders it.
        view.terminal.push_at(
            "20:10:00.001",
            pilot_terminal::TerminalLevel::Success,
            "发送完成 · 手机已确认校验一致",
        );
        view.terminal.push_at(
            "20:10:00.002",
            pilot_terminal::TerminalLevel::Warn,
            "部分发送结果通知未能显示，请查看试用日志",
        );
        assert_eq!(view.terminal.len(), 2);
        assert_eq!(view.heights().window, layout::MIN_HEIGHT);
        let mut target = Offscreen::new(520.0, 408.0, 1.0).expect("offscreen needs font");
        let mut ctx = Context::new(Theme::light());
        let mut app = Harness { view, last: None };
        ctx.frame(&mut target, &mut app);
        assert!(app.last.is_none(), "idle Receive frame emits nothing");
        let text = text_of(&ctx);
        assert!(!text.contains("清空"), "no log clear control: {text}");
        assert!(!text.contains("宿主日志页"), "no log page: {text}");
        assert!(
            !text.split(" | ").any(|label| label == "日志"),
            "no log tab label: {text}"
        );

        // Exactly the three locked tabs, left to right inside the tab bar.
        let mut last_x = -1.0;
        for tab in ["接收", "设备", "设置"] {
            let (x0, y0, x1, y1) = bounds_of(&ctx, tab);
            assert!(
                x0 >= 0.0 && x1 <= 520.5 && y0 >= 0.0 && y1 <= 33.0,
                "tab {tab} outside the tab bar: {x0},{y0},{x1},{y1}"
            );
            assert!(x0 > last_x, "tab {tab} out of declared order");
            last_x = x0;
        }

        click(&mut ctx, &mut target, &mut app, "设备");
        let last = app.last.as_ref().expect("tab switch intent");
        assert_eq!(last.shell, Some(ShellAction::ChooseTab(MainTab::Devices)));
        assert!(last.settings.is_empty() && last.devices.is_empty());
        assert_eq!(app.view.shell.tab, MainTab::Devices);
        assert_eq!(app.view.heights().window, 408.0);
        let text = text_of(&ctx);
        assert!(!text.contains("清空") && !text.contains("宿主日志页"));
        assert_eq!(
            app.view.terminal.len(),
            2,
            "host-owned ring is kept and never drained by the view"
        );

        click(&mut ctx, &mut target, &mut app, "设置");
        let last = app.last.as_ref().expect("tab switch intent");
        assert_eq!(last.shell, Some(ShellAction::ChooseTab(MainTab::Settings)));
        assert_eq!(app.view.shell.tab, MainTab::Settings);
        assert_eq!(app.view.heights().window, layout::MIN_HEIGHT);
        assert!(!text_of(&ctx).contains("清空"));
        assert_eq!(app.view.terminal.len(), 2);

        click(&mut ctx, &mut target, &mut app, "接收");
        let last = app.last.as_ref().expect("tab switch intent");
        assert_eq!(last.shell, Some(ShellAction::ChooseTab(MainTab::Receive)));
        assert_eq!(app.view.shell.tab, MainTab::Receive);
        assert_eq!(app.view.heights().window, layout::MIN_HEIGHT);
        assert_eq!(app.view.terminal.len(), 2);
    }
}
