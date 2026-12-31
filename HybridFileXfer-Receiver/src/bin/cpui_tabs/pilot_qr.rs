//! Native host of the isolated CPUI "扫码连接" child window.
//!
//! Baseline: the locked Slint GUI in `src/bin/gui_slint.rs`, comments and
//! `fill_qr_window` at 2374-2429, and window creation / hook / close / expiry /
//! main-click wiring at 2648-2736. The appearance is the pure
//! [`super::pair_view::QrView`]; this module supplies it with state and owns the
//! window lifecycle.
//!
//! What this module reuses, unchanged
//! ----------------------------------
//! * `hfx_receiver::qr` generates the token, pairing secret, existing secure
//!   pairing URL and the RGBA bitmap. No key, token, URL or QR algorithm is
//!   implemented here.
//! * `hfx_receiver::webserve::arm_invite(token, secret, ttl)` / `disarm_invite()`
//!   remain the one authority for a live one-time invitation. This module never
//!   inspects or changes the invite, verification, replay or rate-limit rules.
//! * `webserve::set_qr_hook` is registered once, at startup, with a wrapper that
//!   first forwards the original callback `engine::push_manual_peer(ip, port,
//!   secret, expires)` untouched, in the baseline's order and threading, and
//!   only then records that the existing hook accepted this report.
//! * The existing engine does the connecting. This host does not start, stop or
//!   reconfigure it, and has no "paired" or "connected" success state: a QR
//!   invitation is only offered to the existing backend, which alone decides
//!   the real outcome. The automatic close below retires the one-time visual
//!   invitation after its acceptance; it is not a pairing or trust receipt.
//!
//! Safety and lifetime contract
//! ----------------------------
//! * [`QrPilot::open`] takes an explicit `ready: bool` that the host computes
//!   from its already-running, authorized receive scope. Only `true` may ask
//!   the backend for a code; any other value returns [`QrOpenError::NotReady`]
//!   without calling the issuer and invalidates any earlier code.
//! * A new invite is requested only by that explicit user click/open. There is
//!   no lazy generation on a tick, no generation from a background thread and
//!   no refresh button. Calling `open(true)` again is another explicit user
//!   click and replaces the old invite and bitmap, as the Slint fill did.
//! * The one `QR_TTL` of five minutes is passed unchanged to both
//!   `arm_invite` and the displayed deadline. At the deadline the invite is
//!   disarmed, the bitmap is dropped and the window shows only the expired
//!   message (the Close button remains); expiry never auto-closes it. Closing
//!   the window (button, Escape or title-bar close) and the main receiver
//!   stopping also disarm immediately and drop the bitmap.
//! * Auto-close is event-driven and only for a real acceptance: the hook is
//!   invoked by `webserve` only after its own unexpired, unused invitation was
//!   verified and its secret taken. Each explicit invitation attempt receives a
//!   fresh host-local id. The production backend arms a one-way SHA-256 tag of
//!   that invitation's temporary secret before arming the invite; the hook
//!   compares its report against the tag of the currently armed invitation,
//!   forgets the tag on first match, queues only that host invitation id, and
//!   wakes CPUI. [`QrPilot::show`], [`QrPilot::tick`] and [`QrPilot::sync`]
//!   retire a Live window only when the queued id is the id of the invitation
//!   it currently owns. A report for a replaced, closed, expired or reopened
//!   invitation, a duplicate or unknown id, or a wrong/stale tag is discarded;
//!   engine queue state (`manual_peers_pending`) is never consulted, so an
//!   unrelated pending peer cannot close a window. No timer or timeout infers
//!   that a scan happened.
//! * Only the rendered [`cpui::Bitmap`] is kept by [`QrPilot`], and only until
//!   one of those events or a real acceptance. No token, pairing secret, invite
//!   URL or plaintext QR payload is stored in `QrPilot`, returned from an API,
//!   included in an error or written to a log by this module. For correlation
//!   the production backend keeps only the one-way tag above plus the current
//!   invitation id until first use or disarm; raw secret bytes remain locals of
//!   the one generation call and the hook invocation, as before. The URL is
//!   dropped immediately after rendering.
//!
//! Host integration
//! ----------------
//! * Construct [`QrPilot::new`] once at startup while keeping the app's
//!   isolated profile alive; it installs the QR hook. Do not construct a second
//!   production instance just to retry a hook: `set_qr_hook` accepts one
//!   callback per process and this module needs that callback to be the
//!   original `push_manual_peer` forwarder (followed by its acceptance signal).
//! * In the main UI's explicit QR click, only after the host has verified its
//!   running/authorized scope, call
//!   `qr.open(ui, ready, dark)`. The UI's current HfxTheme dark flag is needed
//!   because the existing renderer bakes the light (#F0F0F0) or dark (#FFFFFF)
//!   code background into the bitmap. `open` also gives the backend the CPUI
//!   waker so a real hook acceptance schedules an `App::update` promptly, then
//!   queues the CPUI child window.
//! * Dispatch a non-main window to `qr.show(ui, dark, accent)`. Dark and accent
//!   are the host-read HfxTheme/system theme values; the view never reads the
//!   OS itself. `show` returns no fabricated success and handles Close/Escape;
//!   if the current invitation was accepted it instead queues the child to close
//!   without painting another frame.
//! * In the App's update loop call `qr.sync(app, main_running)` with the real
//!   engine lifecycle state (`true` only while the receiving engine is actually
//!   running). It expires a due code while `true`; while not running it closes
//!   the QR window, disarms and clears. A real acceptance for the current live
//!   invitation withdraws the invite, drops the bitmap, queues the child window
//!   to close and is reported as [`QrSync::Accepted`]; the engine is untouched.
//!   The host should also call `sync` or `tick` at least once a second while a
//!   live code exists (the host's running-engine tick already does); `show`
//!   additionally asks CPUI to repaint at the exact deadline.
//! * In `App::close_requested(window)`, if `qr.dismiss(window)` returns `true`,
//!   return `true`: the title-bar close has already disarmed and dropped the
//!   bitmap. A user Close button or Escape is handled inside `show`.
//!
//! `open` also accepts the theme's dark flag for bitmap generation; it does not
//! start the engine, call `webserve::init`, change the receive directory or
//! request a manual peer itself. Those remain host/engine responsibilities.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpui::{AppControl, Bitmap, Color, Options, Ui, Waker, Window};

use super::pair_view::{QrIntent, QrView, QR_MIN_HEIGHT, QR_TITLE, QR_WIDTH};

/// Lifetime of one QR invitation and of its displayed code. Identical to the
/// Slint `QR_TTL` and passed unchanged to `webserve::arm_invite` and display.
pub const QR_TTL: Duration = Duration::from_secs(300);
/// One QR module's baked pixel size, as in the Slint `render_on(..., 6, ...)`.
pub const QR_MODULE_PX: u32 = 6;

/// Host status when an invitation was issued and the bitmap is live. Baseline
/// wording from `fill_qr_window`; no token or URL is ever shown in the window.
pub const QR_STATUS_READY: &str = "请用手机 App 内的扫一扫扫码连接";
/// Host status after the displayed TTL elapsed and the code was invalidated.
pub const QR_STATUS_EXPIRED: &str = "这个码过期了，关掉再点一次「扫码连接」";
/// Explicit error: no LAN IPv4 could be selected, so no invite was armed.
pub const QR_STATUS_NO_LAN: &str = "这台电脑没有局域网地址（先连 Wi-Fi 或网线）";
/// Explicit error: the existing renderer refused/failed the QR bitmap. The
/// already-armed invite is withdrawn. Details are deliberately not logged with
/// any generated content.
pub const QR_STATUS_RENDER_FAILED: &str = "二维码生成失败，看日志";
/// Explicit refusal of `open(false)`: no code was generated or requested.
pub const QR_STATUS_NOT_READY: &str = "接收引擎尚未就绪，无法生成扫码邀请";

/// Why [`QrPilot::open`] did not leave a live code on screen.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum QrOpenError {
    /// The caller did not pass `ready == true`. The backend issuer was never
    /// called and no window was opened by this attempt.
    NotReady,
    /// The backend found no usable LAN IPv4 address. No invite was armed; an
    /// error window with [`QR_STATUS_NO_LAN`] is shown.
    NoLanAddress,
    /// The existing QR renderer failed after arming. The invite was disarmed,
    /// no bitmap is retained, and an error window with [`QR_STATUS_RENDER_FAILED`]
    /// is shown.
    RenderFailed,
}

impl QrOpenError {
    /// Stable user-facing wording for this error. Contains no generated value.
    pub const fn status_text(self) -> &'static str {
        match self {
            QrOpenError::NotReady => QR_STATUS_NOT_READY,
            QrOpenError::NoLanAddress => QR_STATUS_NO_LAN,
            QrOpenError::RenderFailed => QR_STATUS_RENDER_FAILED,
        }
    }
}

impl fmt::Display for QrOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.status_text())
    }
}

impl std::error::Error for QrOpenError {}

/// What the host currently knows about the QR child window.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum QrPhase {
    /// No code and no error window. The child window is closed or queued to
    /// close; nothing is armed by this host and no bitmap is retained.
    Closed,
    /// An invite is armed for the remaining TTL and a rendered bitmap is held
    /// for display. This is presentation state only: being Live is not evidence
    /// of a scan. A real acceptance delivered by the existing QR hook retires it
    /// to Closed automatically; expiry moves it to Expired instead.
    Live,
    /// The displayed TTL elapsed: disarmed and bitmap dropped. The child
    /// window stays open only to show the expired sentence and Close.
    Expired,
    /// Error window: no usable LAN address, no invite, no bitmap.
    NoLanAddress,
    /// Error window: rendering failed after arming; invite disarmed, no bitmap.
    RenderFailed,
}

/// Result of one background synchronisation step, for host logging or tests.
/// Only Accepted reports a backend event: the existing QR hook accepted a real,
/// valid scan report for the invitation this host currently owns. None of these
/// values claims that the phone paired, wrote trust or connected; the existing
/// engine alone decides that outcome.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum QrSync {
    /// Nothing changed in this step.
    Unchanged,
    /// The TTL just elapsed: invite withdrawn, bitmap dropped, window retained
    /// showing the expired message. A repaint was requested. Expiry never
    /// auto-closes the window.
    Expired,
    /// The existing QR hook accepted a valid report for the current live
    /// invitation: the invite was withdrawn, the bitmap dropped and the child
    /// window queued to close. The engine was not stopped or reconfigured and
    /// continues its own reverse connection/pairing. Reports for an older,
    /// replaced or already closed invitation never produce this value.
    Accepted,
    /// The main receiver is no longer running, or the state was already closed:
    /// the invite was withdrawn, bitmap dropped and the child window closed.
    Closed,
    /// A requested native child did not open or no longer exists. The host
    /// revoked the invitation rather than keeping an undisplayable code live.
    WindowLost,
}

