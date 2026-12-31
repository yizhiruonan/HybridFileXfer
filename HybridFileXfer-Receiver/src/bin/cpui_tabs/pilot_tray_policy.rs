//! Pure window visibility policy for the pilot's optional notification icon.
//! A requested preference is never evidence of a working recovery route.

#[derive(Debug, Default)]
pub(super) struct TrayPolicy {
    requested: bool,
    icon_ready: bool,
    hide_pending: bool,
    hidden_here: bool,
    /// This launch asked to start hidden once a real icon exists. It is not a
    /// persisted preference: it is consumed by the first successful hide or
    /// dropped on failure, explicit Show, disable, close or quit.
    startup_hide_pending: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Visibility {
    Remain,
    Hide,
    ShowWithoutFocus,
}

impl TrayPolicy {
    pub(super) fn requested(&self) -> bool {
        self.requested
    }

    pub(super) fn set_requested(&mut self, requested: bool) {
        self.requested = requested;
        if !requested {
            self.icon_ready = false;
            // Explicitly turning the tray off abandons any startup hide. A
            // window this policy already hid stays recorded in hidden_here so
            // next_visibility restores it.
            self.startup_hide_pending = false;
        }
    }

    pub(super) fn observe_icon(&mut self, ready: bool) {
        self.icon_ready = self.requested && ready;
    }

    pub(super) fn effective(&self) -> bool {
        self.requested && self.icon_ready
    }

    /// Mark this launch as wanting to start hidden in the tray. This requests
    /// the tray route for this run (so the host attempts a private tray even
    /// when the saved preference is off) without persisting anything.
    pub(super) fn request_startup_hidden(&mut self) {
        self.requested = true;
        self.startup_hide_pending = true;
    }

    pub(super) fn startup_hide_pending(&self) -> bool {
        self.startup_hide_pending
    }

    /// Drop a pending startup hide without hiding anything (native
    /// registration failed, the worker exited, or the user chose Show).
    pub(super) fn cancel_startup_hide(&mut self) {
        self.startup_hide_pending = false;
    }

    /// Consume the pending startup hide. Returns true only when the main window
    /// should be hidden right now: not quitting, the tray route requested and
    /// the real icon ready. While still waiting for readiness the request is
    /// kept. On success hidden_here is recorded so a later icon loss restores
    /// the window this policy hid.
    pub(super) fn hide_for_startup(&mut self, quitting: bool) -> bool {
        if !self.startup_hide_pending {
            return false;
        }
        if quitting {
            self.startup_hide_pending = false;
            return false;
        }
        if !(self.requested && self.effective()) {
            return false;
        }
        self.startup_hide_pending = false;
        // Do not also let close-to-tray issue a second hide this tick.
        self.hide_pending = false;
        self.hidden_here = true;
        true
    }

    /// True means veto native Close until App::update consumes the hide.
    pub(super) fn request_close_to_tray(&mut self, quitting: bool) -> bool {
        if quitting || !self.effective() {
            return false;
        }
        self.hide_pending = true;
        true
    }

    /// Tray Show is explicit user input; the host may restore and focus.
    pub(super) fn user_show(&mut self) {
        self.hide_pending = false;
        self.hidden_here = false;
        // The user chose to show the window: an unexecuted startup hide must
        // never fire afterwards.
        self.startup_hide_pending = false;
    }

