//! Private Windows notification-area tray for the explicit CPUI pilot only.
//!
//! This is deliberately separate from the production tray module. It owns a
//! dedicated hidden window class/title and tooltip, never registers or opens
//! any Windows setting, never sends or handles WM_COPYDATA, never creates a
//! shortcut or startup entry, and never changes the baseline tray's show/hide
//! conditions. Application-facing events are TrayEvent::Show, TrayEvent::Quit
//! and TrayEvent::Ready(bool). Show/Quit are never displaced by the latest
//! coalesced readiness value, and each queued/changed event wakes the CPUI
//! Waker once outside every lock.
//!
//! Readiness is fail-closed: ready() is true only while the worker owns a live
//! window token and the native Shell_NotifyIconW(NIM_ADD) actually succeeded.
//! The host is woken with Ready(true/false) when initial native registration
//! finishes (including failure or inability to spawn), for the final outcome
//! of each TaskbarCreated rebuild, and with Ready(false) if a worker exits
//! unexpectedly. A failed add, lost icon after Explorer restart, clear request,
//! worker exit or a stale token can never justify hiding the application window.
//!
//! Shutdown is asynchronous for the UI. clear()/drop set an atomic stop flag
//! and post a private wake message while holding the same small control lock
//! that publishes/retires the raw HWND. The worker sets the handle dead under
//! that lock before DestroyWindow, so after it returns the UI can never post
//! to a destroyed or recycled handle. A short message timer wakes the worker
//! even if the posted wake were lost. Drop then joins the worker; the worker
//! never waits for the UI thread, and the Waker is called without any lock.
//! worker_finished() is a non-blocking JoinHandle::is_finished probe (true when
//! no worker was spawned); a finishing worker also wakes the host so a UI that
//! called clear() can wait for real exit before Drop. That normal finish wake
//! queues no fake Ready event.

#![cfg(windows)]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use cpui::Waker;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, EndMenu, GetCursorPos, GetMessageW, KillTimer, LoadIconW, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetTimer,
    TrackPopupMenu, TranslateMessage, UnregisterClassW, HICON, IDI_APPLICATION, MF_STRING, MSG,
    TPM_BOTTOMALIGN, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY,
    WM_LBUTTONDBLCLK, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
};

const TRAY_WINDOW_CLASS: &str = "HfxCpuiPilotTrayWindow";
const TRAY_WINDOW_TITLE: &str = "HybridFileXfer CPUI Pilot Tray";
#[cfg(feature = "formal-release")]
const TRAY_TOOLTIP: &str = "多轨快传";
#[cfg(not(feature = "formal-release"))]
const TRAY_TOOLTIP: &str = "多轨快传 · CPUI 试用";
#[cfg(feature = "formal-release")]
const MENU_SHOW: &str = "显示多轨快传";
#[cfg(not(feature = "formal-release"))]
const MENU_SHOW: &str = "显示 CPUI 试用";
#[cfg(feature = "formal-release")]
const MENU_QUIT: &str = "退出多轨快传";
#[cfg(not(feature = "formal-release"))]
const MENU_QUIT: &str = "退出 CPUI 试用";
const TASKBAR_CREATED_MESSAGE: &str = "TaskbarCreated";

const TRAY_ICON_ID: u32 = 1;
const WM_PILOT_TRAY: u32 = WM_APP + 1;
const WM_PILOT_TRAY_CLEAR: u32 = WM_APP + 2;
const TIMER_POLL_ID: usize = 0xA201;
const TIMER_POLL_INTERVAL_MS: u32 = 50;
const CMD_SHOW: usize = 0xA101;
const CMD_QUIT: usize = 0xA102;
const MAX_QUEUED_EVENTS: usize = 3;

/// Commands and readiness changes forwarded to the CPUI application.
///
/// Ready(bool) is advisory state delivery: true only for a live owned window
/// whose native add succeeded; false when initial registration failed or was
/// impossible, when a TaskbarCreated rebuild finally failed, or when a worker
/// exits unexpectedly. Show and Quit are independent commands and are never
/// displaced by readiness coalescing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TrayEvent {
    Show,
    Quit,
    Ready(bool),
}

/// Host-side handle for one private tray worker. It is intentionally not tied
/// to a production tray class, registry setting, shortcut or Send-To target.
pub(super) struct PilotTray {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl PilotTray {
    /// Start the tray worker without waiting for window creation or icon
    /// registration. The UI can continue repainting/starting the receiver; it
    /// observes readiness later through ready(). If the OS refuses to spawn the
    /// helper thread the returned handle is simply permanently not ready.
    pub(super) fn spawn(waker: Waker) -> Self {
        let shared = Arc::new(Shared::new(waker));
        let worker_shared = Arc::clone(&shared);
        match thread::Builder::new()
            .name("hfx-cpui-pilot-tray".to_string())
            .spawn(move || worker_main(worker_shared))
        {
            Ok(worker) => Self {
                shared,
                worker: Some(worker),
            },
            Err(_) => Self::unavailable(shared),
        }
    }

    /// Synthetic single path for an OS thread-spawn refusal. No worker exists,
    /// so readiness is permanently false and worker_finished() is immediately
    /// true. The initial readiness result is still queued and wakes the host.
    fn unavailable(shared: Arc<Shared>) -> Self {
        shared.fail_without_worker();
        Self {
            shared,
            worker: None,
        }
    }

    /// Non-blocking drain of one coalesced Show/Quit command. Never waits for
    /// the tray thread. After clear() this always returns None.
    pub(super) fn try_recv(&self) -> Option<TrayEvent> {
        self.shared.events.try_recv()
    }

    /// True only for a live owned window whose native NIM_ADD succeeded and
    /// which has neither been invalidated nor had clear requested. Hosts must
    /// not hide their main window on a false value.
    pub(super) fn ready(&self) -> bool {
        self.shared.ready()
    }

    /// Idempotently invalidate readiness, discard pending commands, stop the
    /// worker and ask it to remove its own icon. This call never waits for the
    /// worker. Dropping PilotTray performs clear and joins the worker.
    pub(super) fn clear(&self) {
        self.shared.request_stop();
    }