/// Host-local identity of one explicit invitation attempt. It is a counter, not
/// derived from the QR token or secret; it only lets the UI reject reports that
/// belong to an earlier, replaced, closed or reopened invitation.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct InviteId(u64);

const SECRET_TAG_LEN: usize = 32;

/// One-way correlation tag of the temporary invitation secret. Raw secret bytes
/// are hashed on the issuing stack and inside the hook; only this digest is
/// held while an invitation is armed, and it is forgotten on first use/disarm.
fn secret_tag(secret: &[u8; 32]) -> [u8; SECRET_TAG_LEN] {
    let digest = ring::digest::digest(&ring::digest::SHA256, &secret[..]);
    let mut tag = [0u8; SECRET_TAG_LEN];
    tag.copy_from_slice(digest.as_ref());
    tag
}

/// Fixed-length comparison without an early exit on the first differing byte.
fn secret_tags_equal(left: &[u8; SECRET_TAG_LEN], right: &[u8; SECRET_TAG_LEN]) -> bool {
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= *a ^ *b;
    }
    difference == 0
}

/// What the production hook may still accept. At most one invitation is armed
/// at a time, and its tag is removed before any accepted id is published, so a
/// duplicate or late invocation with the same old secret cannot be attributed
/// to a newer invitation.
struct ArmedInvitation {
    id: InviteId,
    tag: [u8; SECRET_TAG_LEN],
}

struct HookMailboxState {
    armed: Option<ArmedInvitation>,
    accepted: Vec<InviteId>,
    waker: Option<Waker>,
}

/// Self-contained bridge from the background hook to the UI thread. It holds
/// no token, URL, raw secret or plaintext pixels; only the correlation tag and
/// host-local invitation ids. take_accepted is non-blocking and never talks
/// to the engine or its pending-peer queue.
struct HookMailbox {
    state: Mutex<HookMailboxState>,
}

