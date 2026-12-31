//! Connect the native trial tray worker with CPUI visibility and isolated settings.

use cpui::{AppControl, Window};

use super::lifecycle::EngineLifecycle;
use super::pilot_tray::{PilotTray, TrayEvent};
use super::pilot_tray_policy::{TrayPolicy, Visibility};

#[derive(Default)]
pub(super) struct TrayHost {
    policy: TrayPolicy,
    native: Option<PilotTray>,
    retiring: Option<PilotTray>,
    awaiting_registration: bool,
    show_requested: bool,
    save_requested: Option<bool>,
}

pub(super) struct TrayUpdate {
    pub enabled: bool,
    pub quit: bool,
    pub notice: Option<String>,
}

impl TrayHost {
    pub(super) fn new(requested: bool) -> Self {
        let mut host = Self::default();
        host.policy.set_requested(requested);
        host
    }

    /// Ask this launch to start hidden once a real notification-area icon is
    /// registered. This is a per-run request only: it makes the host attempt
    /// its private tray even when the saved preference is off, and it never
    /// schedules a settings write (no save_requested, no config edit).
    pub(super) fn request_startup_hidden(&mut self) {
        self.policy.request_startup_hidden();
    }

    pub(super) fn set_requested(&mut self, requested: bool) {
        self.policy.set_requested(requested);
        if !requested {
            // Explicit disable abandons any startup hide; a window already
            // hidden through the policy is restored by next_visibility.
            self.policy.cancel_startup_hide();
        }
        self.save_requested = Some(requested);
        // A new explicit enable after an initial or post-restart failure may
        // retry, but don't create a second worker while the previous one dies.
        if !requested || self.native.as_ref().is_some_and(|tray| !tray.ready()) {
            self.retire_current();
        }
    }

    fn retire_current(&mut self) {
        if let Some(tray) = self.native.take() {
            tray.clear();
            debug_assert!(self.retiring.is_none());
            self.retiring = Some(tray);
        }
        self.awaiting_registration = false;
        // Retiring the worker (quit, clear, explicit disable or retry) must not
        // leave a startup hide armed for a later tray.
        self.policy.cancel_startup_hide();
        self.policy.observe_icon(false);
    }

    pub(super) fn request_close(&mut self, quitting: bool) -> bool {
        self.policy
            .observe_icon(self.native.as_ref().is_some_and(PilotTray::ready));
        self.policy.request_close_to_tray(quitting)
    }

    pub(super) fn needs_pulse(&self) -> bool {
        self.retiring.is_some() || self.awaiting_registration
    }

    pub(super) fn update(
        &mut self,
        app: &mut AppControl<'_>,
        lifecycle: &mut EngineLifecycle,
        closing: bool,
    ) -> TrayUpdate {
        if self
            .retiring
            .as_ref()
            .is_some_and(PilotTray::worker_finished)
        {
            self.retiring = None;
        }
        if !closing && self.policy.requested() && self.native.is_none() && self.retiring.is_none() {
            self.native = Some(PilotTray::spawn(app.waker()));
            self.awaiting_registration = true;
        }

        let mut notice = None;
        let mut quit = false;
        if let Some(tray) = &self.native {
            while let Some(event) = tray.try_recv() {
                match event {
                    TrayEvent::Show => {
                        self.show_requested = true;
                        // Explicit user Show wins over any pending startup hide.
                        self.policy.cancel_startup_hide();
                    }
                    TrayEvent::Quit => quit = true,
                    TrayEvent::Ready(ready) => {
                        self.awaiting_registration = false;
                        if !ready {
                            // Registration failed: never hide, and never leave
                            // a pending startup hide for a later recovery.
                            self.policy.cancel_startup_hide();
                            notice = Some("试用托盘不可用；关闭主窗将退出".to_owned());
                        }
                    }
                }
            }
            if self.awaiting_registration && tray.worker_finished() {
                self.awaiting_registration = false;
                // The worker exited (or could not be spawned) before readiness:
                // the main window stays visible and no hide stays pending.
                self.policy.cancel_startup_hide();
                notice = Some("试用托盘未能创建；关闭主窗将退出".to_owned());
            }
            self.policy.observe_icon(tray.ready());
        }

        let exiting = closing || quit;
        if exiting {
            // Explicit close/quit never hides for startup.
            self.policy.cancel_startup_hide();
        }
        if !exiting {
            // Persist the isolated preference only after a real icon is ready,
            // or on an explicit disable. A failed write must not hide the app.
            if let Some(desired) = self.save_requested {
                if !desired || self.policy.effective() {
                    // One write attempt per explicit user intent, not per tick.
                    self.save_requested = None;
                    if lifecycle.config().minimize_to_tray != desired {
                        if let Err(error) =
                            lifecycle.edit_config(|cfg| cfg.minimize_to_tray = desired)
                        {
                            if desired {
                                self.policy.set_requested(false);
                                self.retire_current();
                            }
                            notice = Some(format!("无法保存试用托盘设置：{error}"));
                        }
                    }
                }
            }
        }
        if std::mem::take(&mut self.show_requested) && !exiting {
            self.policy.user_show();
            app.show_window(Window::MAIN);
            app.focus_window(Window::MAIN);
        }
        // Hide for a pending startup request only after the policy sees the
        // real tray route effective (requested + native icon ready). While the
        // icon is not ready the request keeps waiting; failure paths above
        // cancelled it. The policy records hidden_here so a later icon loss
        // restores this window through next_visibility.
        if self.policy.hide_for_startup(exiting) {
            app.hide_window(Window::MAIN);
            hfx_receiver::log::info("CPUI 开机自启：真实托盘图标已就绪，主窗口已隐藏到托盘");
        }
        match self.policy.next_visibility(exiting) {
            Visibility::Remain => {}
            Visibility::Hide => app.hide_window(Window::MAIN),
            Visibility::ShowWithoutFocus => app.show_window(Window::MAIN),
        }
        TrayUpdate {
            enabled: self.policy.effective(),
            quit,
            notice,
        }
    }

    pub(super) fn clear(&mut self) {
        self.retire_current();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_request_enables_the_tray_attempt_without_scheduling_a_save() {
        let mut host = TrayHost::new(false);
        assert!(!host.policy.requested());
        assert!(host.save_requested.is_none());

        host.request_startup_hidden();
        assert!(
            host.policy.requested(),
            "the host must attempt a private tray even with the saved preference off"
        );
        assert!(host.policy.startup_hide_pending());
        assert!(
            host.save_requested.is_none(),
            "a startup hide is never persisted as minimize_to_tray=true"
        );
        assert!(!host.policy.effective(), "no real icon has registered yet");
    }

    #[test]
    fn explicit_disable_and_clear_drop_a_pending_startup_hide() {
        let mut host = TrayHost::new(false);
        host.request_startup_hidden();
        host.set_requested(false);
        assert!(!host.policy.startup_hide_pending());
        assert_eq!(host.save_requested, Some(false));

        let mut quitting = TrayHost::new(false);
        quitting.request_startup_hidden();
        quitting.clear();
        assert!(!quitting.policy.startup_hide_pending());
        assert!(quitting.save_requested.is_none());
    }
}