    /// Non-blocking worker completion probe for the host UI. True when no
    /// worker was ever spawned (for example OS refused the thread) or when
    /// this handle's JoinHandle reports is_finished(). The handle is not joined
    /// here; after clear() the host may wait for this to become true before
    /// dropping PilotTray. A finishing worker wakes the Waker without inventing
    /// a Ready(bool) event for a normal clear.
    pub(super) fn worker_finished(&self) -> bool {
        self.worker
            .as_ref()
            .map_or(true, |worker| worker.is_finished())
    }
}

impl Drop for PilotTray {
    fn drop(&mut self) {
        self.shared.request_stop();
        if let Some(worker) = self.worker.take() {
            // Cleanup is finite: the worker only observes its private window
            // messages/timer and never calls back into the UI synchronously.
            let _ = worker.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Pure state shared with the worker and host.
// ---------------------------------------------------------------------------

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

struct MailboxState {
    closed: bool,
    queue: VecDeque<TrayEvent>,
}

/// Bounded, coalescing mailbox. At most one pending Show and one pending Quit
/// are retained, plus one Ready slot holding only the latest bool. Readiness
/// updates replace that slot in place and never evict or overwrite Show/Quit.
/// Waker::wake is called outside the lock and only after state is queued or
/// changed; a separate finish wake also never holds the lock.
struct EventMailbox {
    waker: Waker,
    state: Mutex<MailboxState>,
}

impl EventMailbox {
    fn new(waker: Waker) -> Self {
        Self {
            waker,
            state: Mutex::new(MailboxState {
                closed: false,
                queue: VecDeque::with_capacity(MAX_QUEUED_EVENTS),
            }),
        }
    }

    fn publish(&self, event: TrayEvent) {
        let queued = {
            let mut state = lock(&self.state);
            if state.closed {
                false
            } else if let TrayEvent::Ready(latest) = event {
                // One coalescing slot for readiness: keep the newest bool in
                // its existing position. Show/Quit entries are never touched.
                if let Some(slot) = state
                    .queue
                    .iter_mut()
                    .find(|pending| matches!(pending, TrayEvent::Ready(_)))
                {
                    let replacement = TrayEvent::Ready(latest);
                    if *slot == replacement {
                        false
                    } else {
                        *slot = replacement;
                        true
                    }
                } else {
                    state.queue.push_back(TrayEvent::Ready(latest));
                    true
                }
            } else if state.queue.contains(&event) {
                // At most one pending Show and one pending Quit.
                false
            } else {
                state.queue.push_back(event);
                true
            }
        };
        if queued {
            self.waker.wake();
        }
    }

    /// Wake the host without queueing any event. Used when a worker finishes,
    /// so a UI waiting after clear() can observe worker_finished() true.
    fn wake_finished(&self) {
        self.waker.wake();
    }

    fn try_recv(&self) -> Option<TrayEvent> {
        let mut state = lock(&self.state);
        if state.closed {
            None
        } else {
            state.queue.pop_front()
        }
    }

    fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        state.queue.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowToken {
    epoch: u64,
}

struct ControlState {
    next_epoch: u64,
    alive: bool,
    hwnd: usize,
    epoch: u64,
    clear_posted: bool,
}

const ANNOUNCED_UNKNOWN: i8 = -1;
const ANNOUNCED_FALSE: i8 = 0;
const ANNOUNCED_TRUE: i8 = 1;

struct Shared {
    events: EventMailbox,
    ready: AtomicBool,
    stop: AtomicBool,
    control: Mutex<ControlState>,
    /// Last readiness outcome sent by this worker (or the failed-spawn path):
    /// -1 unknown/not yet attempted, 0 false, 1 true. Only used by FinishGuard
    /// to decide whether an unexpected exit still owes the host Ready(false).
    announced_ready: AtomicI8,
}

impl Shared {
    fn new(waker: Waker) -> Self {
        Self {
            events: EventMailbox::new(waker),
            ready: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            control: Mutex::new(ControlState {
                next_epoch: 0,
                alive: false,
                hwnd: 0,
                epoch: 0,
                clear_posted: false,
            }),
            announced_ready: AtomicI8::new(ANNOUNCED_UNKNOWN),
        }
    }

    /// Publish one readiness result and wake the application. Called only
    /// after native add/rebuild or failed startup has finalized the actual
    /// state atomics. Events::publish takes/releases its queue lock before the
    /// Waker callback; no control/TLS lock is held by callers here.
    fn publish_ready(&self, value: bool) {
        self.announced_ready.store(
            if value {
                ANNOUNCED_TRUE
            } else {
                ANNOUNCED_FALSE
            },
            Ordering::SeqCst,
        );
        self.events.publish(TrayEvent::Ready(value));
    }

    /// The OS refused to spawn the worker thread (or an inert synthetic host
    /// has no worker). No native add was possible, so report Ready(false) and
    /// keep the mailbox open for the host to drain; worker_finished() is true.
    fn fail_without_worker(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.ready.store(false, Ordering::SeqCst);
        {
            let mut control = lock(&self.control);
            control.alive = false;
            control.hwnd = 0;
            control.clear_posted = true;
        }
        self.publish_ready(false);
    }

    /// Wake the UI after a worker exits. No event is queued, so a normal clear
    /// cannot masquerade as a readiness change; unexpected exits publish their
    /// own Ready(false) separately before calling this.
    fn wake_worker_finished(&self) {
        self.events.wake_finished();
    }

    fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.stop_requested()
    }

    fn invalidate_ready(&self) {
        self.ready.store(false, Ordering::Release);
    }

    /// Publish the raw HWND only after the worker created and verified it.
    /// The epoch changes on every publication so a stale token can never
    /// validate, retire or mark ready a later window that reuses the value.
    fn publish_window(&self, hwnd: usize) -> Option<WindowToken> {
        if hwnd == 0 || self.stop_requested() {
            return None;
        }
        let mut control = lock(&self.control);
        if self.stop_requested() || control.alive {
            return None;
        }
        control.next_epoch = control.next_epoch.wrapping_add(1);
        if control.next_epoch == 0 {
            control.next_epoch = 1;
        }
        control.epoch = control.next_epoch;
        control.alive = true;
        control.hwnd = hwnd;
        control.clear_posted = false;
        self.ready.store(false, Ordering::Release);
        Some(WindowToken {
            epoch: control.epoch,
        })
    }

    /// Only a successful native add for the currently live token may make the
    /// tray ready. A failed add explicitly keeps/forces readiness false.
    fn try_mark_ready(&self, token: WindowToken, native_add_succeeded: bool) -> bool {
        if !native_add_succeeded {
            self.ready.store(false, Ordering::Release);
            return false;
        }
        let control = lock(&self.control);
        let ok = control.alive && control.epoch == token.epoch && !self.stop_requested();
        self.ready.store(ok, Ordering::Release);
        ok
    }

    /// Retire a specific window generation under the control lock. Once this
    /// returns true the UI can never post to that raw handle again, even if the
    /// OS later recycles the numeric value for an unrelated window.
    fn retire_window(&self, token: WindowToken) -> bool {
        let mut control = lock(&self.control);
        if control.alive && control.epoch == token.epoch {
            control.alive = false;
            control.hwnd = 0;
            control.clear_posted = true;
            self.ready.store(false, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// UI-thread stop request. post_wake is invoked while the control lock is
    /// held, so the worker cannot retire/destroy the HWND between observing it
    /// and PostMessageW. It is a non-blocking PostMessageW in production.
    fn request_stop_with<P>(&self, post_wake: P) -> bool
    where
        P: FnOnce(usize) -> bool,
    {
        self.stop.store(true, Ordering::SeqCst);
        self.ready.store(false, Ordering::SeqCst);
        self.events.close();
        let mut control = lock(&self.control);
        // A concurrent successful try_mark_ready may have stored true before
        // it observed stop; overwrite it after taking the same control lock.
        self.ready.store(false, Ordering::SeqCst);
        if control.alive && !control.clear_posted && control.hwnd != 0 {
            let raw = control.hwnd;
            if post_wake(raw) {
                control.clear_posted = true;
                return true;
            }
        }
        false
    }

    fn request_stop(&self) -> bool {
        self.request_stop_with(|raw| unsafe {
            PostMessageW(raw as HWND, WM_PILOT_TRAY_CLEAR, 0, 0) != 0
        })
    }

    /// Last-resort worker-exit guard (including unwinding). It forgets any raw
    /// handle before the thread disappears, making stale posting impossible.
    /// It deliberately does not close the mailbox: an initial-failure or
    /// unexpected-exit Ready(false) must remain readable after the thread ends.
    /// Only request_stop/clear closes and clears the mailbox.
    fn abandon_window(&self) {
        let mut control = lock(&self.control);
        control.alive = false;
        control.hwnd = 0;
        control.clear_posted = true;
        self.ready.store(false, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// Message translation (pure, testable without creating a window or icon).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Classified {
    Show,
    Quit,
    OpenMenu,
    ShellRestart,
    Timer,
    Stop,
    Destroy,
    Ignore,
}

fn classify_message(msg: u32, wparam: usize, lparam: isize, taskbar_message: u32) -> Classified {
    if taskbar_message != 0 && msg == taskbar_message {
        return Classified::ShellRestart;
    }
    if msg == WM_PILOT_TRAY {
        // NOTIFYICONDATAW callback: identifier is in wParam low word and the
        // notification is in lParam low word for the legacy form used here.
        return match (lparam as usize & 0xFFFF) as u32 {
            WM_LBUTTONDBLCLK => Classified::Show,
            WM_RBUTTONUP | WM_CONTEXTMENU => Classified::OpenMenu,
            _ => Classified::Ignore,
        };
    }
    if msg == WM_COMMAND {
        return match wparam & 0xFFFF {
            CMD_SHOW => Classified::Show,
            CMD_QUIT => Classified::Quit,
            _ => Classified::Ignore,
        };
    }
    if msg == WM_TIMER && wparam == TIMER_POLL_ID {
        return Classified::Timer;
    }
    if msg == WM_PILOT_TRAY_CLEAR || msg == WM_CLOSE {
        return Classified::Stop;
    }
    if msg == WM_DESTROY {
        return Classified::Destroy;
    }
    // WM_COPYDATA and everything else are intentionally not commands here.
    Classified::Ignore
}

// ---------------------------------------------------------------------------
// Native icon ownership RAII.
// ---------------------------------------------------------------------------

trait IconBackend {
    type Data;
    fn add(&mut self, data: &Self::Data) -> bool;
    fn delete(&mut self, data: &Self::Data) -> bool;
}

/// Owns exactly one registration made by this shell API instance. Drop removes
/// only this data (our private HWND + uID); it never searches for or touches
/// another process's icon. An invalidated icon is already gone with Explorer,
/// so invalidation deliberately clears the ownership flag without NIM_DELETE.
struct IconRegistration<B: IconBackend> {
    backend: B,
    data: B::Data,
    registered: bool,
}

impl<B: IconBackend> IconRegistration<B> {
    fn new(backend: B, data: B::Data) -> Self {
        Self {
            backend,
            data,
            registered: false,
        }
    }

    fn register(&mut self) -> bool {
        if self.registered {
            return true;
        }
        let added = self.backend.add(&self.data);
        self.registered = added;
        added
    }

    fn invalidate(&mut self) {
        self.registered = false;
    }

    fn remove(&mut self) -> bool {
        if !self.registered {
            return true;
        }
        let removed = self.backend.delete(&self.data);
        self.registered = false;
        removed
    }

    #[cfg(test)]
    fn is_registered(&self) -> bool {
        self.registered
    }
}

impl<B: IconBackend> Drop for IconRegistration<B> {
    fn drop(&mut self) {
        if self.registered {
            let _ = self.backend.delete(&self.data);
            self.registered = false;
        }
    }
}

struct ShellIconBackend;

impl IconBackend for ShellIconBackend {
    type Data = NOTIFYICONDATAW;

    fn add(&mut self, data: &Self::Data) -> bool {
        unsafe { Shell_NotifyIconW(NIM_ADD, data) != 0 }
    }

    fn delete(&mut self, data: &Self::Data) -> bool {
        unsafe { Shell_NotifyIconW(NIM_DELETE, data) != 0 }
    }
}

/// Apply the native initial add to the live token and update actual readiness.
/// Returns the final outcome; the caller publishes Ready(outcome) only after
/// leaving any TLS borrow/lock. Fail-closed if add fails, window is stale, or
/// stop won the race.
fn apply_initial_registration<B: IconBackend>(
    shared: &Shared,
    token: WindowToken,
    icon: &mut IconRegistration<B>,
) -> bool {
    if shared.stop_requested() {
        shared.invalidate_ready();
        return false;
    }
    if icon.register() {
        shared.try_mark_ready(token, true)
    } else {
        shared.invalidate_ready();
        false
    }
}

/// Handle a TaskbarCreated rebuild with any icon backend. The old registration
/// is invalidated without NIM_DELETE, then native add is attempted again. The
/// returned Option is the final add outcome to publish outside the caller's
/// borrow; None means a stop already owns shutdown so no new event is made.
fn apply_shell_restart_rebuild<B: IconBackend>(
    shared: &Shared,
    token: WindowToken,
    icon: &mut IconRegistration<B>,
) -> Option<bool> {
    if shared.stop_requested() {
        return None;
    }
    shared.invalidate_ready();
    icon.invalidate();
    let added = icon.register();
    Some(shared.try_mark_ready(token, added))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn build_notify_data(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = TRAY_ICON_ID;
    data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    data.uCallbackMessage = WM_PILOT_TRAY;
    data.hIcon = icon;
    let mut tip = [0u16; 128];
    for (slot, unit) in tip.iter_mut().zip(TRAY_TOOLTIP.encode_utf16()) {
        *slot = unit;
    }
    data.szTip = tip;
    data
}

// ---------------------------------------------------------------------------
// Worker window, TLS runtime and message pump. No test calls this directly.
// ---------------------------------------------------------------------------

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

struct TrayRuntime {
    shared: Arc<Shared>,
    token: WindowToken,
    icon: IconRegistration<ShellIconBackend>,
}

thread_local! {
    static TRAY_RUNTIME: RefCell<Option<Box<TrayRuntime>>> = const { RefCell::new(None) };
}

fn popup_menu(hwnd: HWND) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let show = wide(MENU_SHOW);
        let quit = wide(MENU_QUIT);
        AppendMenuW(menu, MF_STRING, CMD_SHOW, show.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_QUIT, quit.as_ptr());
        let mut point = POINT { x: 0, y: 0 };
        let _ = GetCursorPos(&mut point);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            point.x,
            point.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        let _ = DestroyMenu(menu);
    }
}

fn publish_runtime_event(event: TrayEvent) {
    // Clone the Arc and release the TLS RefCell before calling the Waker. The
    // wake callback may re-enter application code; no tray lock is held here.
    let shared = TRAY_RUNTIME.with(|slot| {
        let borrow = slot.try_borrow().ok()?;
        borrow.as_ref().map(|runtime| Arc::clone(&runtime.shared))
    });
    if let Some(shared) = shared {
        if !shared.stop_requested() {
            shared.events.publish(event);
        }
    }
}

fn refresh_after_shell_restart() {
    // Explorer disappeared: invalidate the old registration and attempt the
    // final native re-add while holding only the worker-thread TLS borrow.
    // Release that borrow before publishing/waking the application.
    let outcome = TRAY_RUNTIME
        .try_with(|slot| {
            let mut borrow = slot.try_borrow_mut().ok()?;
            let runtime = borrow.as_mut()?;
            let ready =
                apply_shell_restart_rebuild(&runtime.shared, runtime.token, &mut runtime.icon)?;
            Some((Arc::clone(&runtime.shared), ready))
        })
        .ok()
        .flatten();
    if let Some((shared, ready)) = outcome {
        // Final rebuild outcome, success or failure, is always reported. The
        // Waker runs inside EventMailbox::publish after its lock is released.
        shared.publish_ready(ready);
    }
}

fn runtime_stop_requested() -> bool {
    TRAY_RUNTIME
        .try_with(|slot| {
            let Ok(borrow) = slot.try_borrow() else {
                return false;
            };
            borrow
                .as_ref()
                .is_some_and(|runtime| runtime.shared.stop_requested())
        })
        .unwrap_or(false)
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar = TASKBAR_CREATED.load(Ordering::Acquire);
    match classify_message(msg, wparam, lparam, taskbar) {
        Classified::Show => {
            publish_runtime_event(TrayEvent::Show);
            0
        }
        Classified::Quit => {
            publish_runtime_event(TrayEvent::Quit);
            0
        }
        Classified::OpenMenu => {
            // No TLS borrow is held while TrackPopupMenu runs its nested loop.
            popup_menu(hwnd);
            0
        }
        Classified::ShellRestart => {
            refresh_after_shell_restart();
            0
        }
        Classified::Timer => {
            if runtime_stop_requested() {
                let _ = EndMenu();
                PostQuitMessage(0);
            }
            0
        }
        Classified::Stop => {
            let _ = EndMenu();
            PostQuitMessage(0);
            0
        }
        Classified::Destroy => {
            PostQuitMessage(0);
            0
        }
        Classified::Ignore => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct FinishGuard {
    shared: Arc<Shared>,
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        // Runs on normal return and unwinding. If no stop was requested and
        // the host was last told (or might have been told) ready, an exiting
        // worker owes it Ready(false). Initial add failure already announced
        // false and does not produce a duplicate. Clear closes the mailbox,
        // so a normal stop publishes nothing; the finish wake below merely
        // lets a waiting UI observe worker_finished().
        let unexpected = !self.shared.stop_requested()
            && self.shared.announced_ready.load(Ordering::SeqCst) != ANNOUNCED_FALSE;
        self.shared.abandon_window();
        if unexpected {
            self.shared.publish_ready(false);
        }
        // Waker callback with no tray mutex/TLS borrow held.
        self.shared.wake_worker_finished();
    }
}

fn worker_main(shared: Arc<Shared>) {
    let _finish = FinishGuard {
        shared: Arc::clone(&shared),
    };
    let _ = worker_run(&shared);
}

fn worker_run(shared: &Arc<Shared>) -> io::Result<()> {
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        if instance.is_null() {
            return Err(io::Error::last_os_error());
        }
        let class_name = wide(TRAY_WINDOW_CLASS);
        let window_name = wide(TRAY_WINDOW_TITLE);
        let class = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        let class_atom = RegisterClassW(&class);
        let class_registered = class_atom != 0;
        if shared.stop_requested() {
            if class_registered {
                let _ = UnregisterClassW(class_name.as_ptr(), instance);
            }
            return Ok(());
        }
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            if class_registered {
                let _ = UnregisterClassW(class_name.as_ptr(), instance);
            }
            return Err(io::Error::last_os_error());
        }

        // The raw HWND is published only after CreateWindowExW returned it and
        // it is verified alive. If stop won the race, destroy it without ever
        // exposing the handle to the UI.
        let token = if is_window_alive(hwnd) {
            shared.publish_window(hwnd as usize)
        } else {
            None
        };
        let Some(token) = token else {
            let _ = DestroyWindow(hwnd);
            if class_registered {
                let _ = UnregisterClassW(class_name.as_ptr(), instance);
            }
            return Ok(());
        };

        let taskbar_message = RegisterWindowMessageW(wide(TASKBAR_CREATED_MESSAGE).as_ptr());
        TASKBAR_CREATED.store(taskbar_message, Ordering::Release);
        let timer = SetTimer(hwnd, TIMER_POLL_ID, TIMER_POLL_INTERVAL_MS, None);

        let mut module_icon = LoadIconW(instance, 1 as *const u16);
        if module_icon.is_null() {
            module_icon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
        }
        let icon = IconRegistration::new(ShellIconBackend, build_notify_data(hwnd, module_icon));

        // The runtime owner always receives the local icon registration, even
        // when the initial add failed or stop won the race. Cleanup below takes
        // it back; the RAII owner removes exactly this registration if present.
        TRAY_RUNTIME.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(TrayRuntime {
                shared: Arc::clone(shared),
                token,
                icon,
            }));
        });
        let ready_at_launch = TRAY_RUNTIME.with(|slot| {
            let Ok(mut borrow) = slot.try_borrow_mut() else {
                return false;
            };
            let Some(runtime) = borrow.as_mut() else {
                return false;
            };
            apply_initial_registration(&runtime.shared, runtime.token, &mut runtime.icon)
        });
        // Publish only after the native add has completed and the TLS borrow
        // is gone. Success and failure both wake the host exactly as an
        // initial readiness result; a closed mailbox (clear won) drops it.
        shared.publish_ready(ready_at_launch);
        if ready_at_launch {
            let mut message: MSG = std::mem::zeroed();
            while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }

        // Retire under the control lock before DestroyWindow. From this point
        // the UI sees alive == false and will never call PostMessageW with the
        // old numeric HWND; the worker's own NIM_DELETE uses only its data.
        shared.retire_window(token);
        shared.invalidate_ready();
        let runtime = TRAY_RUNTIME.with(|slot| slot.borrow_mut().take());
        if let Some(mut runtime) = runtime {
            let _ = runtime.icon.remove();
        }
        if timer != 0 {
            let _ = KillTimer(hwnd, TIMER_POLL_ID);
        }
        let _ = DestroyWindow(hwnd);
        if class_registered {
            let _ = UnregisterClassW(class_name.as_ptr(), instance);
        }
        Ok(())
    }
}

// Small wrapper to keep the unsafe call visually distinct in the ownership
// flow above. IsWindow only queries the handle just returned by CreateWindowExW.
unsafe fn is_window_alive(hwnd: HWND) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;
    IsWindow(hwnd) != 0
}

// ---------------------------------------------------------------------------
// Tests: pure fake commands, fake Waker/mailbox, control-handshake and fake
// icon RAII. No test calls PilotTray::spawn, RegisterClassW, CreateWindowExW or
// Shell_NotifyIconW; no real tray icon or GUI is created by this module's tests.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn counter_waker() -> (Waker, Arc<AtomicUsize>) {
        let wakes = Arc::new(AtomicUsize::new(0));
        let for_waker = Arc::clone(&wakes);
        let waker = Waker::new(move || {
            for_waker.fetch_add(1, Ordering::SeqCst);
        });
        (waker, wakes)
    }