impl HookMailbox {
    fn new() -> Self {
        Self {
            state: Mutex::new(HookMailboxState {
                armed: None,
                accepted: Vec::new(),
                waker: None,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HookMailboxState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A new explicit issuance starts. Anything queued for an older invitation
    /// is stale now and is dropped before the new tag becomes armed.
    fn arm(&self, id: InviteId, tag: [u8; SECRET_TAG_LEN]) {
        let mut state = self.lock();
        state.accepted.clear();
        state.armed = Some(ArmedInvitation { id, tag });
    }

    /// Manual close, expiry, replacement, error or main stop withdraws whatever
    /// could still be accepted or consumed for this invitation.
    fn forget(&self) {
        let mut state = self.lock();
        state.armed = None;
        state.accepted.clear();
    }

    /// Remember the latest CPUI waker. Cloned only when a real report matches.
    fn set_waker(&self, waker: Waker) {
        self.lock().waker = Some(waker);
    }

    /// Called after the existing hook forwarded an accepted report. Only an
    /// exact tag match against the currently armed invitation publishes its id;
    /// the tag is consumed first, so only the first matching report counts.
    fn accept(&self, tag: &[u8; SECRET_TAG_LEN]) {
        let waker = {
            let mut state = self.lock();
            let id = match state.armed.as_ref() {
                Some(armed) if secret_tags_equal(&armed.tag, tag) => armed.id,
                _ => return,
            };
            state.armed = None;
            state.accepted.push(id);
            state.waker.clone()
        };
        // Wake outside the lock: CPUI may immediately run its update routine
        // on its own thread and call back into take_accepted.
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Drains ids delivered by matching hook invocations since the last call.
    fn take_accepted(&self) -> Vec<InviteId> {
        let mut state = self.lock();
        std::mem::take(&mut state.accepted)
    }
}

/// What the real backend needs for one generation call. ttl is the same QR_TTL
/// the host stores for display; background is the RGB code background selected
/// by the injected dark flag.
///
/// The backend is the only layer that touches the existing receiver APIs. It
/// must return only rendered pixels, never a token, secret or URL; its only
/// report channel is the opaque host invitation id of a real hook acceptance.
trait QrBackend {
    /// Registers the process-wide existing QR hook once at startup.
    fn install_hook(&mut self);
    /// Remembers the CPUI waker so a real hook acceptance can schedule update.
    fn set_waker(&mut self, waker: Waker);
    /// Monotonic clock used for the displayed deadline. Injectable in tests.
    fn now(&mut self) -> Instant;
    /// Asks the existing backend for one fresh invitation and its rendered
    /// bitmap, using exactly ttl for the backend invitation. invitation is this
    /// host's id for the one invitation armed here; production arms its
    /// acceptance tag for that exact id before calling arm_invite. On Err the
    /// caller withdraws anything the failed call may have armed.
    fn issue(
        &mut self,
        invitation: InviteId,
        ttl: Duration,
        background: [u8; 3],
    ) -> Result<Bitmap, QrOpenError>;
    /// Withdraws the current invitation, if any, through the existing API and
    /// forgets any still-armed tag or unconsumed acceptance.
    fn disarm(&mut self);
    /// Drains hook acceptances already delivered for this backend. Returns only
    /// host-local ids; synthetic tests inject ids here instead of using a hook.
    fn take_accepted(&mut self) -> Vec<InviteId>;
}

/// Production adapter: only forwards to the receiver's existing QR and engine
/// APIs. No algorithm, verification step or queue handling is reimplemented.
struct HfxQrBackend {
    mailbox: Arc<HookMailbox>,
}

impl HfxQrBackend {
    fn new() -> Self {
        Self {
            mailbox: Arc::new(HookMailbox::new()),
        }
    }
}

impl QrBackend for HfxQrBackend {
    fn install_hook(&mut self) {
        // The same Slint forwarding as gui_slint.rs 2665-2667: values arrive
        // from the existing verified /qr-v2 path and are forwarded first,
        // untouched. Only a hook invocation that actually happened is then
        // offered to the mailbox; this wrapper never decides validity itself.
        let mailbox = Arc::clone(&self.mailbox);
        hfx_receiver::webserve::set_qr_hook(Box::new(move |ip, port, secret, expires| {
            hfx_receiver::engine::push_manual_peer(ip, port, secret, expires);
            let tag = secret_tag(&secret);
            mailbox.accept(&tag);
        }));
    }

    fn set_waker(&mut self, waker: Waker) {
        self.mailbox.set_waker(waker);
    }

    fn now(&mut self) -> Instant {
        Instant::now()
    }

    fn issue(
        &mut self,
        invitation: InviteId,
        ttl: Duration,
        background: [u8; 3],
    ) -> Result<Bitmap, QrOpenError> {
        // Baseline order and existing primitives from fill_qr_window. Locals
        // stay on this stack frame only; none is logged or returned.
        let Some(host) = hfx_receiver::netif::pick_lan(&hfx_receiver::netif::local_ipv4()) else {
            return Err(QrOpenError::NoLanAddress);
        };
        let token = hfx_receiver::qr::new_token();
        let secret = hfx_receiver::qr::new_pairing_secret();
        // Arm the correlation tag before the invite can be reported. Only a
        // one-way digest is kept; the raw secret stays a local.
        self.mailbox.arm(invitation, secret_tag(&secret));
        let rendered = {
            let url = hfx_receiver::qr::secure_pair_url(
                host,
                hfx_receiver::webserve::WEB_PORT,
                &token,
                &secret,
            );
            // Hand the same TTL used for the display deadline to the existing
            // invite authority, then render with the existing renderer.
            hfx_receiver::webserve::arm_invite(token, secret, ttl);
            let rendered = hfx_receiver::qr::render_on(
                &url,
                QR_MODULE_PX,
                hfx_receiver::qr::QUIET_MODULES,
                background,
            );
            // Drop the plaintext URL before converting/storing pixels. It is
            // never retained in QrPilot or written anywhere by this module.
            rendered
        };
        match rendered {
            Ok(bitmap) => {
                // Keep only the CPUI RGBA bitmap. If construction rejects it
                // the caller withdraws the invitation just armed above.
                Bitmap::from_rgba(bitmap.width, bitmap.height, bitmap.rgba).ok_or_else(|| {
                    hfx_receiver::log::warn(&format!(
                        "CPUI 扫码：二维码位图构建失败（{}x{}）",
                        bitmap.width, bitmap.height
                    ));
                    QrOpenError::RenderFailed
                })
            }
            Err(error) => {
                // Never log the plaintext URL/token/secret; the renderer error
                // itself is safe and makes the exported error report actionable.
                hfx_receiver::log::warn(&format!("CPUI 扫码：二维码渲染失败：{error}"));
                Err(QrOpenError::RenderFailed)
            }
        }
    }

    fn disarm(&mut self) {
        hfx_receiver::webserve::disarm_invite();
        self.mailbox.forget();
    }

    fn take_accepted(&mut self) -> Vec<InviteId> {
        self.mailbox.take_accepted()
    }
}

/// RGB baked into the QR bitmap background, matching QrWindow.code-bg:
/// white in dark appearance, otherwise the light dialog background #F0F0F0.
fn bitmap_background(dark: bool) -> [u8; 3] {
    if dark {
        [0xFF, 0xFF, 0xFF]
    } else {
        [0xF0, 0xF0, 0xF0]
    }
}

/// Host of the one CPUI QR child window.
///
/// The struct stores presentation state (the rendered bitmap while live, host
/// wording, the displayed deadline and an error kind) plus the host-local id of
/// the one invitation it currently owns. It never stores a token, pairing
/// secret, URL or plaintext payload; the production backend keeps only the
/// one-way correlation tag, host-local id and CPUI waker described in the
/// module documentation.
pub struct QrPilot {
    backend: Box<dyn QrBackend>,
    bitmap: Option<Bitmap>,
    status_text: String,
    deadline: Option<Instant>,
    error: Option<QrOpenError>,
    phase: QrPhase,
    window_open: bool,
    next_invitation: u64,
    /// Present only while this host owns an invitation it successfully armed.
    invitation: Option<InviteId>,
}

impl fmt::Debug for QrPilot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Deliberately no backend contents. bitmap only reports dimensions,
        // exactly like cpui::Bitmap's own Debug; status/deadline/error contain
        // no generated value.
        f.debug_struct("QrPilot")
            .field("phase", &self.phase)
            .field("window_open", &self.window_open)
            .field("bitmap", &self.bitmap.as_ref().map(Bitmap::size))
            .field("status_text", &self.status_text)
            .field("deadline", &self.deadline)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl QrPilot {
    /// Production host. Installs the forwarding `push_manual_peer` hook wrapper
    /// through `webserve::set_qr_hook` at startup and creates the acceptance
    /// mailbox. It generates nothing and opens no window; the first code exists
    /// only after an explicit [`Self::open`].
    pub fn new() -> Self {
        Self::with_backend(Box::new(HfxQrBackend::new()))
    }

    /// Explicit production alias for hosts that prefer not to rely on
    /// `Default`. Same startup hook registration as [`Self::new`].
    pub fn production() -> Self {
        Self::new()
    }

    fn with_backend(mut backend: Box<dyn QrBackend>) -> Self {
        backend.install_hook();
        Self {
            backend,
            bitmap: None,
            status_text: String::new(),
            deadline: None,
            error: None,
            phase: QrPhase::Closed,
            window_open: false,
            next_invitation: 0,
            invitation: None,
        }
    }

    /// Identity of the child window in CPUI's multi-window application.
    pub fn window() -> Window {
        Window::named("cpui-pilot-qr-window")
    }

    /// Whether `window` is the QR child this host draws and dismisses.
    pub fn is_window(window: Window) -> bool {
        window == Self::window()
    }

    fn options() -> Options {
        // Baseline QrWindow: title 扫码连接, 340 wide, minimum height 440.
        Options::new(QR_TITLE)
            .size(QR_WIDTH, QR_MIN_HEIGHT)
            .min_size(QR_WIDTH, QR_MIN_HEIGHT)
    }

    /// Current presentation/error state.
    pub fn phase(&self) -> QrPhase {
        self.phase
    }

    /// True while the CPUI child window is queued, visible (live or expired)
    /// or showing an explicit error.
    pub fn is_open(&self) -> bool {
        self.window_open
    }

    /// True only while a rendered QR bitmap is retained for display. False
    /// after expiry, accepted-report auto-close, manual close, main stop, or
    /// either explicit error.
    pub fn has_bitmap(&self) -> bool {
        self.bitmap.is_some()
    }

    /// Host-supplied status sentence currently shown in the window. It never
    /// contains a token, secret or URL. Empty when Closed.
    pub fn status_text(&self) -> &str {
        &self.status_text
    }

    /// Last explicit refusal/error, if any. Cleared on the next successful
    /// issue; retained for diagnostics after closing an error window.
    pub fn last_error(&self) -> Option<QrOpenError> {
        self.error
    }

    /// Displayed deadline of the current live code. None once invalidated.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Time left on the displayed TTL, observed through the host clock. None
    /// unless the current phase is Live.
    pub fn remaining(&mut self) -> Option<Duration> {
        if self.phase != QrPhase::Live {
            return None;
        }
        let deadline = self.deadline?;
        Some(deadline.saturating_duration_since(self.backend.now()))
    }

    /// Explicit QR click from the main window.
    ///
    /// `ready` is the host's authorization/readiness assertion: it must be
    /// literally `true` only when the already-started receiver is in the
    /// authorized scope for issuing an invitation. Every other value returns
    /// [`QrOpenError::NotReady`], calls no issuer and withdraws any previous
    /// code. This method never starts the engine or touches receive settings.
    ///
    /// `dark` is the host's current HfxTheme dark flag for baking the bitmap
    /// background. On a ready call a fresh invitation and render are requested
    /// once, replacing any earlier code, and the child window is queued/raised.
    /// `NoLanAddress` and `RenderFailed` still show their explicit error in the
    /// window (with no bitmap and nothing armed). The return value lets the
    /// caller surface the same clear error in the main UI if it wishes.
    ///
    /// The current CPUI waker is handed to the backend on every call so that a
    /// real hook acceptance for this invitation wakes the App::update loop; it
    /// is never used to generate or retract an invitation by itself.
    pub fn open(&mut self, ui: &mut Ui<'_>, ready: bool, dark: bool) -> Result<(), QrOpenError> {
        self.backend.set_waker(ui.waker());
        let result = self.begin(ready, dark);
        if !matches!(result, Err(QrOpenError::NotReady)) {
            ui.open_window(Self::window(), Self::options());
        }
        result
    }

    /// State transition behind [`Self::open`], kept free of CPUI window queues
    /// so it can be driven with a fake backend and synthetic bitmap.
    fn begin(&mut self, ready: bool, dark: bool) -> Result<(), QrOpenError> {
        if !ready {
            self.error = Some(QrOpenError::NotReady);
            if self.phase != QrPhase::Closed || self.window_open {
                self.close_code();
            }
            return Err(QrOpenError::NotReady);
        }

        // A repeated explicit click retires the previous invitation and drops
        // its pixels before asking for a replacement. The old id is cleared too:
        // any report that was already queued for it can only be stale now.
        if self.phase == QrPhase::Live || self.bitmap.is_some() || self.deadline.is_some() {
            self.backend.disarm();
        }
        self.invitation = None;
        self.bitmap = None;
        self.deadline = None;
        self.error = None;
        self.status_text.clear();

        // Every ready attempt gets a fresh host-local id. It is never derived
        // from the QR token or secret, so it is safe to keep in presentation
        // state and in tests.
        self.next_invitation = self.next_invitation.wrapping_add(1);
        if self.next_invitation == 0 {
            self.next_invitation = 1;
        }
        let invitation = InviteId(self.next_invitation);

        // One clock reading and one TTL feed both the backend invitation and
        // the displayed deadline. The CPUI window is opened by `open` below.
        let issued_at = self.backend.now();
        let ttl = QR_TTL;
        match self.backend.issue(invitation, ttl, bitmap_background(dark)) {
            Ok(bitmap) => {
                self.bitmap = Some(bitmap);
                self.deadline = Some(issued_at + ttl);
                self.status_text = QR_STATUS_READY.to_owned();
                self.invitation = Some(invitation);
                self.phase = QrPhase::Live;
                self.window_open = true;
                Ok(())
            }
            Err(error) => {
                let error = match error {
                    QrOpenError::NoLanAddress => QrOpenError::NoLanAddress,
                    // NotReady is not an issuer outcome; never surface it as a
                    // backend failure that leaves something armed.
                    _ => QrOpenError::RenderFailed,
                };
                // Withdraw even if a partially failed generation had already
                // armed an invite/tag, and never keep a bitmap on an error path.
                self.backend.disarm();
                self.invitation = None;
                self.bitmap = None;
                self.deadline = None;
                self.status_text = error.status_text().to_owned();
                self.error = Some(error);
                self.phase = match error {
                    QrOpenError::NoLanAddress => QrPhase::NoLanAddress,
                    _ => QrPhase::RenderFailed,
                };
                self.window_open = true;
                Err(error)
            }
        }
    }

    /// Draws the QR child for the current host-read appearance and handles its
    /// only button/Escape. Call this when `ui.window() == QrPilot::window()`.
    ///
    /// `dark` and `accent` are injected from the host's current HfxTheme, not
    /// read from the OS here. A live code requests a CPUI repaint at its exact
    /// deadline. Closing reports no success: it only withdraws the invitation
    /// and drops the bitmap.
    ///
    /// Real acceptance for the invitation this host currently owns is consumed
    /// here too: a Live window is retired without painting another frame and is
    /// queued for native close. A queued report for any other invitation is
    /// drained and ignored, so an old scan can never close a replacement. If no
    /// report matched, expiry and Close/Escape behave exactly as before.
    pub fn show(&mut self, ui: &mut Ui<'_>, dark: bool, accent: Color) {
        let accepted = self.take_matching_accepted();
        if self.phase == QrPhase::Closed {
            // Never paint a stale code for a closed host state.
            ui.close_window();
            return;
        }
        if self.phase == QrPhase::Live && accepted {
            // The existing hook already accepted this invitation's report for
            // the engine. Its one-time visual is finished: withdraw, drop the
            // pixels and close the child without presenting a success state.
            self.close_code();
            ui.close_window();
            return;
        }
        let now = self.backend.now();
        let _ = self.expire_at(now);

        let view = QrView {
            bitmap: self.bitmap.clone(),
            status_text: self.status_text.clone(),
            dark,
            expired: self.phase != QrPhase::Live,
            accent,
        };
        if view.show(ui) == Some(QrIntent::Close) {
            self.close_code();
            ui.close_window();
            return;
        }
        if self.phase == QrPhase::Live {
            if let Some(deadline) = self.deadline {
                let now = self.backend.now();
                if let Some(remaining) = deadline.checked_duration_since(now) {
                    if !remaining.is_zero() {
                        // Even if the host has no active refresh tick, CPUI wakes
                        // at the displayed deadline; `expire_at` above is also a guard.
                        ui.request_repaint_after(remaining);
                    }
                }
            }
        }
    }

    /// Advances host bookkeeping without drawing. Returns true when this call
    /// retires a live code, either because the existing hook really accepted its
    /// invitation (wrapped as an automatic close: withdraw invite, drop bitmap,
    /// window state Closed) or because the displayed deadline elapsed (the
    /// existing Expired warning window stays open; expiry alone never closes).
    /// A real acceptance already queued for the live invitation wins over a
    /// simultaneous deadline because the backend only accepts an unexpired
    /// invite. Reports for other invitation ids are drained and ignored.
    pub fn tick(&mut self) -> bool {
        let now = self.backend.now();
        let accepted = self.take_matching_accepted();
        if self.phase == QrPhase::Live && accepted {
            self.close_code();
            return true;
        }
        self.expire_at(now)
    }

    fn expire_at(&mut self, now: Instant) -> bool {
        if self.phase != QrPhase::Live {
            return false;
        }
        let Some(deadline) = self.deadline else {
            return false;
        };
        if now < deadline {
            return false;
        }
        self.backend.disarm();
        self.invitation = None;
        // Dropping the last owned handle releases the RGBA pixels. No bitmap is
        // kept hidden or dimmed after expiry.
        self.bitmap = None;
        self.deadline = None;
        self.error = None;
        self.status_text = QR_STATUS_EXPIRED.to_owned();
        self.phase = QrPhase::Expired;
        true
    }

    /// Drains every report delivered by the real hook and answers whether one
    /// belongs to the single invitation this host currently owns. Ids for older,
    /// replaced, closed or unknown invitations are stale and dropped here; the
    /// engine pending queue, elapsed time or any other state is never consulted.
    fn take_matching_accepted(&mut self) -> bool {
        let current = self.invitation;
        self.backend
            .take_accepted()
            .into_iter()
            .any(|accepted| Some(accepted) == current)
    }

    /// Pure lifecycle step used by [`Self::sync`] and by fake-backend tests.
    /// Reports are always drained. A matching report retires only a Live window;
    /// a report for the current id that arrives after expiry/close is stale and
    /// cannot close the warning window. Expiry alone returns Expired and never
    /// auto-closes.
    fn sync_core(&mut self, main_running: bool, now: Instant) -> QrSync {
        let accepted = self.take_matching_accepted();
        if !main_running {
            if self.phase == QrPhase::Closed
                && !self.window_open
                && self.bitmap.is_none()
                && self.deadline.is_none()
            {
                return QrSync::Unchanged;
            }
            self.close_code();
            return QrSync::Closed;
        }
        if self.phase == QrPhase::Live && accepted {
            self.close_code();
            return QrSync::Accepted;
        }
        if self.expire_at(now) {
            QrSync::Expired
        } else {
            QrSync::Unchanged
        }
    }

    fn retire_missing_window(&mut self, present: bool) -> bool {
        if !present && self.window_open {
            self.close_code();
            true
        } else {
            false
        }
    }

    /// Background lifecycle sync for the app's `update` loop.
    ///
    /// `main_running` must be the host's real engine state (`true` only while
    /// the already-started receiver is running). When true a real hook
    /// acceptance for the current Live invitation closes it immediately
    /// (returning `QrSync::Accepted` after queuing the native child to close,
    /// with no engine action); otherwise a due code expires or an unavailable
    /// native window is revoked. When false any live, expired or error QR
    /// window is closed, its invite withdrawn and its bitmap dropped. An
    /// orphaned CPUI window whose host state is already Closed is also closed.
    pub fn sync(&mut self, app: &mut AppControl<'_>, main_running: bool) -> QrSync {
        // CPUI 0.4 applies a UI frame's open requests before the next App::update
        // and removes failed child creations from AppControl::windows().
        let present = app.windows().contains(&Self::window());
        if main_running && self.retire_missing_window(present) {
            app.waker().wake();
            return QrSync::WindowLost;
        }
        let now = self.backend.now();
        match self.sync_core(main_running, now) {
            QrSync::Expired => {
                app.waker().wake();
                QrSync::Expired
            }
            QrSync::Accepted => {
                // The invitation is already withdrawn and its pixels dropped by
                // sync_core. Only the child is queued to close; the engine's
                // reverse connection/pairing that the hook handed over keeps
                // running untouched.
                app.close_window(Self::window());
                app.waker().wake();
                QrSync::Accepted
            }
            QrSync::Closed => {
                app.close_window(Self::window());
                app.waker().wake();
                QrSync::Closed
            }
            QrSync::Unchanged => {
                if !self.window_open && present {
                    // For example a NotReady click retired the host state while
                    // the native child was still finishing its close.
                    app.close_window(Self::window());
                    app.waker().wake();
                    QrSync::Closed
                } else {
                    QrSync::Unchanged
                }
            }
            QrSync::WindowLost => unreachable!("native window state is handled above"),
        }
    }

    /// Withdraws any code and drops retained pixels. If the CPUI child window
    /// is still open, the host closes it on its next `sync` (or use
    /// [`Self::dismiss`] from the close-request path).
    pub fn close(&mut self) {
        if self.phase == QrPhase::Closed
            && !self.window_open
            && self.bitmap.is_none()
            && self.deadline.is_none()
        {
            return;
        }
        self.close_code();
    }

    /// Title-bar close-request handler. Returns true only for the QR child; the
    /// host must then return true from `App::close_requested`. Already
    /// withdrawn the invite and dropped the bitmap (and any still-pending
    /// acceptance for this invitation); never reports success.
    pub fn dismiss(&mut self, window: Window) -> bool {
        if !Self::is_window(window) {
            return false;
        }
        self.close();
        true
    }

    fn close_code(&mut self) {
        // disarm() also forgets the backend tag and any unconsumed report, so
        // nothing from this invitation can be attributed after it closed.
        self.backend.disarm();
        self.invitation = None;
        self.bitmap = None;
        self.deadline = None;
        self.status_text.clear();
        self.phase = QrPhase::Closed;
        self.window_open = false;
    }
}

impl Default for QrPilot {
    fn default() -> Self {
        Self::new()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    use cpui::accesskit::Role;
    use cpui::{App, Context, Key, Offscreen, Theme};

    // Tests never construct QrPilot::new()/production(): the production adapter
    // is compile-checked only here. Every executed test uses this fake backend
    // and its solid-color synthetic RGBA rectangles, never the receiver's QR
    // generator, token/secret/URL helpers, invite store, hook, network or engine.
    // Acceptances are injected as opaque host invitation ids by the tests; no
    // real hook, secret or engine pending queue is involved.
    type FakeReply = Result<(), QrOpenError>;

    struct FakeState {
        now: Instant,
        hook_installs: usize,
        waker_sets: usize,
        issue_calls: usize,
        issued_invitations: Vec<InviteId>,
        ttls: Vec<Duration>,
        backgrounds: Vec<[u8; 3]>,
        replies: VecDeque<FakeReply>,
        /// Synthetic delivery queue standing in for hook acceptances. It is
        /// deliberately independent of disarm/armed so stale ids can still be
        /// presented to QrPilot after a replacement or reopen.
        accepted: VecDeque<InviteId>,
        armed: bool,
        disarms: usize,
        ops: Vec<&'static str>,
        next_seed: u8,
    }

    impl FakeState {
        fn new() -> Self {
            Self {
                now: Instant::now(),
                hook_installs: 0,
                waker_sets: 0,
                issue_calls: 0,
                issued_invitations: Vec::new(),
                ttls: Vec::new(),
                backgrounds: Vec::new(),
                replies: VecDeque::new(),
                accepted: VecDeque::new(),
                armed: false,
                disarms: 0,
                ops: Vec::new(),
                next_seed: 0x40,
            }
        }

        fn advance(&mut self, by: Duration) {
            self.now += by;
        }
    }

    struct FakeBackend {
        state: Rc<RefCell<FakeState>>,
    }

    fn synthetic_bitmap(seed: u8) -> Bitmap {
        // 8x8 opaque solid color, deliberately not a QR pattern or credential.
        let pixel = [seed, 180, 77, 255];
        Bitmap::from_rgba(8, 8, pixel.repeat(64)).expect("synthetic RGBA")
    }

    fn synthetic_rgb(seed: u8) -> u32 {
        (u32::from(seed) << 16) | (180 << 8) | 77
    }

    impl QrBackend for FakeBackend {
        fn install_hook(&mut self) {
            let mut state = self.state.borrow_mut();
            state.hook_installs += 1;
            state.ops.push("install_hook");
        }

        fn set_waker(&mut self, _waker: Waker) {
            // Real CPUI wakes are not driven by synthetic tests; only count that
            // every explicit open hands its current waker to the backend.
            self.state.borrow_mut().waker_sets += 1;
        }

        fn now(&mut self) -> Instant {
            self.state.borrow().now
        }

        fn issue(
            &mut self,
            invitation: InviteId,
            ttl: Duration,
            background: [u8; 3],
        ) -> Result<Bitmap, QrOpenError> {
            let mut state = self.state.borrow_mut();
            state.issue_calls += 1;
            state.issued_invitations.push(invitation);
            state.ttls.push(ttl);
            state.backgrounds.push(background);
            state.ops.push("issue");
            let reply = state.replies.pop_front().unwrap_or(Ok(()));
            match reply {
                Ok(()) => {
                    state.armed = true;
                    state.ops.push("issue:ok");
                    let seed = state.next_seed;
                    state.next_seed = state.next_seed.wrapping_add(17);
                    drop(state);
                    Ok(synthetic_bitmap(seed))
                }
                Err(QrOpenError::RenderFailed) => {
                    // Simulate the real renderer failing after arm_invite ran.
                    state.armed = true;
                    state.ops.push("issue:render-failed-after-arm");
                    Err(QrOpenError::RenderFailed)
                }
                Err(QrOpenError::NoLanAddress) => {
                    state.armed = false;
                    state.ops.push("issue:no-lan");
                    Err(QrOpenError::NoLanAddress)
                }
                Err(QrOpenError::NotReady) => {
                    state.ops.push("issue:bad-not-ready");
                    Err(QrOpenError::NotReady)
                }
            }
        }

        fn disarm(&mut self) {
            let mut state = self.state.borrow_mut();
            state.armed = false;
            state.disarms += 1;
            state.ops.push("disarm");
        }

        fn take_accepted(&mut self) -> Vec<InviteId> {
            self.state.borrow_mut().accepted.drain(..).collect()
        }
    }

    fn fake_pilot() -> (Rc<RefCell<FakeState>>, QrPilot) {
        let state = Rc::new(RefCell::new(FakeState::new()));
        let backend = Box::new(FakeBackend {
            state: Rc::clone(&state),
        });
        let pilot = QrPilot::with_backend(backend);
        (state, pilot)
    }

    fn accent() -> Color {
        Color::hex(0x8b5cf6)
    }

    struct PilotUi {
        pilot: QrPilot,
        dark: bool,
        accent: Color,
    }

    impl PilotUi {
        fn new(pilot: QrPilot, dark: bool) -> Self {
            Self {
                pilot,
                dark,
                accent: accent(),
            }
        }
    }

    impl App for PilotUi {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.pilot.show(ui, self.dark, self.accent);
        }
    }

    fn qr_offscreen() -> (Context, Offscreen) {
        (
            Context::new(Theme::light()),
            Offscreen::new(QR_WIDTH, QR_MIN_HEIGHT, 1.0).expect("offscreen CPUI"),
        )
    }

    fn visible_text(ctx: &Context) -> Vec<(Role, String)> {
        let mut out = Vec::new();
        for (_, node) in ctx.accessibility().nodes.iter() {
            let role = node.role();
            if role == Role::Label {
                if let Some(text) = node.value() {
                    out.push((role, text.to_owned()));
                }
            } else if role == Role::Button {
                if let Some(text) = node.label() {
                    out.push((role, text.to_owned()));
                }
            }
        }
        out
    }

    fn pixel(target: &Offscreen, x: usize, y: usize) -> u32 {
        let snapshot = target.snapshot();
        snapshot.pixels[y * snapshot.width as usize + x] & 0x00ff_ffff
    }

    #[test]
    fn constants_match_the_baseline_and_fake_startup_installs_only_its_hook() {
        assert_eq!(QR_TTL, Duration::from_secs(300));
        assert_eq!(QR_MODULE_PX, 6);
        assert_eq!(QR_STATUS_READY, "请用手机 App 内的扫一扫扫码连接");
        assert_eq!(QR_STATUS_EXPIRED, "这个码过期了，关掉再点一次「扫码连接」");
        assert_eq!(
            QR_STATUS_NO_LAN,
            "这台电脑没有局域网地址（先连 Wi-Fi 或网线）"
        );
        assert_eq!(QR_STATUS_RENDER_FAILED, "二维码生成失败，看日志");
        assert!(!QR_STATUS_READY.contains("hfx://"));
        assert!(!QR_STATUS_READY.contains("成功"));
        assert_eq!(QrOpenError::NotReady.to_string(), QR_STATUS_NOT_READY);
        assert_eq!(QrOpenError::NoLanAddress.to_string(), QR_STATUS_NO_LAN);
        assert_eq!(
            QrOpenError::RenderFailed.to_string(),
            QR_STATUS_RENDER_FAILED
        );

        let (state, pilot) = fake_pilot();
        let state = state.borrow();
        assert_eq!(state.hook_installs, 1, "hook registered once on startup");
        assert_eq!(state.ops, vec!["install_hook"]);
        assert_eq!(state.issue_calls, 0, "startup generates no invitation");
        assert_eq!(state.disarms, 0);
        assert!(!state.armed);
        drop(state);

        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.is_open());
        assert!(!pilot.has_bitmap());
        assert_eq!(pilot.status_text(), "");
        assert_eq!(pilot.deadline(), None);
        assert_eq!(pilot.last_error(), None);
        assert_eq!(QrPilot::window(), Window::named("cpui-pilot-qr-window"));
        assert_ne!(QrPilot::window(), Window::MAIN);
        assert!(QrPilot::is_window(QrPilot::window()));
        assert!(!QrPilot::is_window(Window::MAIN));
    }

    #[test]
    fn not_ready_never_issues_and_any_previous_code_is_withdrawn() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(false, false), Err(QrOpenError::NotReady));
        {
            let state = state.borrow();
            assert_eq!(state.issue_calls, 0, "non-true ready must not generate");
            assert_eq!(state.disarms, 0, "nothing existed to disarm");
            assert!(!state.armed);
            assert_eq!(state.ops, vec!["install_hook"]);
        }
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.is_open());
        assert!(!pilot.has_bitmap());
        assert_eq!(pilot.last_error(), Some(QrOpenError::NotReady));
        assert_eq!(pilot.status_text(), "");
        assert_eq!(pilot.deadline(), None);

        assert_eq!(pilot.begin(true, false), Ok(()));
        state.borrow_mut().advance(Duration::from_secs(5));
        assert_eq!(pilot.phase(), QrPhase::Live);
        assert!(pilot.has_bitmap());
        assert!(state.borrow().armed);

        // A later non-ready call cannot leave the older invitation alive.
        assert_eq!(pilot.begin(false, true), Err(QrOpenError::NotReady));
        let state = state.borrow();
        assert_eq!(state.issue_calls, 1, "no replacement was generated");
        assert_eq!(state.disarms, 1, "old invitation withdrawn");
        assert!(!state.armed);
        assert_eq!(state.ttls, vec![QR_TTL]);
        drop(state);
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.is_open());
        assert!(!pilot.has_bitmap());
        assert_eq!(pilot.deadline(), None);
        assert_eq!(pilot.last_error(), Some(QrOpenError::NotReady));
        assert_eq!(pilot.status_text(), "");
        assert_eq!(pilot.remaining(), None);
    }