    pub(super) fn next_visibility(&mut self, quitting: bool) -> Visibility {
        let pending = std::mem::take(&mut self.hide_pending);
        if quitting {
            return Visibility::Remain;
        }
        if self.effective() && pending {
            self.hidden_here = true;
            Visibility::Hide
        } else if !self.effective() && std::mem::take(&mut self.hidden_here) {
            // Recover only a window we hid, not one the user minimized.
            Visibility::ShowWithoutFocus
        } else {
            Visibility::Remain
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_hide_before_native_ready_or_while_quitting() {
        let mut policy = TrayPolicy::default();
        policy.observe_icon(true);
        assert!(!policy.request_close_to_tray(false));
        policy.set_requested(true);
        assert!(!policy.request_close_to_tray(false));
        policy.observe_icon(true);
        assert!(!policy.request_close_to_tray(true));
        assert!(policy.request_close_to_tray(false));
        assert_eq!(policy.next_visibility(true), Visibility::Remain);
        assert_eq!(policy.next_visibility(false), Visibility::Remain);
    }

    #[test]
    fn icon_loss_between_close_and_hide_leaves_the_window_visible() {
        let mut policy = TrayPolicy::default();
        policy.set_requested(true);
        policy.observe_icon(true);
        assert!(policy.request_close_to_tray(false));
        policy.observe_icon(false);
        assert_eq!(policy.next_visibility(false), Visibility::Remain);
        policy.observe_icon(true);
        assert_eq!(policy.next_visibility(false), Visibility::Remain);
    }

    #[test]
    fn icon_loss_restores_only_the_window_the_policy_hid() {
        let mut policy = TrayPolicy::default();
        policy.set_requested(true);
        policy.observe_icon(true);
        assert!(policy.request_close_to_tray(false));
        assert_eq!(policy.next_visibility(false), Visibility::Hide);
        policy.set_requested(false);
        assert_eq!(policy.next_visibility(false), Visibility::ShowWithoutFocus);
        assert_eq!(policy.next_visibility(false), Visibility::Remain);
    }

    #[test]
    fn user_show_wins_over_pending_hide() {
        let mut policy = TrayPolicy::default();
        policy.set_requested(true);
        policy.observe_icon(true);
        assert!(policy.request_close_to_tray(false));
        policy.user_show();
        assert_eq!(policy.next_visibility(false), Visibility::Remain);
        policy.observe_icon(false);
        assert_eq!(policy.next_visibility(false), Visibility::Remain);
    }

    #[test]
    fn startup_hide_waits_for_a_real_icon_then_hides_and_records_hidden_here() {
        let mut policy = TrayPolicy::default();
        assert!(!policy.requested(), "saved preference starts off");
        policy.request_startup_hidden();
        assert!(
            policy.requested(),
            "startup asks the host to attempt a tray"
        );
        assert!(policy.startup_hide_pending());
        assert!(!policy.effective(), "no real icon yet");

        // Not ready: never hide, and keep waiting.
        assert!(!policy.hide_for_startup(false));
        assert!(policy.startup_hide_pending());
        assert_eq!(policy.next_visibility(false), Visibility::Remain);
        policy.observe_icon(false);
        assert!(!policy.hide_for_startup(false));
        assert!(policy.startup_hide_pending());

        // Real NIM_ADD success: hide once through the policy.
        policy.observe_icon(true);
        assert!(policy.effective());
        assert!(policy.hide_for_startup(false));
        assert!(!policy.startup_hide_pending());
        // The window is hidden now; next_visibility neither hides twice nor
        // contradicts the hide while the icon stays ready.
        assert_eq!(policy.next_visibility(false), Visibility::Remain);

        // Icon lost after hiding: restore exactly the window we hid, once.
        policy.observe_icon(false);
        assert_eq!(policy.next_visibility(false), Visibility::ShowWithoutFocus);
        assert_eq!(policy.next_visibility(false), Visibility::Remain);
    }

    #[test]
    fn startup_hide_is_not_performed_while_quitting() {
        let mut policy = TrayPolicy::default();
        policy.request_startup_hidden();
        policy.observe_icon(true);
        assert!(!policy.hide_for_startup(true));
        assert!(!policy.startup_hide_pending());
        assert_eq!(policy.next_visibility(false), Visibility::Remain);
        assert_eq!(
            policy.next_visibility(false),
            Visibility::Remain,
            "nothing was hidden, so nothing may be restored later"
        );
    }

    #[test]
    fn user_show_cancels_pending_startup_hide() {
        let mut policy = TrayPolicy::default();
        policy.request_startup_hidden();
        policy.user_show();
        assert!(!policy.startup_hide_pending());
        policy.observe_icon(true);
        assert!(!policy.hide_for_startup(false));
        assert_eq!(policy.next_visibility(false), Visibility::Remain);
        policy.observe_icon(false);
        assert_eq!(
            policy.next_visibility(false),
            Visibility::Remain,
            "Show already left the window visible; no restore is owed"
        );
    }

    #[test]
    fn failed_startup_cancels_pending_so_late_readiness_never_hides() {
        let mut policy = TrayPolicy::default();
        policy.request_startup_hidden();
        policy.cancel_startup_hide();
        assert!(!policy.startup_hide_pending());
        policy.observe_icon(false);
        assert!(!policy.hide_for_startup(false));
        policy.observe_icon(true);
        assert!(!policy.hide_for_startup(false));
        assert_eq!(policy.next_visibility(false), Visibility::Remain);
    }

    #[test]
    fn explicit_disable_cancels_startup_hide_and_restores_a_window_hidden_here() {
        let mut policy = TrayPolicy::default();
        policy.request_startup_hidden();
        policy.observe_icon(true);
        assert!(policy.hide_for_startup(false));
        policy.set_requested(false);
        assert!(!policy.startup_hide_pending());
        assert!(!policy.effective());
        assert_eq!(policy.next_visibility(false), Visibility::ShowWithoutFocus);
        assert_eq!(policy.next_visibility(false), Visibility::Remain);

        let mut waiting = TrayPolicy::default();
        waiting.request_startup_hidden();
        waiting.set_requested(false);
        assert!(!waiting.startup_hide_pending());
        assert!(!waiting.requested());
        waiting.observe_icon(true);
        assert!(!waiting.hide_for_startup(false));
        assert_eq!(waiting.next_visibility(false), Visibility::Remain);
    }
}