    #[derive(Clone)]
    struct FakeCounters {
        adds: Arc<AtomicUsize>,
        deletes: Arc<AtomicUsize>,
    }

    impl FakeCounters {
        fn new() -> Self {
            Self {
                adds: Arc::new(AtomicUsize::new(0)),
                deletes: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn adds(&self) -> usize {
            self.adds.load(Ordering::SeqCst)
        }

        fn deletes(&self) -> usize {
            self.deletes.load(Ordering::SeqCst)
        }
    }

    struct FakeIconBackend {
        counters: FakeCounters,
        accept_add: Arc<AtomicBool>,
    }

    impl IconBackend for FakeIconBackend {
        type Data = u32;

        fn add(&mut self, _data: &u32) -> bool {
            self.counters.adds.fetch_add(1, Ordering::SeqCst);
            self.accept_add.load(Ordering::SeqCst)
        }

        fn delete(&mut self, _data: &u32) -> bool {
            self.counters.deletes.fetch_add(1, Ordering::SeqCst);
            true
        }
    }

    #[test]
    fn fake_commands_only_emit_show_quit_and_ignore_copy_data() {
        assert_eq!(
            classify_message(
                WM_PILOT_TRAY,
                TRAY_ICON_ID as usize,
                WM_LBUTTONDBLCLK as isize,
                0
            ),
            Classified::Show
        );
        assert_eq!(
            classify_message(
                WM_PILOT_TRAY,
                TRAY_ICON_ID as usize,
                WM_RBUTTONUP as isize,
                0
            ),
            Classified::OpenMenu
        );
        assert_eq!(
            classify_message(
                WM_PILOT_TRAY,
                TRAY_ICON_ID as usize,
                WM_CONTEXTMENU as isize,
                0
            ),
            Classified::OpenMenu
        );
        assert_eq!(
            classify_message(WM_COMMAND, CMD_SHOW, 0, 0),
            Classified::Show
        );
        assert_eq!(
            classify_message(WM_COMMAND, CMD_QUIT, 0, 0),
            Classified::Quit
        );
        assert_eq!(
            classify_message(WM_COMMAND, 0xFFFF, 0, 0),
            Classified::Ignore
        );
        assert_eq!(
            classify_message(WM_PILOT_TRAY, TRAY_ICON_ID as usize, 0x1234, 0),
            Classified::Ignore
        );
        // Production Send-To uses WM_COPYDATA; this private tray never turns it
        // into a command and never queues or wakes anything for it.
        const WM_COPYDATA: u32 = 0x004A;
        assert_eq!(classify_message(WM_COPYDATA, 0, 0, 0), Classified::Ignore);
        assert_eq!(
            classify_message(0xC123, 0, 0, 0xC123),
            Classified::ShellRestart
        );
        assert_eq!(
            classify_message(WM_TIMER, TIMER_POLL_ID, 0, 0),
            Classified::Timer
        );
        assert_eq!(
            classify_message(WM_TIMER, TIMER_POLL_ID + 1, 0, 0),
            Classified::Ignore
        );
        assert_eq!(
            classify_message(WM_PILOT_TRAY_CLEAR, 0, 0, 0),
            Classified::Stop
        );
        assert_eq!(classify_message(WM_CLOSE, 0, 0, 0), Classified::Stop);
        assert_eq!(classify_message(WM_DESTROY, 0, 0, 0), Classified::Destroy);
        assert_eq!(classify_message(0x9999, 0, 0, 0), Classified::Ignore);
    }

    #[test]
    fn fake_show_and_quit_commands_are_coalesced_bounded_and_wake_outside_queue() {
        let (waker, wakes) = counter_waker();
        let shared = Shared::new(waker);
        shared.events.publish(TrayEvent::Show);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        // Duplicate Show is already pending: no second queue slot or wake.
        shared.events.publish(TrayEvent::Show);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        shared.events.publish(TrayEvent::Quit);
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        // Queue is bounded to one pending event of each kind.
        for _ in 0..16 {
            shared.events.publish(TrayEvent::Show);
            shared.events.publish(TrayEvent::Quit);
        }
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Show));
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Quit));
        assert_eq!(shared.events.try_recv(), None);
        shared.events.publish(TrayEvent::Show);
        assert_eq!(wakes.load(Ordering::SeqCst), 3);
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Show));
    }

    #[test]
    fn fake_clear_discards_pending_and_rejects_late_commands_without_waking() {
        let (waker, wakes) = counter_waker();
        let shared = Shared::new(waker);
        shared.events.publish(TrayEvent::Show);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert!(!shared.request_stop_with(|_| false));
        assert!(shared.stop_requested());
        assert!(!shared.ready());
        assert_eq!(shared.events.try_recv(), None);
        shared.events.publish(TrayEvent::Quit);
        shared.events.publish(TrayEvent::Show);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(shared.events.try_recv(), None);
    }

    #[test]
    fn ready_requires_successful_native_add_on_the_live_owned_window() {
        let (waker, _) = counter_waker();
        let shared = Shared::new(waker);
        assert!(!shared.ready());
        // Zero or unpublished handles are never ready.
        assert!(shared.publish_window(0).is_none());
        assert!(!shared.ready());
        let token = shared.publish_window(0x1000).expect("live window token");
        assert!(!shared.ready(), "window alone is not readiness");
        // Native add failed: must stay false.
        assert!(!shared.try_mark_ready(token, false));
        assert!(!shared.ready());
        // Successful native add on the live token makes it ready.
        assert!(shared.try_mark_ready(token, true));
        assert!(shared.ready());
        // Explorer restart / icon invalidation withdraws readiness immediately.
        shared.invalidate_ready();
        assert!(!shared.ready());
        assert!(shared.try_mark_ready(token, true));
        assert!(shared.ready());
        // Once retired even a stale success claim cannot restore readiness.
        assert!(shared.retire_window(token));
        assert!(!shared.ready());
        assert!(!shared.try_mark_ready(token, true));
        assert!(!shared.ready());
    }

    #[test]
    fn clear_posts_once_while_holding_control_lock_and_retired_handle_is_never_reused_for_posts() {
        let (waker, _) = counter_waker();
        let shared = Arc::new(Shared::new(waker));
        let token = shared.publish_window(0x1000).expect("token");
        assert!(shared.try_mark_ready(token, true));
        assert!(shared.ready());

        let posted = Arc::new(Mutex::new(Vec::<usize>::new()));
        let posted_for_closure = Arc::clone(&posted);
        let shared_for_closure = Arc::clone(&shared);
        let first_post = shared.request_stop_with(move |raw| {
            // The handle cannot be retired/destroyed concurrently with posting.
            assert!(shared_for_closure.control.try_lock().is_err());
            posted_for_closure.lock().unwrap().push(raw);
            true
        });
        assert!(first_post);
        assert!(!shared.ready());
        assert!(shared.stop_requested());
        assert_eq!(*posted.lock().unwrap(), vec![0x1000]);

        // Repeated clear is idempotent and does not post again.
        assert!(!shared.request_stop_with(|raw| {
            posted.lock().unwrap().push(raw);
            true
        }));
        assert!(shared.retire_window(token));
        assert!(!shared.retire_window(token));

        // Suppose Windows recycles numeric 0x1000 for another window. The tide
        // is already dead/stopped, so no stale post is made to that value.
        assert!(shared.publish_window(0x1000).is_none());
        assert!(!shared.request_stop_with(|raw| {
            posted.lock().unwrap().push(raw);
            true
        }));
        assert_eq!(*posted.lock().unwrap(), vec![0x1000]);
    }

    #[test]
    fn stale_generation_token_cannot_validate_or_retire_a_recycled_handle_value() {
        let (waker, _) = counter_waker();
        let shared = Shared::new(waker);
        let old = shared.publish_window(0x2222).expect("old token");
        assert!(shared.retire_window(old));
        // Re-publishing the same numeric value is a new generation/token.
        let new = shared.publish_window(0x2222).expect("new token");
        assert_ne!(old.epoch, new.epoch);
        assert!(!shared.try_mark_ready(old, true));
        assert!(!shared.retire_window(old));
        assert!(shared.try_mark_ready(new, true));
        assert!(shared.ready());

        let posted = Arc::new(Mutex::new(Vec::<usize>::new()));
        let posted_clone = Arc::clone(&posted);
        assert!(shared.request_stop_with(move |raw| {
            posted_clone.lock().unwrap().push(raw);
            true
        }));
        assert_eq!(*posted.lock().unwrap(), vec![0x2222]);
        assert!(shared.retire_window(new));
        assert!(!shared.ready());
    }

    #[test]
    fn fake_icon_raii_deletes_only_its_own_successful_registration_once() {
        let counters = FakeCounters::new();
        // Failed NIM_ADD: not registered, Drop must not issue NIM_DELETE.
        let mut failed = IconRegistration::new(
            FakeIconBackend {
                counters: counters.clone(),
                accept_add: Arc::new(AtomicBool::new(false)),
            },
            0xAAAA_0001,
        );
        assert!(!failed.register());
        assert!(!failed.is_registered());
        drop(failed);
        assert_eq!(counters.adds(), 1);
        assert_eq!(counters.deletes(), 0);

        // Successful add: register is idempotent; explicit remove then Drop
        // performs exactly one delete for this instance's own data.
        let mut good = IconRegistration::new(
            FakeIconBackend {
                counters: counters.clone(),
                accept_add: Arc::new(AtomicBool::new(true)),
            },
            0xAAAA_0002,
        );
        assert!(good.register());
        assert!(good.is_registered());
        assert!(good.register());
        assert_eq!(counters.adds(), 2);
        assert_eq!(counters.deletes(), 0);
        assert!(good.remove());
        assert!(!good.is_registered());
        assert!(good.remove());
        assert_eq!(counters.deletes(), 1);
        drop(good);
        assert_eq!(counters.deletes(), 1);
    }

    #[test]
    fn fake_invalidated_icon_is_readded_and_never_deleted_as_if_still_owned() {
        let counters = FakeCounters::new();
        let mut lost = IconRegistration::new(
            FakeIconBackend {
                counters: counters.clone(),
                accept_add: Arc::new(AtomicBool::new(true)),
            },
            0xBBBB_0001,
        );
        assert!(lost.register());
        lost.invalidate();
        assert!(!lost.is_registered());
        drop(lost);
        assert_eq!(counters.adds(), 1);
        assert_eq!(counters.deletes(), 0);

        let mut readded = IconRegistration::new(
            FakeIconBackend {
                counters: counters.clone(),
                accept_add: Arc::new(AtomicBool::new(true)),
            },
            0xBBBB_0002,
        );
        assert!(readded.register());
        readded.invalidate();
        assert!(!readded.is_registered());
        // TaskbarCreated: a fresh native NIM_ADD is required.
        assert!(readded.register());
        assert!(readded.is_registered());
        assert_eq!(counters.adds(), 3);
        drop(readded);
        assert_eq!(counters.deletes(), 1);
    }

    #[test]
    fn fake_unstarted_host_handle_reports_not_ready_and_no_events_without_creating_anything() {
        let (waker, wakes) = counter_waker();
        let shared = Arc::new(Shared::new(waker));
        // Already-cleared inert host with no worker/JoinHandle: no native add,
        // no event and no wake. The real OS-refused-spawn path is tested below
        // through PilotTray::unavailable, which does report Ready(false).
        shared.request_stop_with(|_| false);
        let tray = PilotTray {
            shared,
            worker: None,
        };
        assert!(tray.worker_finished());
        assert!(!tray.ready());
        assert_eq!(tray.try_recv(), None);
        tray.clear();
        assert!(!tray.ready());
        assert_eq!(tray.try_recv(), None);
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
        drop(tray);
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ready_updates_merge_latest_without_displacing_show_or_quit() {
        let (waker, wakes) = counter_waker();
        let shared = Shared::new(waker);
        shared.events.publish(TrayEvent::Show);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        shared.publish_ready(false);
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        shared.events.publish(TrayEvent::Quit);
        assert_eq!(wakes.load(Ordering::SeqCst), 3);
        // The existing Ready slot is replaced in place; Show stays ahead and
        // Quit stays queued. Same pending value does not wake again.
        shared.publish_ready(true);
        assert_eq!(wakes.load(Ordering::SeqCst), 4);
        shared.publish_ready(true);
        assert_eq!(wakes.load(Ordering::SeqCst), 4);
        shared.publish_ready(false);
        assert_eq!(wakes.load(Ordering::SeqCst), 5);
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Show));
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Ready(false)));
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Quit));
        assert_eq!(shared.events.try_recv(), None);

        // A fresh result after delivery is a fresh wake even when its value
        // equals the previously delivered value.
        shared.publish_ready(false);
        assert_eq!(wakes.load(Ordering::SeqCst), 6);
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Ready(false)));
        shared.events.publish(TrayEvent::Show);
        assert_eq!(wakes.load(Ordering::SeqCst), 7);
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Show));
        assert_eq!(shared.events.try_recv(), None);
    }

    #[test]
    fn fake_spawn_failure_reports_ready_false_once_and_is_already_finished() {
        let (waker, wakes) = counter_waker();
        let shared = Arc::new(Shared::new(waker));
        let tray = PilotTray::unavailable(Arc::clone(&shared));
        assert!(tray.worker_finished(), "no worker means finished");
        assert!(!tray.ready());
        assert_eq!(tray.try_recv(), Some(TrayEvent::Ready(false)));
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(tray.try_recv(), None);
        assert_eq!(
            shared.announced_ready.load(Ordering::SeqCst),
            ANNOUNCED_FALSE
        );
        tray.clear();
        assert_eq!(tray.try_recv(), None);
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            1,
            "clear itself does not wake"
        );
        drop(tray);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn synthetic_initial_success_wakes_ready_true_and_unexpected_exit_wakes_false() {
        let counters = FakeCounters::new();
        let accept = Arc::new(AtomicBool::new(true));
        let (waker, wakes) = counter_waker();
        let shared = Arc::new(Shared::new(waker));
        let token = shared.publish_window(0x3000).expect("live token");
        let mut icon = IconRegistration::new(
            FakeIconBackend {
                counters: counters.clone(),
                accept_add: Arc::clone(&accept),
            },
            0xCCCC_0001,
        );

        let ready = apply_initial_registration(&shared, token, &mut icon);
        assert!(ready);
        assert!(shared.ready());
        shared.publish_ready(ready);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Ready(true)));
        assert_eq!(shared.events.try_recv(), None);
        assert_eq!(
            shared.announced_ready.load(Ordering::SeqCst),
            ANNOUNCED_TRUE
        );
        assert_eq!(counters.adds(), 1);
        assert_eq!(counters.deletes(), 0);

        // Model the real worker cleanup + FinishGuard on an unexpected exit
        // that was not preceded by clear (stop remains false).
        assert!(shared.retire_window(token));
        shared.invalidate_ready();
        assert!(icon.remove());
        let finish = FinishGuard {
            shared: Arc::clone(&shared),
        };
        drop(finish);
        assert!(!shared.ready());
        assert!(!shared.stop_requested());
        assert_eq!(
            shared.announced_ready.load(Ordering::SeqCst),
            ANNOUNCED_FALSE
        );
        // One wake for Ready(false), then one finish wake with no extra event.
        assert_eq!(wakes.load(Ordering::SeqCst), 3);
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Ready(false)));
        assert_eq!(shared.events.try_recv(), None);
        assert_eq!(counters.adds(), 1);
        assert_eq!(counters.deletes(), 1);
    }

    #[test]
    fn synthetic_initial_add_failure_reports_false_once_without_delete_or_exit_duplicate() {
        let counters = FakeCounters::new();
        let accept = Arc::new(AtomicBool::new(false));
        let (waker, wakes) = counter_waker();
        let shared = Arc::new(Shared::new(waker));
        let token = shared.publish_window(0x4000).expect("live token");
        let mut icon = IconRegistration::new(
            FakeIconBackend {
                counters: counters.clone(),
                accept_add: Arc::clone(&accept),
            },
            0xCCCC_0002,
        );

        let ready = apply_initial_registration(&shared, token, &mut icon);
        assert!(!ready);
        assert!(!shared.ready());
        shared.publish_ready(ready);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Ready(false)));
        assert_eq!(shared.events.try_recv(), None);
        assert_eq!(
            shared.announced_ready.load(Ordering::SeqCst),
            ANNOUNCED_FALSE
        );

        // Initial failure cleanup: nothing registered, nothing deleted, and
        // FinishGuard does not emit a second Ready(false). Only finish wakes.
        assert!(shared.retire_window(token));
        assert!(icon.remove());
        drop(FinishGuard {
            shared: Arc::clone(&shared),
        });
        assert_eq!(shared.events.try_recv(), None);
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        assert_eq!(counters.adds(), 1);
        assert_eq!(counters.deletes(), 0);
    }

    #[test]
    fn synthetic_exit_before_initial_result_still_reports_false_and_finish_wake() {
        let (waker, wakes) = counter_waker();
        let shared = Arc::new(Shared::new(waker));
        assert_eq!(
            shared.announced_ready.load(Ordering::SeqCst),
            ANNOUNCED_UNKNOWN
        );
        // Models GetModuleHandle/CreateWindow refusal or an unwind before add.
        drop(FinishGuard {
            shared: Arc::clone(&shared),
        });
        assert!(!shared.ready());
        assert_eq!(
            shared.announced_ready.load(Ordering::SeqCst),
            ANNOUNCED_FALSE
        );
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Ready(false)));
        assert_eq!(shared.events.try_recv(), None);
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            2,
            "ready false wake + finish wake"
        );
    }

    #[test]
    fn synthetic_taskbar_rebuilds_report_final_add_outcome_and_keep_show_quit() {
        let counters = FakeCounters::new();
        let accept = Arc::new(AtomicBool::new(true));
        let (waker, wakes) = counter_waker();
        let shared = Arc::new(Shared::new(waker));
        let token = shared.publish_window(0x5000).expect("live token");
        let mut icon = IconRegistration::new(
            FakeIconBackend {
                counters: counters.clone(),
                accept_add: Arc::clone(&accept),
            },
            0xCCCC_0003,
        );
        let ready = apply_initial_registration(&shared, token, &mut icon);
        assert!(ready);
        shared.publish_ready(ready);
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Ready(true)));
        assert_eq!(wakes.load(Ordering::SeqCst), 1);

        // Explorer restarts while its final native add FAILS.
        shared.events.publish(TrayEvent::Show);
        accept.store(false, Ordering::SeqCst);
        let failed = apply_shell_restart_rebuild(&shared, token, &mut icon);
        assert_eq!(failed, Some(false));
        assert!(!shared.ready());
        shared.publish_ready(false);
        assert_eq!(wakes.load(Ordering::SeqCst), 3);
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Show));
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Ready(false)));
        assert_eq!(shared.events.try_recv(), None);

        // Next rebuild succeeds: Ready(true) again, while Quit stays intact.
        shared.events.publish(TrayEvent::Quit);
        accept.store(true, Ordering::SeqCst);
        let restored = apply_shell_restart_rebuild(&shared, token, &mut icon);
        assert_eq!(restored, Some(true));
        assert!(shared.ready());
        shared.publish_ready(true);
        assert_eq!(wakes.load(Ordering::SeqCst), 5);
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Quit));
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Ready(true)));
        assert_eq!(shared.events.try_recv(), None);

        // A later successful rebuild still emits its final result even though
        // it equals the previous outcome. Latest Ready never drops commands.
        shared.events.publish(TrayEvent::Show);
        let again = apply_shell_restart_rebuild(&shared, token, &mut icon);
        assert_eq!(again, Some(true));
        shared.publish_ready(true);
        assert_eq!(wakes.load(Ordering::SeqCst), 7);
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Show));
        assert_eq!(shared.events.try_recv(), Some(TrayEvent::Ready(true)));
        assert_eq!(shared.events.try_recv(), None);

        // Initial add + failed rebuild + successful rebuild + second rebuild.
        assert_eq!(counters.adds(), 4);
        assert_eq!(counters.deletes(), 0, "invalidated icons are not deleted");
        assert!(icon.is_registered());
        assert!(icon.remove());
        assert_eq!(counters.deletes(), 1);
    }

    #[test]
    fn fake_worker_finished_tracks_join_handle_and_finish_wakes_without_fake_ready() {
        let (waker, wakes) = counter_waker();
        let shared = Arc::new(Shared::new(waker));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::spawn(move || {
            let _finish = FinishGuard {
                shared: worker_shared,
            };
            let _ = release_rx.recv();
        });
        let tray = PilotTray {
            shared: Arc::clone(&shared),
            worker: Some(worker),
        };
        assert!(!tray.worker_finished());
        assert!(!tray.ready());
        // The synthetic worker publishes no window, so clear closes the
        // mailbox without calling PostMessageW on any real handle.
        tray.clear();
        assert!(shared.stop_requested());
        assert!(
            !tray.worker_finished(),
            "worker is still parked on the channel"
        );
        assert_eq!(tray.try_recv(), None);
        assert_eq!(wakes.load(Ordering::SeqCst), 0);

        release_tx.send(()).expect("release synthetic worker");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !tray.worker_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not finish"
            );
            thread::yield_now();
        }
        // FinishGuard woke the host but queued no fake Ready(false) for clear.
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(tray.try_recv(), None);
        assert!(!tray.ready());
        drop(tray);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }
}