    #[test]
    fn ready_issues_once_with_the_same_ttl_for_backend_and_display_in_both_themes() {
        for dark in [false, true] {
            let (state, mut pilot) = fake_pilot();
            let issued_at = state.borrow().now;
            assert_eq!(pilot.begin(true, dark), Ok(()));
            let state_ref = state.borrow();
            assert_eq!(state_ref.hook_installs, 1);
            assert_eq!(state_ref.issue_calls, 1, "one explicit click, one issue");
            assert_eq!(
                state_ref.ttls,
                vec![QR_TTL],
                "backend receives five minutes"
            );
            assert_eq!(
                state_ref.backgrounds,
                vec![if dark { [255; 3] } else { [240; 3] }]
            );
            assert_eq!(state_ref.ops, vec!["install_hook", "issue", "issue:ok"]);
            assert!(state_ref.armed, "fake backend now holds an armed invite");
            assert_eq!(state_ref.disarms, 0);
            drop(state_ref);

            assert_eq!(pilot.phase(), QrPhase::Live);
            assert!(pilot.is_open());
            assert!(pilot.has_bitmap());
            assert_eq!(pilot.last_error(), None);
            assert_eq!(pilot.status_text(), QR_STATUS_READY);
            assert_eq!(pilot.deadline(), Some(issued_at + QR_TTL));
            assert_eq!(pilot.remaining(), Some(QR_TTL));
            // Exactly the synthetic solid bitmap the fake returned; no other
            // generated content is stored or exposed by the pilot.
            let bitmap = pilot.bitmap.as_ref().expect("held synthetic bitmap");
            assert_eq!(bitmap.size(), (8, 8));
            assert_eq!(bitmap.rgba(), &[0x40, 180, 77, 255].repeat(64)[..]);
        }
    }

    #[test]
    fn a_second_explicit_click_replaces_old_invite_bitmap_and_deadline() {
        let (state, mut pilot) = fake_pilot();
        let first_at = state.borrow().now;
        assert_eq!(pilot.begin(true, false), Ok(()));
        assert_eq!(pilot.bitmap.as_ref().expect("first bitmap").rgba()[0], 0x40);
        state.borrow_mut().advance(Duration::from_secs(10));
        let second_at = state.borrow().now;
        assert_eq!(second_at, first_at + Duration::from_secs(10));

        assert_eq!(pilot.begin(true, true), Ok(()));
        {
            let state = state.borrow();
            assert_eq!(state.issue_calls, 2);
            assert_eq!(state.ttls, vec![QR_TTL, QR_TTL]);
            assert_eq!(state.backgrounds, vec![[240; 3], [255; 3]]);
            assert_eq!(
                state.disarms, 1,
                "first invitation withdrawn before replacement"
            );
            assert!(state.armed);
            assert_eq!(
                state.ops,
                vec![
                    "install_hook",
                    "issue",
                    "issue:ok",
                    "disarm",
                    "issue",
                    "issue:ok"
                ]
            );
        }
        assert_eq!(pilot.phase(), QrPhase::Live);
        assert!(pilot.is_open());
        assert_eq!(pilot.status_text(), QR_STATUS_READY);
        assert_eq!(pilot.deadline(), Some(second_at + QR_TTL));
        assert_eq!(pilot.remaining(), Some(QR_TTL));
        // The old synthetic pixels are gone, replaced by the fake's second image.
        let bitmap = pilot.bitmap.as_ref().expect("replacement bitmap");
        assert_eq!(bitmap.rgba()[0], 0x51);
        assert_eq!(bitmap.rgba()[..4], [0x51, 180, 77, 255]);
        assert_eq!(pilot.last_error(), None);
    }

    #[test]
    fn tick_is_inert_before_deadline_then_disarms_and_drops_bitmap_at_expiry() {
        let (state, mut pilot) = fake_pilot();
        let issued_at = state.borrow().now;
        assert_eq!(pilot.begin(true, false), Ok(()));
        state
            .borrow_mut()
            .advance(QR_TTL - Duration::from_millis(1));
        assert!(
            !pilot.tick(),
            "one millisecond before the deadline stays live"
        );
        assert_eq!(pilot.phase(), QrPhase::Live);
        assert!(pilot.has_bitmap());
        assert!(state.borrow().armed);
        assert_eq!(state.borrow().disarms, 0);
        assert_eq!(pilot.deadline(), Some(issued_at + QR_TTL));
        assert_eq!(pilot.remaining(), Some(Duration::from_millis(1)));

        state.borrow_mut().advance(Duration::from_millis(1));
        assert!(pilot.tick(), "exactly at the displayed deadline expires");
        {
            let state = state.borrow();
            assert!(!state.armed, "existing invite backend was disarmed");
            assert_eq!(state.disarms, 1);
            assert_eq!(state.issue_calls, 1, "expiry never regenerates a code");
            assert_eq!(state.ttls, vec![QR_TTL]);
        }
        assert_eq!(pilot.phase(), QrPhase::Expired);
        assert!(pilot.is_open(), "warning window remains to explain expiry");
        assert!(!pilot.has_bitmap(), "in-memory bitmap is dropped");
        assert_eq!(pilot.deadline(), None);
        assert_eq!(pilot.error, None);
        assert_eq!(pilot.last_error(), None);
        assert_eq!(pilot.status_text(), QR_STATUS_EXPIRED);
        assert_eq!(pilot.remaining(), None);
        assert!(!pilot.tick(), "already expired is inert");
        assert_eq!(state.borrow().disarms, 1);
    }

    #[test]
    fn expired_window_explains_itself_with_no_bitmap_and_only_close() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        state.borrow_mut().advance(QR_TTL);
        assert!(pilot.tick());
        let (mut ctx, mut target) = qr_offscreen();
        let mut app = PilotUi::new(pilot, false);
        let _ = ctx.frame(&mut target, &mut app);

        assert_eq!(
            visible_text(&ctx),
            vec![
                (Role::Label, QR_STATUS_EXPIRED.to_owned()),
                (Role::Button, "关闭".to_owned()),
            ]
        );
        let snapshot = target.snapshot();
        assert_eq!((snapshot.width, snapshot.height), (340, 440));
        // No synthetic bitmap pixels remain anywhere in the frame.
        let stale = synthetic_rgb(0x40);
        for y in 0..440 {
            for x in 0..340 {
                assert_ne!(pixel(&target, x, y), stale, "expired frame at ({x},{y})");
            }
        }
        assert_eq!(
            pixel(&target, 170, 188),
            0xf0f0f0,
            "blank code area, not a faded secret"
        );
        assert_eq!(app.pilot.phase(), QrPhase::Expired);
        assert!(!app.pilot.has_bitmap());
        assert!(state.borrow().disarms >= 1);
        assert!(!state.borrow().armed);

        // Escape is the Close intent: withdraw again and close the host state.
        ctx.input.keys.push(Key::Escape);
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.keys.clear();
        assert_eq!(app.pilot.phase(), QrPhase::Closed);
        assert!(!app.pilot.is_open());
        assert!(!app.pilot.has_bitmap());
        assert_eq!(app.pilot.status_text(), "");
        assert!(!state.borrow().armed);
        assert_eq!(state.borrow().issue_calls, 1, "closing never regenerates");
    }

    #[test]
    fn live_window_paints_synthetic_bitmap_and_real_pointer_close_disarms_and_clears() {
        for dark in [false, true] {
            let (state, mut pilot) = fake_pilot();
            assert_eq!(pilot.begin(true, dark), Ok(()));
            let (mut ctx, mut target) = qr_offscreen();
            let mut app = PilotUi::new(pilot, dark);
            let _ = ctx.frame(&mut target, &mut app);

            assert_eq!(
                visible_text(&ctx),
                vec![
                    (Role::Label, QR_STATUS_READY.to_owned()),
                    (Role::Button, "关闭".to_owned()),
                ],
                "dark={dark}"
            );
            let bg = if dark { 0x202020 } else { 0xf0f0f0 };
            let code_bg = if dark { 0xffffff } else { 0xf0f0f0 };
            assert_eq!(pixel(&target, 0, 0), bg);
            assert_eq!(
                pixel(&target, 170, 20),
                code_bg,
                "injected dark flag reaches bitmap area"
            );
            assert_eq!(
                pixel(&target, 170, 188),
                synthetic_rgb(0x40),
                "host displays the synthetic bitmap from the fake backend"
            );
            assert_eq!(
                pixel(&target, 140, 400),
                if dark { 0x2b2b2b } else { 0xfbfbfb }
            );
            assert_eq!(app.pilot.phase(), QrPhase::Live);
            assert!(app.pilot.has_bitmap());
            assert!(state.borrow().armed);

            // Press alone does not close. Release over the one Close button does.
            ctx.input.pointer = Some((170.0, 414.0));
            ctx.input.pressed = true;
            ctx.input.down = true;
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(
                app.pilot.phase(),
                QrPhase::Live,
                "press alone must not close"
            );
            assert!(app.pilot.has_bitmap());
            assert!(state.borrow().armed);
            ctx.input.released = true;
            ctx.input.down = false;
            let _ = ctx.frame(&mut target, &mut app);
            ctx.input.released = false;
            ctx.input.down = false;
            ctx.input.pointer = None;
            assert_eq!(app.pilot.phase(), QrPhase::Closed, "dark={dark}");
            assert!(!app.pilot.is_open());
            assert!(!app.pilot.has_bitmap(), "bitmap dropped on close");
            assert_eq!(app.pilot.status_text(), "");
            assert_eq!(app.pilot.deadline(), None);
            let state = state.borrow();
            assert!(!state.armed, "invite disarmed on close");
            assert_eq!(state.disarms, 1);
            assert_eq!(state.issue_calls, 1);
            assert_eq!(state.ttls, vec![QR_TTL]);
        }
    }

    #[test]
    fn no_lan_is_an_explicit_error_with_no_armed_invite_and_accessible_wording() {
        let (state, mut pilot) = fake_pilot();
        state
            .borrow_mut()
            .replies
            .push_back(Err(QrOpenError::NoLanAddress));
        assert_eq!(pilot.begin(true, false), Err(QrOpenError::NoLanAddress));
        {
            let state = state.borrow();
            assert_eq!(
                state.issue_calls, 1,
                "backend was asked and reported no LAN"
            );
            assert_eq!(state.ttls, vec![QR_TTL]);
            assert_eq!(state.backgrounds, vec![[240; 3]]);
            assert!(!state.armed, "no-LAN path never leaves an invite armed");
            assert_eq!(state.disarms, 1, "issuer error path explicitly disarms");
            assert_eq!(
                state.ops,
                vec!["install_hook", "issue", "issue:no-lan", "disarm"]
            );
        }
        assert_eq!(pilot.phase(), QrPhase::NoLanAddress);
        assert!(pilot.is_open(), "error window displays the clear message");
        assert!(!pilot.has_bitmap());
        assert_eq!(pilot.deadline(), None);
        assert_eq!(pilot.remaining(), None);
        assert_eq!(pilot.error, Some(QrOpenError::NoLanAddress));
        assert_eq!(pilot.last_error(), Some(QrOpenError::NoLanAddress));
        assert_eq!(pilot.status_text(), QR_STATUS_NO_LAN);
        assert!(!pilot.status_text().contains("hfx://"));

        let (mut ctx, mut target) = qr_offscreen();
        let mut app = PilotUi::new(pilot, false);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            visible_text(&ctx),
            vec![
                (Role::Label, QR_STATUS_NO_LAN.to_owned()),
                (Role::Button, "关闭".to_owned()),
            ]
        );
        assert_eq!(pixel(&target, 170, 188), 0xf0f0f0, "no QR was generated");
        assert_ne!(
            pixel(&target, 170, 380),
            0xf0f0f0,
            "error sentence is painted"
        );
        assert_eq!(
            pixel(&target, 140, 400),
            0xfbfbfb,
            "Close button remains usable"
        );
        assert_eq!(app.pilot.phase(), QrPhase::NoLanAddress);

        // Close dismisses the error window; the error kind remains diagnosable.
        ctx.input.keys.push(Key::Escape);
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.keys.clear();
        assert_eq!(app.pilot.phase(), QrPhase::Closed);
        assert!(!app.pilot.is_open());
        assert!(!app.pilot.has_bitmap());
        assert_eq!(app.pilot.last_error(), Some(QrOpenError::NoLanAddress));
        assert_eq!(state.borrow().issue_calls, 1);
    }

    #[test]
    fn render_failure_after_arming_is_explicit_disarmed_and_cleared() {
        let (state, mut pilot) = fake_pilot();
        state
            .borrow_mut()
            .replies
            .push_back(Err(QrOpenError::RenderFailed));
        assert_eq!(pilot.begin(true, true), Err(QrOpenError::RenderFailed));
        {
            let state = state.borrow();
            assert_eq!(state.issue_calls, 1);
            assert_eq!(state.ttls, vec![QR_TTL]);
            assert_eq!(state.backgrounds, vec![[255; 3]]);
            assert!(!state.armed, "partially armed invite was disarmed");
            assert_eq!(state.disarms, 1);
            assert_eq!(
                state.ops,
                vec![
                    "install_hook",
                    "issue",
                    "issue:render-failed-after-arm",
                    "disarm"
                ]
            );
        }
        assert_eq!(pilot.phase(), QrPhase::RenderFailed);
        assert!(pilot.is_open(), "error window with explicit failure copy");
        assert!(!pilot.has_bitmap(), "no failed/partial bitmap retained");
        assert_eq!(pilot.deadline(), None);
        assert_eq!(pilot.error, Some(QrOpenError::RenderFailed));
        assert_eq!(pilot.last_error(), Some(QrOpenError::RenderFailed));
        assert_eq!(pilot.status_text(), QR_STATUS_RENDER_FAILED);

        let (mut ctx, mut target) = qr_offscreen();
        let mut app = PilotUi::new(pilot, true);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            visible_text(&ctx),
            vec![
                (Role::Label, QR_STATUS_RENDER_FAILED.to_owned()),
                (Role::Button, "关闭".to_owned()),
            ]
        );
        assert_eq!(pixel(&target, 0, 0), 0x202020);
        assert_eq!(
            pixel(&target, 170, 188),
            0xffffff,
            "empty dark code area, no bitmap"
        );
        assert_eq!(app.pilot.phase(), QrPhase::RenderFailed);
        ctx.input.keys.push(Key::Escape);
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.keys.clear();
        assert_eq!(app.pilot.phase(), QrPhase::Closed);
        assert!(!app.pilot.has_bitmap());
        assert_eq!(state.borrow().issue_calls, 1);
    }

    #[test]
    fn titlebar_dismiss_only_handles_qr_window_and_withdraws_drops_clears() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        state.borrow_mut().advance(Duration::from_secs(3));

        assert!(!pilot.dismiss(Window::MAIN));
        assert!(!pilot.dismiss(Window::named("cpui-live-receive-other")));
        assert_eq!(pilot.phase(), QrPhase::Live);
        assert!(pilot.has_bitmap());
        assert!(state.borrow().armed);
        assert_eq!(state.borrow().disarms, 0);

        assert!(pilot.dismiss(QrPilot::window()));
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.is_open());
        assert!(!pilot.has_bitmap());
        assert_eq!(pilot.deadline(), None);
        assert_eq!(pilot.status_text(), "");
        assert_eq!(pilot.error, None);
        assert!(!state.borrow().armed);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 1);

        // Repeating the close request is idempotent and does not re-generate.
        assert!(pilot.dismiss(QrPilot::window()));
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 1);
    }

    #[test]
    fn main_stop_withdraws_and_clears_any_phase_while_running_only_expires_due_code() {
        // Running and not due: unchanged.
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        state.borrow_mut().advance(Duration::from_secs(120));
        let later = state.borrow().now;
        assert_eq!(pilot.sync_core(true, later), QrSync::Unchanged);
        assert_eq!(pilot.phase(), QrPhase::Live);
        assert!(pilot.has_bitmap());
        assert!(state.borrow().armed);

        // Running and due: expire, keep warning window, drop pixels.
        state
            .borrow_mut()
            .advance(QR_TTL - Duration::from_secs(120));
        let due = state.borrow().now;
        assert_eq!(pilot.sync_core(true, due), QrSync::Expired);
        assert_eq!(pilot.phase(), QrPhase::Expired);
        assert!(pilot.is_open());
        assert!(!pilot.has_bitmap());
        assert!(!state.borrow().armed);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(pilot.deadline(), None);

        // Main no longer running: close even the expired warning window.
        assert_eq!(pilot.sync_core(false, due), QrSync::Closed);
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.is_open());
        assert!(!pilot.has_bitmap());
        assert_eq!(pilot.status_text(), "");
        assert_eq!(state.borrow().disarms, 2);
        assert_eq!(state.borrow().issue_calls, 1);
        assert_eq!(pilot.sync_core(false, due), QrSync::Unchanged);
        assert_eq!(state.borrow().disarms, 2);

        // Main stop while a fresh code is live: immediate withdrawal/drop.
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, true), Ok(()));
        let now = state.borrow().now;
        assert_eq!(pilot.sync_core(false, now), QrSync::Closed);
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.window_open);
        assert!(!pilot.has_bitmap());
        assert!(!state.borrow().armed);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 1);
        // A stopped main window never resurrects an invite on later ticks.
        state.borrow_mut().advance(QR_TTL * 2);
        // Read the fake clock into a local first: sync_core now drains the
        // backend acceptance mailbox, and the fake backend needs its RefCell
        // to be free for that take_accepted borrow.
        let later = state.borrow().now;
        assert_eq!(pilot.sync_core(false, later), QrSync::Unchanged);
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert_eq!(state.borrow().issue_calls, 1);

        // Main stop while an error window is open also closes it.
        let (state, mut pilot) = fake_pilot();
        state
            .borrow_mut()
            .replies
            .push_back(Err(QrOpenError::NoLanAddress));
        assert_eq!(pilot.begin(true, false), Err(QrOpenError::NoLanAddress));
        let now = state.borrow().now;
        assert_eq!(pilot.sync_core(false, now), QrSync::Closed);
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.is_open());
        assert!(!pilot.has_bitmap());
        assert!(!state.borrow().armed);
    }

    #[test]
    fn unavailable_native_window_withdraws_without_reissuing() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        assert!(!pilot.retire_missing_window(true));
        assert!(state.borrow().armed);
        assert!(pilot.retire_missing_window(false));
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.is_open());
        assert!(!pilot.has_bitmap());
        assert_eq!(pilot.deadline(), None);
        assert!(!state.borrow().armed);
        assert!(!pilot.retire_missing_window(false));
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 1);
    }

    #[test]
    fn public_open_enforces_explicit_ready_and_queues_cpui_window_only_after_ready_attempt() {
        struct OpenUi {
            pilot: QrPilot,
            ready: bool,
            dark: bool,
            attempts: usize,
            last: Option<Result<(), QrOpenError>>,
        }

        impl App for OpenUi {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                // Attempt exactly once per test frame.
                if self.attempts == 0 {
                    self.attempts += 1;
                    self.last = Some(self.pilot.open(ui, self.ready, self.dark));
                }
            }
        }

        let (state, pilot) = fake_pilot();
        let mut app = OpenUi {
            pilot,
            ready: false,
            dark: false,
            attempts: 0,
            last: None,
        };
        let mut target = Offscreen::new(QR_WIDTH, QR_MIN_HEIGHT, 1.0).expect("offscreen CPUI");
        let mut ctx = Context::new(Theme::light());
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.attempts, 1);
        assert_eq!(app.last, Some(Err(QrOpenError::NotReady)));
        assert_eq!(
            state.borrow().issue_calls,
            0,
            "public open(false) generated nothing"
        );
        assert_eq!(app.pilot.phase(), QrPhase::Closed);
        assert!(!app.pilot.is_open());
        assert_eq!(app.pilot.invitation, None);
        assert_eq!(state.borrow().waker_sets, 1, "open hands over its waker");

        // The explicit user click now arrives with ready == true and a dark theme.
        let issued_at = state.borrow().now;
        app.ready = true;
        app.dark = true;
        app.attempts = 0;
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.attempts, 1);
        assert_eq!(app.last, Some(Ok(())));
        assert_eq!(state.borrow().issue_calls, 1);
        assert_eq!(state.borrow().ttls, vec![QR_TTL]);
        assert_eq!(state.borrow().backgrounds, vec![[255; 3]]);
        assert_eq!(app.pilot.phase(), QrPhase::Live);
        assert!(app.pilot.is_open());
        assert!(app.pilot.has_bitmap());
        assert_eq!(app.pilot.deadline(), Some(issued_at + QR_TTL));
        assert_eq!(app.pilot.invitation, Some(InviteId(1)));
        assert_eq!(
            state.borrow().waker_sets,
            2,
            "each explicit open refreshes it"
        );
        assert_eq!(state.borrow().issued_invitations, vec![InviteId(1)]);

        // The displayed bitmap is owned by the host state, not fabricated by
        // the CPUI requested-window queue: this context is single-window Offscreen.
        assert_eq!(
            app.pilot.bitmap.as_ref().expect("synthetic bitmap").size(),
            (8, 8)
        );
    }

    #[test]
    fn debug_exposes_only_state_dimensions_and_host_wording() {
        let (_state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        let shown = format!("{pilot:?}");
        assert!(shown.contains("Live"));
        assert!(
            shown.contains("Some((8, 8))"),
            "only bitmap dimensions are logged"
        );
        assert!(shown.contains(QR_STATUS_READY));
        for forbidden in ["hfx://", "secret", "token", "http://", "https://"] {
            assert!(
                !shown.contains(forbidden),
                "Debug must not contain {forbidden}"
            );
        }
    }

    // ---------------------------------------------------------------------
    // r10: hook-acceptance signal, auto-close and stale/reopen boundaries.
    // All tags below are SHA-256 digests of synthetic byte patterns, never a
    // QR secret or a real identity.
    // ---------------------------------------------------------------------

    #[test]
    fn hook_mailbox_accepts_only_its_current_synthetic_tag_once() {
        let first = secret_tag(&[0x11; 32]);
        let other = secret_tag(&[0x22; 32]);
        assert_ne!(first, other, "different synthetic tags must not collide");

        let mailbox = HookMailbox::new();
        assert!(mailbox.take_accepted().is_empty());
        mailbox.accept(&first);
        assert!(
            mailbox.take_accepted().is_empty(),
            "nothing is armed yet, so even a well-formed tag is not attributed"
        );

        mailbox.arm(InviteId(7), first);
        mailbox.accept(&other);
        assert!(
            mailbox.take_accepted().is_empty(),
            "a report with the wrong or superseded tag must not be attributed"
        );
        mailbox.accept(&first);
        assert_eq!(
            mailbox.take_accepted(),
            vec![InviteId(7)],
            "only the matching armed tag publishes its own invitation id"
        );
        assert!(mailbox.take_accepted().is_empty(), "drained exactly once");
        mailbox.accept(&first);
        assert!(
            mailbox.take_accepted().is_empty(),
            "the tag was consumed on first use; a duplicate is ignored"
        );
    }

    #[test]
    fn hook_mailbox_forgets_queued_and_armed_reports_on_rearm_and_forget() {
        let first = secret_tag(&[0x33; 32]);
        let second = secret_tag(&[0x44; 32]);
        let mailbox = HookMailbox::new();

        // A real acceptance queued for invitation 3 but not yet consumed when
        // an explicit new invitation replaces it: re-arm drops the old id.
        mailbox.arm(InviteId(3), first);
        mailbox.accept(&first);
        mailbox.arm(InviteId(8), second);
        assert!(
            mailbox.take_accepted().is_empty(),
            "old queued report is dropped when the new invitation is armed"
        );
        mailbox.accept(&first);
        assert!(
            mailbox.take_accepted().is_empty(),
            "a late old-secret hook call cannot attach to the new invitation"
        );
        mailbox.accept(&second);
        assert_eq!(mailbox.take_accepted(), vec![InviteId(8)]);
        mailbox.accept(&second);
        assert!(mailbox.take_accepted().is_empty());

        // Manual close/expiry/error/main stop paths call disarm/forget.
        mailbox.arm(InviteId(9), first);
        mailbox.accept(&first);
        mailbox.forget();
        assert!(
            mailbox.take_accepted().is_empty(),
            "forget drops an acceptance that was never consumed"
        );
        mailbox.accept(&first);
        assert!(mailbox.take_accepted().is_empty());
    }

    #[test]
    fn accepted_report_for_current_live_invitation_auto_closes_and_withdraws_invite() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        let current = pilot.invitation.expect("live invitation id");
        assert_eq!(current, InviteId(1));
        assert_eq!(pilot.phase(), QrPhase::Live);
        assert!(pilot.is_open() && pilot.has_bitmap());
        assert!(state.borrow().armed);
        assert!(state.borrow().accepted.is_empty());

        // One synthetic delivery for the current invitation stands in for the
        // existing hook accepting a real report; no engine/queue is involved.
        state.borrow_mut().accepted.push_back(current);
        let now = state.borrow().now;
        assert_eq!(pilot.sync_core(true, now), QrSync::Accepted);
        {
            let state = state.borrow();
            assert!(!state.armed, "the existing invite was withdrawn");
            assert_eq!(state.disarms, 1);
            assert_eq!(state.issue_calls, 1, "no new code is generated");
            assert_eq!(state.ttls, vec![QR_TTL]);
            assert_eq!(state.hook_installs, 1);
            assert_eq!(
                state.ops,
                vec!["install_hook", "issue", "issue:ok", "disarm"]
            );
            assert!(state.accepted.is_empty(), "the report was drained");
        }
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.is_open());
        assert!(!pilot.has_bitmap(), "the rendered pixels were dropped");
        assert_eq!(pilot.deadline(), None);
        assert_eq!(pilot.remaining(), None);
        assert_eq!(pilot.status_text(), "");
        assert_eq!(pilot.error, None);
        assert_eq!(pilot.last_error(), None);
        assert_eq!(pilot.invitation, None);

        // A late duplicate for the retired invitation is drained and inert.
        state.borrow_mut().accepted.push_back(current);
        assert_eq!(pilot.sync_core(true, now), QrSync::Unchanged);
        assert!(state.borrow().accepted.is_empty());
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 1);
    }

    #[test]
    fn tick_auto_closes_only_after_current_acceptance_and_drains_duplicates() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        let current = pilot.invitation.expect("live invitation id");
        state.borrow_mut().advance(Duration::from_millis(1));
        assert!(
            !pilot.tick(),
            "the passage of time and a tick alone never close a live code"
        );
        assert_eq!(pilot.phase(), QrPhase::Live);
        assert!(pilot.is_open() && pilot.has_bitmap());
        assert!(state.borrow().armed);
        assert_eq!(state.borrow().disarms, 0);

        state.borrow_mut().accepted.push_back(current);
        assert!(
            pilot.tick(),
            "a real acceptance retires the live code without waiting for TTL"
        );
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.is_open());
        assert!(!pilot.has_bitmap());
        assert_eq!(pilot.deadline(), None);
        assert_eq!(pilot.status_text(), "");
        assert_eq!(pilot.invitation, None);
        assert!(state.borrow().accepted.is_empty());
        assert!(!state.borrow().armed);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 1);

        state.borrow_mut().accepted.push_back(current);
        assert!(!pilot.tick(), "closed state ignores a late duplicate");
        assert!(state.borrow().accepted.is_empty());
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert_eq!(state.borrow().disarms, 1);
    }

    #[test]
    fn expiry_alone_keeps_warning_window_and_late_reports_cannot_close_it() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        let retired = pilot.invitation.expect("live invitation id");
        state
            .borrow_mut()
            .advance(QR_TTL - Duration::from_millis(1));
        assert!(!pilot.tick());
        assert_eq!(pilot.phase(), QrPhase::Live);
        assert!(pilot.is_open() && pilot.has_bitmap());
        assert!(state.borrow().armed);
        assert_eq!(state.borrow().disarms, 0);

        state.borrow_mut().advance(Duration::from_millis(1));
        let due = state.borrow().now;
        assert_eq!(pilot.sync_core(true, due), QrSync::Expired);
        assert_eq!(pilot.phase(), QrPhase::Expired);
        assert!(pilot.is_open(), "expired warning window remains open");
        assert!(!pilot.has_bitmap());
        assert_eq!(pilot.status_text(), QR_STATUS_EXPIRED);
        assert_eq!(pilot.deadline(), None);
        assert_eq!(pilot.invitation, None);
        assert!(!state.borrow().armed);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 1);

        // Even a report carrying the retired id, delivered after expiry, must
        // not turn the warning window into an automatic close.
        state.borrow_mut().accepted.push_back(retired);
        assert_eq!(pilot.sync_core(true, due), QrSync::Unchanged);
        assert!(state.borrow().accepted.is_empty());
        assert_eq!(pilot.phase(), QrPhase::Expired);
        assert!(pilot.is_open());
        assert_eq!(pilot.status_text(), QR_STATUS_EXPIRED);
        assert_eq!(state.borrow().disarms, 1);

        state.borrow_mut().accepted.push_back(retired);
        assert!(!pilot.tick());
        assert!(state.borrow().accepted.is_empty());
        assert_eq!(pilot.phase(), QrPhase::Expired);
        assert!(pilot.is_open());
        assert_eq!(pilot.status_text(), QR_STATUS_EXPIRED);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 1);
    }

    #[test]
    fn queued_acceptance_for_still_live_invitation_wins_over_simultaneous_deadline() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        let current = pilot.invitation.expect("live invitation id");
        state.borrow_mut().advance(QR_TTL);
        state.borrow_mut().accepted.push_back(current);
        let due = state.borrow().now;
        assert_eq!(
            pilot.sync_core(true, due),
            QrSync::Accepted,
            "the backend accepted a real report for this still-live invitation"
        );
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.has_bitmap());
        assert!(!state.borrow().armed);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 1);
    }

    #[test]
    fn replacement_invitation_ignores_previous_report_until_its_own_is_accepted() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        let first = pilot.invitation.expect("first invitation id");
        assert_eq!(first, InviteId(1));
        state.borrow_mut().advance(Duration::from_secs(10));
        let second_at = state.borrow().now;
        // Old report is already queued when the user explicitly asks again.
        state.borrow_mut().accepted.push_back(first);

        assert_eq!(pilot.begin(true, true), Ok(()));
        let second = pilot.invitation.expect("second invitation id");
        assert_eq!(second, InviteId(2));
        {
            let state = state.borrow();
            assert_eq!(state.issued_invitations, vec![first, second]);
            assert_eq!(state.issue_calls, 2);
            assert_eq!(state.disarms, 1, "the replaced invite was withdrawn");
            assert!(state.armed);
            assert_eq!(
                state.accepted.len(),
                1,
                "fake still holds the old id, so QrPilot must filter it"
            );
        }
        let now = state.borrow().now;
        assert_eq!(pilot.sync_core(true, now), QrSync::Unchanged);
        assert!(state.borrow().accepted.is_empty(), "stale id drained");
        assert_eq!(pilot.phase(), QrPhase::Live);
        assert!(pilot.is_open() && pilot.has_bitmap());
        assert_eq!(pilot.status_text(), QR_STATUS_READY);
        assert_eq!(pilot.deadline(), Some(second_at + QR_TTL));
        assert_eq!(pilot.invitation, Some(second));
        assert_eq!(
            pilot.bitmap.as_ref().expect("replacement pixels").rgba()[0],
            0x51,
            "the new window still shows its own synthetic bitmap"
        );
        assert!(state.borrow().armed);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 2);

        // A late old report arriving while the replacement is still live.
        state.borrow_mut().accepted.push_back(first);
        assert_eq!(pilot.sync_core(true, now), QrSync::Unchanged);
        assert!(state.borrow().accepted.is_empty());
        assert_eq!(pilot.phase(), QrPhase::Live);
        assert!(pilot.is_open() && pilot.has_bitmap());
        assert!(state.borrow().armed);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(pilot.deadline(), Some(second_at + QR_TTL));

        // Only the replacement's own acceptance closes it.
        state.borrow_mut().accepted.push_back(second);
        assert_eq!(pilot.sync_core(true, now), QrSync::Accepted);
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.is_open() && !pilot.has_bitmap());
        assert!(!state.borrow().armed);
        assert_eq!(state.borrow().disarms, 2);
        assert_eq!(state.borrow().issue_calls, 2);
    }

    #[test]
    fn reopened_window_after_auto_close_ignores_a_late_duplicate_of_the_old_report() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        let first = pilot.invitation.expect("first invitation id");
        state.borrow_mut().accepted.push_back(first);
        let now = state.borrow().now;
        assert_eq!(pilot.sync_core(true, now), QrSync::Accepted);
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert_eq!(state.borrow().disarms, 1);

        // Duplicate/late old signal is still in the transport when the user
        // explicitly reopens the QR window in the same process.
        state.borrow_mut().accepted.push_back(first);
        state.borrow_mut().advance(Duration::from_secs(1));
        assert_eq!(pilot.begin(true, true), Ok(()));
        let second = pilot.invitation.expect("second invitation id");
        assert_eq!(second, InviteId(2));
        assert_eq!(state.borrow().issued_invitations, vec![first, second]);
        assert!(state.borrow().armed);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 2);

        let later = state.borrow().now;
        assert_eq!(pilot.sync_core(true, later), QrSync::Unchanged);
        assert!(state.borrow().accepted.is_empty());
        assert_eq!(pilot.phase(), QrPhase::Live);
        assert!(pilot.is_open() && pilot.has_bitmap());
        assert_eq!(pilot.status_text(), QR_STATUS_READY);
        assert_eq!(pilot.deadline(), Some(later + QR_TTL));
        assert!(state.borrow().armed, "reopened invite stays armed");
        assert_eq!(state.borrow().disarms, 1);

        state.borrow_mut().accepted.push_back(second);
        assert_eq!(pilot.sync_core(true, later), QrSync::Accepted);
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.is_open() && !pilot.has_bitmap());
        assert!(!state.borrow().armed);
        assert_eq!(state.borrow().disarms, 2);
        assert_eq!(state.borrow().issue_calls, 2);
    }

    #[test]
    fn reopened_window_after_manual_close_ignores_old_reports_from_before_close() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        let first = pilot.invitation.expect("first invitation id");
        state.borrow_mut().accepted.push_back(first);
        // User closes manually before the queued report is consumed.
        assert!(pilot.dismiss(QrPilot::window()));
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.has_bitmap());
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().accepted.len(), 1);

        // Background sync drains the old report without closing/toggling again.
        let now = state.borrow().now;
        assert_eq!(pilot.sync_core(true, now), QrSync::Unchanged);
        assert!(state.borrow().accepted.is_empty());
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert_eq!(state.borrow().disarms, 1);

        // Another late old report arrives, then the user reopens explicitly.
        state.borrow_mut().accepted.push_back(first);
        assert_eq!(pilot.begin(true, false), Ok(()));
        let second = pilot.invitation.expect("second invitation id");
        assert_eq!(second, InviteId(2));
        assert!(state.borrow().armed);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 2);
        assert_eq!(pilot.sync_core(true, now), QrSync::Unchanged);
        assert!(state.borrow().accepted.is_empty());
        assert_eq!(pilot.phase(), QrPhase::Live);
        assert!(pilot.is_open() && pilot.has_bitmap());
        assert!(
            state.borrow().armed,
            "old report did not close reopened window"
        );
        assert_eq!(state.borrow().disarms, 1);

        state.borrow_mut().accepted.push_back(second);
        assert_eq!(pilot.sync_core(true, now), QrSync::Accepted);
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert!(!pilot.is_open() && !pilot.has_bitmap());
        assert!(!state.borrow().armed);
        assert_eq!(state.borrow().disarms, 2);
    }

    #[test]
    fn unknown_or_unrelated_invitation_ids_never_close_or_withdraw_the_live_window() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        let current = pilot.invitation.expect("live invitation id");
        assert_eq!(current, InviteId(1));
        for unrelated in [InviteId(0), InviteId(2), InviteId(u64::MAX)] {
            state.borrow_mut().accepted.push_back(unrelated);
            let now = state.borrow().now;
            assert_eq!(pilot.sync_core(true, now), QrSync::Unchanged);
            assert!(state.borrow().accepted.is_empty());
            assert_eq!(pilot.phase(), QrPhase::Live);
            assert!(pilot.is_open() && pilot.has_bitmap());
            assert_eq!(pilot.status_text(), QR_STATUS_READY);
            assert_eq!(pilot.deadline(), Some(now + QR_TTL));
            assert_eq!(pilot.invitation, Some(current));
            assert!(state.borrow().armed);
            assert_eq!(state.borrow().disarms, 0);
            assert_eq!(state.borrow().issue_calls, 1);
        }
        // The real id for this window still works afterwards.
        state.borrow_mut().accepted.push_back(current);
        let now = state.borrow().now;
        assert_eq!(pilot.sync_core(true, now), QrSync::Accepted);
        assert_eq!(pilot.phase(), QrPhase::Closed);
        assert_eq!(state.borrow().disarms, 1);
    }

    #[test]
    fn show_retires_an_accepted_live_window_without_painting_another_frame() {
        let (state, mut pilot) = fake_pilot();
        assert_eq!(pilot.begin(true, false), Ok(()));
        let current = pilot.invitation.expect("live invitation id");
        state.borrow_mut().accepted.push_back(current);
        let (mut ctx, mut target) = qr_offscreen();
        let mut app = PilotUi::new(pilot, false);
        let _ = ctx.frame(&mut target, &mut app);

        assert_eq!(app.pilot.phase(), QrPhase::Closed);
        assert!(!app.pilot.is_open());
        assert!(!app.pilot.has_bitmap());
        assert_eq!(app.pilot.deadline(), None);
        assert_eq!(app.pilot.status_text(), "");
        assert_eq!(app.pilot.invitation, None);
        assert!(
            visible_text(&ctx).is_empty(),
            "accepted window draws neither code/status nor Close before closing"
        );
        assert!(state.borrow().accepted.is_empty());
        assert!(!state.borrow().armed);
        assert_eq!(state.borrow().disarms, 1);
        assert_eq!(state.borrow().issue_calls, 1);
    }
}
