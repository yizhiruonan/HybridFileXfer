//! Pure CPUI 0.4.0 views for the two pairing child windows.
//!
//! Visual baseline: the locked tabbed Slint snapshot
//! `HybridFileXfer-Receiver/ui/app.slint`, `PairWindow` (553-653), `QrWindow`
//! (3727-3796), `NativeButton` (289-333), `SecondaryButton` (209-235) and the
//! dialog tokens of `HfxTheme` (34-142).
//!
//! These are views only. They never create, derive, verify, compare, persist or
//! log a pairing code, QR payload or credential, and they never touch the
//! engine, network, configuration, clock or a timer. Every piece of state is
//! supplied by the host each frame:
//!
//! * `PairView`: the phase, the already grouped code display text (or its
//!   placeholder), the result sentence for a finished phase, dark and accent.
//! * `QrView`: an already rendered bitmap, the one-line status text, whether
//!   the code is expired, dark and accent.
//!
//! The views never choose wording for success/cancel/failure/expired: the
//! host owns those sentences. They do not expose a PC "confirm" or "refresh"
//! action. Human confirmation happens on the phone; reconnecting or issuing a
//! new code is host business, not a button here.
//!
//! Intents:
//! * While `PairView` waits for the phone its only button is 「取消」 and it
//!   reports [`PairIntent::Cancel`]. In every finished phase the code is gone,
//!   the host's result sentence is shown, the only button is 「关闭」 and it
//!   reports [`PairIntent::Close`].
//! * `QrView`'s only button reports [`QrIntent::Close`].
//! * Escape reports the same intent as the button currently shown.
//! * A title-bar close is not a CPUI view event. The host handles its
//!   window's close request itself and must treat it like that window's
//!   cancel/close intent; this module never emits it behind the host's back.
//!
//! Host window contract (logical pixels, excluding the native title bar):
//! * `PairView`: title [`PAIR_TITLE`], client size [`PAIR_WINDOW_SIZE`]
//!   (420 x 136; the Slint width and minimum height). The same height is used
//!   while waiting and when finished, and the single button stays bottom-right.
//! * `QrView`: title [`QR_TITLE`], client size at least [`QR_WINDOW_SIZE`]
//!   (340 x 440; the Slint width and minimum height). The bitmap area takes
//!   the extra height if the host makes the window taller.
//!
//! After `show` returns an intent, the host performs it and hides/closes the
//! view; the view itself holds no business state and reports only what happens
//! in the current frame.

use std::fmt;

use cpui::accesskit::Role;
use cpui::{Align, Bitmap, Color, Font, Key, Painter, Rect, Response, Style, Theme, Ui};

/// Title of the pairing window (`PairWindow.title`).
pub const PAIR_TITLE: &str = "配对手机";
/// Title of the scan-to-connect window (`QrWindow.title`).
pub const QR_TITLE: &str = "扫码连接";

/// `PairWindow` width in logical pixels.
pub const PAIR_WIDTH: f32 = 420.0;
/// `PairWindow` height floor in logical pixels. Both the waiting and the
/// finished layouts fit in it, so the window never changes height per phase.
pub const PAIR_MIN_HEIGHT: f32 = 136.0;
/// Logical client size the host gives the pairing window.
pub const PAIR_WINDOW_SIZE: (f32, f32) = (PAIR_WIDTH, PAIR_MIN_HEIGHT);

/// `QrWindow` width in logical pixels.
pub const QR_WIDTH: f32 = 340.0;
/// `QrWindow` minimum height in logical pixels.
pub const QR_MIN_HEIGHT: f32 = 440.0;
/// Logical client size the host gives the scan-to-connect window.
pub const QR_WINDOW_SIZE: (f32, f32) = (QR_WIDTH, QR_MIN_HEIGHT);

/// Placeholder shown before the host has a grouped code to display. It is
/// literally `PairWindow.sas`'s default.
pub const PAIR_CODE_PLACEHOLDER: &str = "--- ---";
/// Fixed waiting hint from `PairWindow`.
pub const PAIR_WAITING_HINT: &str = "在手机上点「同意」";
/// Label of the only button while pairing waits for the phone.
pub const PAIR_CANCEL_LABEL: &str = "取消";
/// Label of the only button in a finished pairing phase.
pub const PAIR_CLOSE_LABEL: &str = "关闭";

/// Default status copy of `QrWindow` (`status-text`). The host may pass any
/// other sentence in [`QrView::status_text`].
pub const QR_STATUS_DEFAULT: &str = "用手机扫这个码";
/// Label of the only QR-window button.
pub const QR_CLOSE_LABEL: &str = "关闭";
/// Opacity of the bitmap while [`QrView::expired`] is true (`QrWindow.Image`).
pub const QR_EXPIRED_OPACITY: f32 = 0.15;

// Layout and color literals from the baseline components. They are deliberately
// fixed Windows dialog values rather than the generic CPUI theme grays.
const PADDING: f32 = 16.0;
const PAIR_OUTER_GAP: f32 = 10.0;
const PAIR_CODE_GAP: f32 = 6.0;
const PAIR_CODE_SIZE: f32 = 26.0;
const PAIR_CODE_LINE: f32 = 34.0;
const PAIR_CODE_SPACING: f32 = 4.0;
const PAIR_PROMPT_SIZE: f32 = 12.0;
const PAIR_PROMPT_LINE: f32 = 17.0;

const PAIR_BUTTON_WIDTH: f32 = 88.0;
const PAIR_BUTTON_HEIGHT: f32 = 26.0;
const PAIR_BUTTON_RADIUS: f32 = 5.0;
const PAIR_BUTTON_FONT: f32 = 12.0;

const QR_OUTER_GAP: f32 = 10.0;
const QR_STATUS_SIZE: f32 = 12.0;
const QR_STATUS_LINE: f32 = 17.0;
const QR_BUTTON_ROW_HEIGHT: f32 = 26.0;
const QR_BUTTON_WIDTH: f32 = 92.0;
const QR_BUTTON_HEIGHT: f32 = 32.0;
const QR_BUTTON_RADIUS: f32 = 4.0;
const QR_BUTTON_FONT: f32 = 13.0;
const QR_ROW_GAP: f32 = 8.0;

/// Baseline pairing phases plus the pilot's unverified connection result.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum PairPhase {
    /// `phase == 0`: waiting for the person to tap 「同意」 on the phone. The
    /// grouped code and the fixed hint are shown; the button is 「取消」.
    #[default]
    Waiting,
    /// `phase == 1`: the host reports pairing succeeded. Only its sentence is
    /// shown; the button is 「关闭」.
    Paired,
    /// An attributable connection is visible but no pairing receipt is exposed.
    ConnectedUnverified,
    /// `phase == 2`: the host reports pairing was cancelled. Only its sentence
    /// is shown; the button is 「关闭」.
    Cancelled,
    /// `phase == 3`: the host reports pairing failed. Only its sentence is
    /// shown; the button is 「关闭」.
    Failed,
}

impl PairPhase {
    /// Whether this phase shows the grouped code and waiting hint.
    pub const fn is_waiting(self) -> bool {
        matches!(self, PairPhase::Waiting)
    }
}

/// What a frame of [`PairView`] asks the host to do. The view only reports the
/// request; the host owns the cancellation or closing and any follow-up.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PairIntent {
    /// The person activated 「取消」 (or pressed Escape) while waiting for the
    /// phone. The host cancels its own pairing flow.
    Cancel,
    /// The person activated 「关闭」 (or pressed Escape) in a finished phase.
    /// The host hides/closes the pairing window.
    Close,
}

/// What a frame of [`QrView`] asks the host to do.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum QrIntent {
    /// The person activated 「关闭」 or pressed Escape. The host hides/closes
    /// the scan window. Whether that invalidates anything is host business.
    Close,
}

/// Host-owned state for the pairing window.
///
/// `code_text` is display data only: the host has already grouped the six
/// digits (for example as "000 000") or supplies
/// [`PAIR_CODE_PLACEHOLDER`]. The view draws the string verbatim while
/// [`PairPhase::Waiting`], and never inspects, transforms, stores elsewhere
/// or logs it. The redacted [`fmt::Debug`] keeps it out of logs too.
///
/// `status_text` is the one-line finished sentence from the host and is drawn
/// verbatim in the non-waiting phases (and ignored while waiting, exactly as
/// `PairWindow` binds it only in the `phase != 0` branch).
#[derive(Clone, PartialEq)]
pub struct PairView {
    /// Host phase; chooses between code+hint and the result sentence.
    pub phase: PairPhase,
    /// Already formatted code display text, or the placeholder. Opaque to
    /// this view.
    pub code_text: String,
    /// Finished-state sentence supplied by the host. Unused while waiting.
    pub status_text: String,
    /// Host HfxTheme dark flag.
    pub dark: bool,
    /// Host accent color. Only the keyboard focus ring uses it; the neutral
    /// dialog chrome never paints an accent fill or default-button ring.
    pub accent: Color,
}

impl fmt::Debug for PairView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairView")
            .field("phase", &self.phase)
            .field("code_text", &"<redacted>")
            .field("status_text", &self.status_text)
            .field("dark", &self.dark)
            .field("accent", &self.accent)
            .finish()
    }
}

impl PairView {
    /// Logical client size to give this window: [`PAIR_WINDOW_SIZE`].
    pub const WINDOW_SIZE: (f32, f32) = PAIR_WINDOW_SIZE;

    /// A waiting view with the placeholder in a fresh host dark/accent state.
    pub fn waiting(dark: bool, accent: Color) -> Self {
        Self {
            phase: PairPhase::Waiting,
            code_text: PAIR_CODE_PLACEHOLDER.to_owned(),
            status_text: String::new(),
            dark,
            accent,
        }
    }

    /// Logical client size to give this window: [`PAIR_WINDOW_SIZE`].
    pub const fn window_size() -> (f32, f32) {
        Self::WINDOW_SIZE
    }

    /// Label of the single button visible in the current phase.
    pub const fn button_label(&self) -> &'static str {
        if self.phase.is_waiting() {
            PAIR_CANCEL_LABEL
        } else {
            PAIR_CLOSE_LABEL
        }
    }

    /// Intent a click on that single button reports.
    pub const fn button_intent(&self) -> PairIntent {
        if self.phase.is_waiting() {
            PairIntent::Cancel
        } else {
            PairIntent::Close
        }
    }

    /// Draws one frame of `PairWindow` and returns the intent completed in this
    /// frame, if any.
    ///
    /// There is no PC confirm button, no refresh button and no hidden action:
    /// the only button is 「取消」 while waiting and 「关闭」 afterwards. A
    /// pointer press alone reports nothing; the click completes on release over
    /// the button. Tab focus, Enter/Space on the focused button and Escape are
    /// handled by CPUI; Escape reports the same intent as the shown button.
    pub fn show(&self, ui: &mut Ui<'_>) -> Option<PairIntent> {
        let dark = self.dark;
        let background = dialog_background(dark);
        let text = dialog_text(dark);
        let waiting = self.phase.is_waiting();
        let label = self.button_label();
        let intent = self.button_intent();
        let theme = focus_theme(dark, self.accent);

        ui.set_title(PAIR_TITLE);

        let mut chosen = None;
        ui.with_theme(theme, |ui| {
            // PairWindow root: VerticalLayout padding 16, spacing 10, dlg-bg.
            ui.container(
                Style::column()
                    .fill()
                    .p(PADDING)
                    .gap(PAIR_OUTER_GAP)
                    .bg(background),
            )
            .children(|ui| {
                if waiting {
                    // phase == 0: code (26px regular, 4px tracking, centred)
                    // over the fixed 12px hint, 6px apart.
                    ui.container(Style::column().w_fill().gap(PAIR_CODE_GAP))
                        .children(|ui| {
                            ui.text(self.code_text.as_str())
                                .text_size(PAIR_CODE_SIZE)
                                .line_height(PAIR_CODE_LINE)
                                .font_normal()
                                .letter_spacing(PAIR_CODE_SPACING)
                                .text_color(text)
                                .text_align(Align::Center)
                                .truncate()
                                .w_fill();
                            ui.text(PAIR_WAITING_HINT)
                                .text_size(PAIR_PROMPT_SIZE)
                                .line_height(PAIR_PROMPT_LINE)
                                .font_normal()
                                .text_color(text)
                                .text_align(Align::Center)
                                .truncate()
                                .w_fill();
                        });
                } else {
                    // phase != 0: one result line in body color, never green
                    // or red; success or failure is carried by the words.
                    ui.text(self.status_text.as_str())
                        .text_size(PAIR_PROMPT_SIZE)
                        .line_height(PAIR_PROMPT_LINE)
                        .font_normal()
                        .text_color(text)
                        .text_align(Align::Center)
                        .truncate()
                        .w_fill();
                }

                // Rectangle { vertical-stretch: 1; } pins the button row to
                // the bottom padding in both phases.
                ui.spacer();

                // HorizontalLayout { height: 26px; spacing: 8px; } with a
                // leading stretch: one 88x26 NativeButton, right aligned.
                ui.container(Style::row().w_fill().h(PAIR_BUTTON_HEIGHT).gap(QR_ROW_GAP))
                    .children(|ui| {
                        ui.spacer();
                        let button = dialog_button(ui, label, ButtonKind::Native, dark);
                        if button_activated(ui, &button) {
                            chosen = Some(intent);
                        }
                    });
            });

            if ui.key_pressed(Key::Escape) {
                chosen = Some(intent);
            }
        });
        chosen
    }
}

/// Host-owned state for the scan-to-connect window.
///
/// The view never renders a QR code. `bitmap` is the host's already rendered
/// bitmap (with its quiet zone and background baked in, as Slint's
/// `qr::render_on` did). It is shown contained, centered, over
/// [`qr_code_background`]. When `expired` is true only the bitmap is faded to
/// [`QR_EXPIRED_OPACITY`]; the background, status sentence and button stay at
/// full strength, exactly as `QrWindow` dims `Image.opacity` alone.
#[derive(Clone)]
pub struct QrView {
    /// Host-rendered bitmap to display, or `None` when the host has none to
    /// show (for example no usable address yet); the area then shows only
    /// its background.
    pub bitmap: Option<Bitmap>,
    /// One-line status text drawn verbatim under the bitmap, e.g.
    /// [`QR_STATUS_DEFAULT`] or the host's own expired sentence.
    pub status_text: String,
    /// Host HfxTheme dark flag. It selects the dark dialog palette and makes
    /// the code area white so a scan still reads ([`qr_code_background`]).
    pub dark: bool,
    /// Whether the host considers the current code expired. Only dims the
    /// bitmap; the host supplies the matching status text.
    pub expired: bool,
    /// Host accent color. Only a keyboard focus ring uses it.
    pub accent: Color,
}

impl fmt::Debug for QrView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QrView")
            .field("bitmap", &self.bitmap.as_ref().map(Bitmap::size))
            .field("status_text", &self.status_text)
            .field("dark", &self.dark)
            .field("expired", &self.expired)
            .field("accent", &self.accent)
            .finish()
    }
}

impl QrView {
    /// Logical client size to give this window: [`QR_WINDOW_SIZE`].
    pub const WINDOW_SIZE: (f32, f32) = QR_WINDOW_SIZE;

    /// A fresh view using the baseline default status sentence.
    pub fn new(bitmap: Option<Bitmap>, expired: bool, dark: bool, accent: Color) -> Self {
        Self {
            bitmap,
            status_text: QR_STATUS_DEFAULT.to_owned(),
            dark,
            expired,
            accent,
        }
    }

    /// Logical client size to give this window: [`QR_WINDOW_SIZE`].
    pub const fn window_size() -> (f32, f32) {
        Self::WINDOW_SIZE
    }

    /// Draws one frame of `QrWindow` and returns the intent completed in this
    /// frame, if any.
    ///
    /// No refresh button exists: an expired code can only be closed here, and
    /// issuing a new one is the host's decision. A pointer press alone reports
    /// nothing; the click completes on release over the button. Tab focus,
    /// Enter/Space and Escape are handled by CPUI; Escape reports
    /// [`QrIntent::Close`].
    pub fn show(&self, ui: &mut Ui<'_>) -> Option<QrIntent> {
        let dark = self.dark;
        let background = dialog_background(dark);
        let code_background = qr_code_background(dark);
        let text = dialog_text(dark);
        let theme = focus_theme(dark, self.accent);
        let (window_width, window_height) = ui.window_size();

        ui.set_title(QR_TITLE);

        let mut chosen = None;
        ui.with_theme(theme, |ui| {
            // QrWindow root: VerticalLayout padding 16, spacing 10, dlg-bg.
            ui.container(
                Style::column()
                    .fill()
                    .p(PADDING)
                    .gap(QR_OUTER_GAP)
                    .bg(background),
            )
            .children(|ui| {
                // Rectangle { horizontal-stretch: 1; vertical-stretch: 1; }
                // takes the height left by the status line and button row,
                // and paints code-bg behind the whole bitmap area.
                ui.container(
                    Style::column()
                        .fill()
                        .bg(code_background)
                        .items_center()
                        .justify_center(),
                )
                .children(|ui| {
                    let Some(bitmap) = self.bitmap.as_ref() else {
                        return;
                    };
                    // The area CPUI gives this stretch container: the window
                    // minus its padding, both outer gaps, the fixed 17px
                    // status line box and the 26px button row. Image-fit
                    // contain: largest bitmap aspect that fits, centered.
                    let area_width = (window_width - 2.0 * PADDING).max(0.0);
                    let reserved_height =
                        2.0 * PADDING + 2.0 * QR_OUTER_GAP + QR_STATUS_LINE + QR_BUTTON_ROW_HEIGHT;
                    let area_height = (window_height - reserved_height).max(0.0);
                    let (width, height) = contain_size(bitmap.size(), area_width, area_height);
                    if width <= 0.0 || height <= 0.0 {
                        return;
                    }
                    if self.expired {
                        // QrWindow dims only Image.opacity. The wrapper is
                        // exactly the bitmap box so the code-bg behind it is
                        // not faded.
                        ui.container(Style::stack().opacity(QR_EXPIRED_OPACITY))
                            .children(|ui| {
                                ui.image(bitmap).size(width, height);
                            });
                    } else {
                        ui.image(bitmap).size(width, height);
                    }
                });

                // One status line, 12px regular dlg-text, centered, elided.
                ui.text(self.status_text.as_str())
                    .text_size(QR_STATUS_SIZE)
                    .line_height(QR_STATUS_LINE)
                    .font_normal()
                    .text_color(text)
                    .text_align(Align::Center)
                    .truncate()
                    .w_fill();

                // Slint's HorizontalLayout is 26px high while SecondaryButton
                // keeps its own 92x32 box, top aligned at the row start: the
                // button's bottom sits 10px above the window edge. CPUI's row
                // keeps that same 26px allocation and the child overflows its
                // bottom by 6px instead, so the area above is identical.
                ui.container(
                    Style::row()
                        .w_fill()
                        .h(QR_BUTTON_ROW_HEIGHT)
                        .items_start()
                        .gap(QR_ROW_GAP),
                )
                .children(|ui| {
                    ui.spacer();
                    let button = dialog_button(ui, QR_CLOSE_LABEL, ButtonKind::Secondary, dark);
                    if button_activated(ui, &button) {
                        chosen = Some(QrIntent::Close);
                    }
                    ui.spacer();
                });
            });

            if ui.key_pressed(Key::Escape) {
                chosen = Some(QrIntent::Close);
            }
        });
        chosen
    }
}

/// Background of the `QrWindow` body: `HfxTheme.dlg-bg` (#F0F0F0 light,
/// #202020 dark).
pub const fn dialog_background(dark: bool) -> Color {
    if dark {
        Color::hex(0x202020)
    } else {
        Color::hex(0xf0f0f0)
    }
}

/// Body text of both dialogs: `HfxTheme.dlg-text` (#000000 light, #FFFFFF dark).
pub const fn dialog_text(dark: bool) -> Color {
    if dark {
        Color::hex(0xffffff)
    } else {
        Color::hex(0x000000)
    }
}

/// Background behind the QR bitmap: `QrWindow.code-bg`, white in the dark
/// theme so the code stays scannable, otherwise the light dialog background.
/// The host can use the same value when it pre-renders the bitmap.
pub const fn qr_code_background(dark: bool) -> Color {
    if dark {
        Color::hex(0xffffff)
    } else {
        Color::hex(0xf0f0f0)
    }
}

/// The two neutral Windows dialog button looks drawn by [`dialog_button`].
#[derive(Clone, Copy)]
enum ButtonKind {
    /// `NativeButton` used by `PairWindow`: 88x26, radius 5, 12px regular.
    Native,
    /// `SecondaryButton` used by `QrWindow`: 92x32, radius 4, 13px regular.
    Secondary,
}

/// Literal chrome of one button from the baseline Slint components.
#[derive(Clone, Copy)]
struct ButtonPalette {
    width: f32,
    height: f32,
    radius: f32,
    font_size: f32,
    /// Top of CPUI's font line box that visually centers the two-glyph label:
    /// ink rows 7..17 in the 26px box and 10..21 in the 32px box.
    text_top: f32,
    border: Color,
    fill: Color,
    hover_fill: Color,
    text: Color,
}

impl ButtonKind {
    /// Exact `HfxTheme` literals of the chosen button in the host dark flag.
    fn palette(self, dark: bool) -> ButtonPalette {
        let (width, height, radius, font_size, text_top) = match self {
            ButtonKind::Native => (
                PAIR_BUTTON_WIDTH,
                PAIR_BUTTON_HEIGHT,
                PAIR_BUTTON_RADIUS,
                PAIR_BUTTON_FONT,
                5.0,
            ),
            ButtonKind::Secondary => (
                QR_BUTTON_WIDTH,
                QR_BUTTON_HEIGHT,
                QR_BUTTON_RADIUS,
                QR_BUTTON_FONT,
                8.0,
            ),
        };
        let (border, fill, hover_fill, text) = match (self, dark) {
            // NativeButton: dlg-btn-border / dlg-btn-fill / dlg-btn-fill-hover /
            // dlg-text. It is never default-button, so its border stays neutral.
            (ButtonKind::Native, false) => (0xd0d0d0, 0xfdfdfd, 0xf5f5f5, 0x000000),
            (ButtonKind::Native, true) => (0x3a3a3a, 0x2b2b2b, 0x323232, 0xffffff),
            // SecondaryButton: border-strong-3 / surface / hover-surface / text-dim.
            (ButtonKind::Secondary, false) => (0xe4e4e4, 0xfbfbfb, 0xeeeeee, 0x1a1a1a),
            (ButtonKind::Secondary, true) => (0x3a3a3a, 0x2b2b2b, 0x2e2e2e, 0xffffff),
        };
        ButtonPalette {
            width,
            height,
            radius,
            font_size,
            text_top,
            border: Color::hex(border),
            fill: Color::hex(fill),
            hover_fill: Color::hex(hover_fill),
            text: Color::hex(text),
        }
    }
}

/// Draws one neutral dialog button as a CPUI canvas and returns its interaction
/// response. The canvas is a real button for assistive technology (`Role::Button`,
/// labelled with its visible text), takes pointer presses and Tab focus, and
/// claims Enter/Space while focused.
///
/// Chrome follows the Slint components exactly: a one-pixel `border` at the
/// outer radius with the fill inset by one pixel at radius minus one; the fill
/// swaps to `hover_fill` under the pointer and otherwise keeps the same look
/// while held. Nothing uses the accent: accent reaches only the CPUI focus
/// ring supplied by [`focus_theme`].
fn dialog_button(ui: &mut Ui<'_>, label: &'static str, kind: ButtonKind, dark: bool) -> Response {
    let palette = kind.palette(dark);
    let width = palette.width;
    let height = palette.height;
    ui.canvas(width, height)
        .keys(&[Key::Enter, Key::Space])
        .rounded(palette.radius)
        .aria_role(Role::Button)
        .aria_label(label)
        .paint(move |pen: &mut Painter<'_>| {
            let fill = if pen.response().hovered() {
                palette.hover_fill
            } else {
                palette.fill
            };
            pen.rounded(
                Rect::new(0.0, 0.0, width, height),
                palette.radius,
                palette.border,
            );
            pen.rounded(
                Rect::new(1.0, 1.0, width - 2.0, height - 2.0),
                (palette.radius - 1.0).max(0.0),
                fill,
            );
            let font = Font::ui(palette.font_size);
            let text_width = pen.measure(font, label);
            pen.text(
                font,
                ((width - text_width) / 2.0, palette.text_top),
                label,
                palette.text,
            );
        })
}

/// A completed button activation: a pointer click or Enter/Space while the
/// button has keyboard focus. A pointer press alone is not an activation.
fn button_activated(ui: &Ui<'_>, response: &Response) -> bool {
    response.clicked()
        || ui.key_pressed_on(response, Key::Enter)
        || ui.key_pressed_on(response, Key::Space)
}

/// The only CPUI theming either view needs: light/dark base plus the host
/// accent, from which `with_accent` derives `ring` (the keyboard focus ring
/// painted around a focused canvas). Motion is off so the ring appears at once.
fn focus_theme(dark: bool, accent: Color) -> Theme {
    let base = if dark { Theme::dark() } else { Theme::light() };
    let mut theme = base.with_accent(accent);
    theme.motion = 0.0;
    theme
}

/// Largest `(width, height)` with the bitmap's aspect ratio that fits inside
/// `area_width` x `area_height`; scales up as well as down, like Slint's
/// `image-fit: contain`.
fn contain_size(bitmap: (u32, u32), area_width: f32, area_height: f32) -> (f32, f32) {
    let (bitmap_width, bitmap_height) = (bitmap.0 as f32, bitmap.1 as f32);
    if bitmap_width <= 0.0
        || bitmap_height <= 0.0
        || !area_width.is_finite()
        || !area_height.is_finite()
        || area_width <= 0.0
        || area_height <= 0.0
    {
        return (0.0, 0.0);
    }
    let scale = (area_width / bitmap_width).min(area_height / bitmap_height);
    (bitmap_width * scale, bitmap_height * scale)
}
#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, Offscreen, Theme};

    // Every code string in this module is a fixed synthetic placeholder. No test
    // obtains, generates or prints a live pairing code, QR payload or credential,
    // and the offscreen bitmaps below are solid colors or toy bars, not QR codes.
    const SYNTHETIC_CODE_DISPLAY: &str = "000 000";
    const SYNTHETIC_SUCCESS: &str = "宿主的成功句子（测试占位）";
    const SYNTHETIC_CANCELLED: &str = "宿主的取消句子（测试占位）";
    const SYNTHETIC_FAILED: &str = "宿主的失败句子（测试占位）";
    const SYNTHETIC_IGNORED: &str = "等待时不显示的宿主文字（测试占位）";
    const SYNTHETIC_EXPIRED: &str = "宿主的过期提示（测试占位）";
    const SYNTHETIC_NO_CODE: &str = "宿主的无码提示（测试占位）";

    const PAIR_BUTTON_CENTER: (f32, f32) = (360.0, 107.0);
    const QR_BUTTON_CENTER: (f32, f32) = (170.0, 414.0);

    fn accent() -> Color {
        Color::hex(0x8b5cf6)
    }

    fn pair_view(phase: PairPhase, dark: bool) -> PairView {
        PairView {
            phase,
            code_text: SYNTHETIC_CODE_DISPLAY.to_owned(),
            status_text: match phase {
                PairPhase::Paired => SYNTHETIC_SUCCESS.to_owned(),
                PairPhase::ConnectedUnverified => "设备已连接，请在手机确认配对结果".to_owned(),
                PairPhase::Cancelled => SYNTHETIC_CANCELLED.to_owned(),
                PairPhase::Failed => SYNTHETIC_FAILED.to_owned(),
                PairPhase::Waiting => SYNTHETIC_IGNORED.to_owned(),
            },
            dark,
            accent: accent(),
        }
    }

    fn toy_bitmap() -> Bitmap {
        // An 8x8 opaque red square, deliberately not a QR pattern.
        Bitmap::from_rgba(8, 8, [255_u8, 0, 0, 255].repeat(64)).expect("8x8 RGBA bitmap")
    }

    fn qr_view(dark: bool, expired: bool, bitmap: Option<Bitmap>) -> QrView {
        QrView {
            bitmap,
            status_text: if expired {
                SYNTHETIC_EXPIRED.to_owned()
            } else {
                QR_STATUS_DEFAULT.to_owned()
            },
            dark,
            expired,
            accent: accent(),
        }
    }

    struct PairHarness {
        view: PairView,
        out: Option<PairIntent>,
    }

    impl App for PairHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(intent) = self.view.show(ui) {
                self.out = Some(intent);
            }
        }
    }

    struct QrHarness {
        view: QrView,
        out: Option<QrIntent>,
    }

    impl App for QrHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(intent) = self.view.show(ui) {
                self.out = Some(intent);
            }
        }
    }

    fn pair_setup(view: PairView) -> (Context, Offscreen, PairHarness) {
        let target = Offscreen::new(PAIR_WIDTH, PAIR_MIN_HEIGHT, 1.0)
            .expect("CPUI Offscreen needs a usable system font");
        let ctx = Context::new(Theme::light());
        (ctx, target, PairHarness { view, out: None })
    }

    fn qr_setup(view: QrView) -> (Context, Offscreen, QrHarness) {
        let target = Offscreen::new(QR_WIDTH, QR_MIN_HEIGHT, 1.0)
            .expect("CPUI Offscreen needs a usable system font");
        let ctx = Context::new(Theme::light());
        (ctx, target, QrHarness { view, out: None })
    }

    fn reset_input(ctx: &mut Context) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        ctx.input.secondary = false;
        ctx.input.keys.clear();
    }

    type Bounds = (f32, f32, f32, f32);

    fn bounds_of(node: &cpui::accesskit::Node) -> Bounds {
        let b = node.bounds().expect("accessible node bounds");
        (b.x0 as f32, b.y0 as f32, b.x1 as f32, b.y1 as f32)
    }

    /// Visible accessibility text: Label nodes contribute their value, Button
    /// nodes their label. The Window root itself is not visible copy.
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

    fn label_nodes(ctx: &Context) -> Vec<(String, Bounds)> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .filter(|(_, node)| node.role() == Role::Label)
            .map(|(_, node)| {
                (
                    node.value().expect("label text").to_owned(),
                    bounds_of(node),
                )
            })
            .collect()
    }

    fn button_nodes(ctx: &Context) -> Vec<(String, Bounds)> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .filter(|(_, node)| node.role() == Role::Button)
            .map(|(_, node)| {
                (
                    node.label().expect("button name").to_owned(),
                    bounds_of(node),
                )
            })
            .collect()
    }

    fn pixel(target: &Offscreen, x: usize, y: usize) -> u32 {
        let snapshot = target.snapshot();
        snapshot.pixels[y * snapshot.width as usize + x] & 0x00ff_ffff
    }

    fn channels(color: u32) -> (u32, u32, u32) {
        ((color >> 16) & 0xff, (color >> 8) & 0xff, color & 0xff)
    }

    fn pair_hover(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut PairHarness,
        at: (f32, f32),
    ) {
        reset_input(ctx);
        let _ = ctx.frame(target, app);
        ctx.input.pointer = Some(at);
        let _ = ctx.frame(target, app);
    }

    fn qr_hover(ctx: &mut Context, target: &mut Offscreen, app: &mut QrHarness, at: (f32, f32)) {
        reset_input(ctx);
        let _ = ctx.frame(target, app);
        ctx.input.pointer = Some(at);
        let _ = ctx.frame(target, app);
    }

    fn pair_click(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut PairHarness,
        at: (f32, f32),
    ) -> Option<PairIntent> {
        reset_input(ctx);
        let _ = ctx.frame(target, app);
        app.out = None;
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(target, app);
        assert_eq!(app.out, None, "a press alone must not report an intent");
        ctx.input.released = true;
        ctx.input.down = false;
        let _ = ctx.frame(target, app);
        let out = app.out.take();
        reset_input(ctx);
        let _ = ctx.frame(target, app);
        out
    }

    fn qr_click(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut QrHarness,
        at: (f32, f32),
    ) -> Option<QrIntent> {
        reset_input(ctx);
        let _ = ctx.frame(target, app);
        app.out = None;
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(target, app);
        assert_eq!(app.out, None, "a press alone must not report an intent");
        ctx.input.released = true;
        ctx.input.down = false;
        let _ = ctx.frame(target, app);
        let out = app.out.take();
        reset_input(ctx);
        let _ = ctx.frame(target, app);
        out
    }

    fn pair_key(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut PairHarness,
        key: Key,
    ) -> Option<PairIntent> {
        app.out = None;
        ctx.input.keys.push(key);
        let _ = ctx.frame(target, app);
        let out = app.out.take();
        ctx.input.keys.clear();
        let _ = ctx.frame(target, app);
        out
    }

    fn qr_key(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut QrHarness,
        key: Key,
    ) -> Option<QrIntent> {
        app.out = None;
        ctx.input.keys.push(key);
        let _ = ctx.frame(target, app);
        let out = app.out.take();
        ctx.input.keys.clear();
        let _ = ctx.frame(target, app);
        out
    }

    fn pair_tab_focus(ctx: &mut Context, target: &mut Offscreen, app: &mut PairHarness) {
        reset_input(ctx);
        let _ = ctx.frame(target, app);
        ctx.input.keys.push(Key::Tab);
        let _ = ctx.frame(target, app);
        ctx.input.keys.clear();
        // motion is disabled for the ring; settle the focus rebuild as well.
        for _ in 0..3 {
            let _ = ctx.frame(target, app);
        }
    }

    fn qr_tab_focus(ctx: &mut Context, target: &mut Offscreen, app: &mut QrHarness) {
        reset_input(ctx);
        let _ = ctx.frame(target, app);
        ctx.input.keys.push(Key::Tab);
        let _ = ctx.frame(target, app);
        ctx.input.keys.clear();
        for _ in 0..3 {
            let _ = ctx.frame(target, app);
        }
    }

    #[test]
    fn window_sizes_titles_copy_and_literals_come_from_the_baseline() {
        assert_eq!(PAIR_WINDOW_SIZE, (420.0, 136.0));
        assert_eq!(PairView::WINDOW_SIZE, PAIR_WINDOW_SIZE);
        assert_eq!(PairView::window_size(), PAIR_WINDOW_SIZE);
        assert_eq!(PAIR_TITLE, "配对手机");
        assert_eq!(PAIR_CODE_PLACEHOLDER, "--- ---");
        assert_eq!(PAIR_WAITING_HINT, "在手机上点「同意」");
        assert_eq!(PAIR_CANCEL_LABEL, "取消");
        assert_eq!(PAIR_CLOSE_LABEL, "关闭");

        assert_eq!(QR_WINDOW_SIZE, (340.0, 440.0));
        assert_eq!(QrView::WINDOW_SIZE, QR_WINDOW_SIZE);
        assert_eq!(QrView::window_size(), QR_WINDOW_SIZE);
        assert_eq!(QR_TITLE, "扫码连接");
        assert_eq!(QR_STATUS_DEFAULT, "用手机扫这个码");
        assert_eq!(QR_CLOSE_LABEL, "关闭");
        assert_eq!(QR_EXPIRED_OPACITY, 0.15);

        assert_eq!(dialog_background(false), Color::hex(0xf0f0f0));
        assert_eq!(dialog_background(true), Color::hex(0x202020));
        assert_eq!(dialog_text(false), Color::hex(0x000000));
        assert_eq!(dialog_text(true), Color::hex(0xffffff));
        assert_eq!(qr_code_background(false), Color::hex(0xf0f0f0));
        assert_eq!(qr_code_background(true), Color::hex(0xffffff));

        let fresh = PairView::waiting(false, accent());
        assert_eq!(fresh.phase, PairPhase::Waiting);
        assert_eq!(fresh.code_text, PAIR_CODE_PLACEHOLDER);
        assert_eq!(fresh.status_text, "");
        assert_eq!(fresh.button_label(), "取消");
        assert_eq!(fresh.button_intent(), PairIntent::Cancel);

        let qr = QrView::new(None, false, false, accent());
        assert_eq!(qr.status_text, QR_STATUS_DEFAULT);
        assert!(!qr.expired);
        assert!(qr.bitmap.is_none());
    }

    #[test]
    fn pair_phase_classification_matches_the_four_slint_phases() {
        assert_eq!(PairPhase::default(), PairPhase::Waiting);
        assert!(PairPhase::Waiting.is_waiting());
        for (phase, label, intent) in [
            (PairPhase::Waiting, "取消", PairIntent::Cancel),
            (PairPhase::Paired, "关闭", PairIntent::Close),
            (PairPhase::Cancelled, "关闭", PairIntent::Close),
            (PairPhase::Failed, "关闭", PairIntent::Close),
        ] {
            let view = pair_view(phase, false);
            assert_eq!(view.button_label(), label, "{phase:?}");
            assert_eq!(view.button_intent(), intent, "{phase:?}");
        }
    }

    #[test]
    fn pair_waiting_shows_only_code_hint_and_cancel_with_exact_capture_geometry() {
        for dark in [false, true] {
            let (mut ctx, mut target, mut app) = pair_setup(pair_view(PairPhase::Waiting, dark));
            let first = ctx.frame(&mut target, &mut app);
            assert_eq!(first.title.as_deref(), Some(PAIR_TITLE));
            assert_eq!(app.out, None, "opening the window reports nothing");
            let snapshot = target.snapshot();
            assert_eq!((snapshot.width, snapshot.height), (420, 136));

            // Exact visible copy: grouped code display string, fixed hint, one button.
            let got = visible_text(&ctx);
            assert_eq!(
                got,
                vec![
                    (Role::Label, SYNTHETIC_CODE_DISPLAY.to_owned()),
                    (Role::Label, PAIR_WAITING_HINT.to_owned()),
                    (Role::Button, PAIR_CANCEL_LABEL.to_owned()),
                ],
                "dark={dark}"
            );
            let labels = label_nodes(&ctx);
            assert_eq!(labels[0].1, (16.0, 16.0, 404.0, 50.0), "code line box");
            assert_eq!(labels[1].1, (16.0, 56.0, 404.0, 73.0), "hint line box");
            assert_eq!(
                button_nodes(&ctx),
                vec![("取消".to_owned(), (316.0, 94.0, 404.0, 120.0))],
                "single 88x26 button bottom-right"
            );

            // Host status text is bound only in the finished branch: not visible
            // and not even in the accessibility tree while waiting.
            for (_, text) in &got {
                assert_ne!(text, SYNTHETIC_IGNORED);
            }
            for forbidden in ["确认", "确定", "刷新", "重新生成", "重试"] {
                assert!(
                    got.iter().all(|(_, text)| !text.contains(forbidden)),
                    "waiting pair view must not offer {forbidden}"
                );
            }

            let bg = if dark { 0x202020 } else { 0xf0f0f0 };
            let border = if dark { 0x3a3a3a } else { 0xd0d0d0 };
            let fill = if dark { 0x2b2b2b } else { 0xfdfdfd };
            assert_eq!(pixel(&target, 0, 0), bg, "no painted outer border");
            assert_eq!(pixel(&target, 212, 10), bg);
            assert_eq!(pixel(&target, 212, 130), bg);
            assert_eq!(pixel(&target, 315, 107), bg, "just left of the button");
            assert_eq!(pixel(&target, 316, 107), border, "left border");
            assert_eq!(pixel(&target, 403, 107), border, "right border");
            assert_eq!(pixel(&target, 404, 107), bg, "right padding");
            assert_eq!(pixel(&target, 360, 94), border, "top border");
            assert_eq!(pixel(&target, 360, 119), border, "bottom border");
            assert_eq!(pixel(&target, 360, 120), bg, "bottom padding");
            assert_eq!(pixel(&target, 317, 100), fill, "interior fill");
            assert_eq!(pixel(&target, 350, 100), fill, "interior fill");
            assert_eq!(
                pixel(&target, 360, 118),
                fill,
                "interior above bottom border"
            );

            // The code is drawn (dark ink on the dialog background somewhere in
            // its line box) and carries the dialog text color, not accent.
            let ink = if dark { 0xffffff } else { 0x000000 };
            let mut saw_ink = false;
            for y in 16..50 {
                for x in 16..404 {
                    if pixel(&target, x, y) == ink {
                        saw_ink = true;
                    }
                }
            }
            assert!(
                saw_ink,
                "grouped code display text is painted (dark={dark})"
            );
            reset_input(&mut ctx);
        }
    }

    #[test]
    fn pair_placeholder_is_drawn_verbatim_when_host_has_no_grouped_code_yet() {
        let mut view = PairView::waiting(false, accent());
        view.status_text = SYNTHETIC_IGNORED.to_owned();
        let (mut ctx, mut target, mut app) = pair_setup(view);
        let first = ctx.frame(&mut target, &mut app);
        assert_eq!(first.title.as_deref(), Some(PAIR_TITLE));
        assert_eq!(
            visible_text(&ctx),
            vec![
                (Role::Label, "--- ---".to_owned()),
                (Role::Label, PAIR_WAITING_HINT.to_owned()),
                (Role::Button, "取消".to_owned()),
            ]
        );
        assert_eq!(label_nodes(&ctx)[0].1, (16.0, 16.0, 404.0, 50.0));
        reset_input(&mut ctx);
    }

    #[test]
    fn every_finished_pair_phase_shows_only_the_host_sentence_and_close() {
        for dark in [false, true] {
            for (phase, status) in [
                (PairPhase::Paired, SYNTHETIC_SUCCESS),
                (PairPhase::Cancelled, SYNTHETIC_CANCELLED),
                (PairPhase::Failed, SYNTHETIC_FAILED),
            ] {
                let (mut ctx, mut target, mut app) = pair_setup(pair_view(phase, dark));
                let first = ctx.frame(&mut target, &mut app);
                assert_eq!(first.title.as_deref(), Some(PAIR_TITLE), "{phase:?}");
                assert_eq!(app.out, None, "{phase:?} opening reports nothing");
                let snapshot = target.snapshot();
                assert_eq!(
                    (snapshot.width, snapshot.height),
                    (420, 136),
                    "{phase:?} keeps the waiting height"
                );

                let got = visible_text(&ctx);
                assert_eq!(
                    got,
                    vec![
                        (Role::Label, status.to_owned()),
                        (Role::Button, PAIR_CLOSE_LABEL.to_owned()),
                    ],
                    "{phase:?} dark={dark}"
                );
                // The code placeholder/display and waiting hint are gone.
                for (_, text) in &got {
                    assert_ne!(text, SYNTHETIC_CODE_DISPLAY);
                    assert_ne!(text, PAIR_WAITING_HINT);
                    assert_ne!(text, PAIR_CANCEL_LABEL);
                    assert_ne!(text, SYNTHETIC_IGNORED);
                    // The host's result sentence may legitimately mention
                    // cancelling; only the view must not add its own actions.
                    for forbidden in ["确认", "确定", "刷新", "重新生成", "重试"] {
                        assert!(
                            !text.contains(forbidden),
                            "{phase:?} must not offer {forbidden}"
                        );
                    }
                }
                // One result line in the body color, never green/red success or
                // failure colors; the button stays at the same bottom-right box.
                assert_eq!(
                    label_nodes(&ctx),
                    vec![(status.to_owned(), (16.0, 16.0, 404.0, 33.0))],
                    "{phase:?}"
                );
                assert_eq!(
                    button_nodes(&ctx),
                    vec![("关闭".to_owned(), (316.0, 94.0, 404.0, 120.0))],
                    "{phase:?}"
                );

                let bg = if dark { 0x202020 } else { 0xf0f0f0 };
                let border = if dark { 0x3a3a3a } else { 0xd0d0d0 };
                let fill = if dark { 0x2b2b2b } else { 0xfdfdfd };
                let text_color = if dark { 0xffffff } else { 0x000000 };
                assert_eq!(pixel(&target, 0, 0), bg);
                assert_eq!(pixel(&target, 212, 80), bg, "code area is empty now");
                assert_eq!(pixel(&target, 360, 94), border);
                assert_eq!(pixel(&target, 360, 119), border);
                assert_eq!(pixel(&target, 340, 105), fill);
                // The result sentence is painted in dlg-text, not a success or
                // danger semantic color.
                let mut saw_text = false;
                for y in 16..33 {
                    for x in 16..404 {
                        if pixel(&target, x, y) == text_color {
                            saw_text = true;
                        }
                    }
                }
                assert!(saw_text, "{phase:?} paints its sentence in body color");
                reset_input(&mut ctx);
            }
        }
    }

    #[test]
    fn pair_buttons_keep_native_fill_hover_and_pressed_colors_in_both_themes() {
        for dark in [false, true] {
            let (rest, hover, border, bg) = if dark {
                (0x2b2b2b, 0x323232, 0x3a3a3a, 0x202020)
            } else {
                (0xfdfdfd, 0xf5f5f5, 0xd0d0d0, 0xf0f0f0)
            };
            let (mut ctx, mut target, mut app) = pair_setup(pair_view(PairPhase::Waiting, dark));
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(pixel(&target, 360, 100), rest);
            pair_hover(&mut ctx, &mut target, &mut app, PAIR_BUTTON_CENTER);
            assert_eq!(pixel(&target, 350, 100), hover, "hover fill dark={dark}");
            assert_eq!(pixel(&target, 360, 94), border, "hover keeps border");
            assert_eq!(pixel(&target, 360, 119), border);
            // Holding the press keeps the hover look, as NativeButton only
            // switches on has-hover; still no intent until release.
            app.out = None;
            ctx.input.pressed = true;
            ctx.input.down = true;
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(app.out, None);
            assert_eq!(pixel(&target, 350, 100), hover, "press stays hover fill");
            ctx.input.released = true;
            ctx.input.down = false;
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(app.out, Some(PairIntent::Cancel));
            // Pointer has left the button on the settled frame: back to rest.
            reset_input(&mut ctx);
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(pixel(&target, 350, 100), rest);
            assert_eq!(pixel(&target, 400, 100), rest);
            assert_eq!(pixel(&target, 310, 130), bg);
        }
    }

    #[test]
    fn pair_clicks_report_cancel_only_while_waiting_and_close_in_every_finished_phase() {
        for (phase, expected) in [
            (PairPhase::Waiting, PairIntent::Cancel),
            (PairPhase::Paired, PairIntent::Close),
            (PairPhase::Cancelled, PairIntent::Close),
            (PairPhase::Failed, PairIntent::Close),
        ] {
            let (mut ctx, mut target, mut app) = pair_setup(pair_view(phase, false));
            let first = ctx.frame(&mut target, &mut app);
            assert_eq!(first.title.as_deref(), Some(PAIR_TITLE));
            assert_eq!(app.out, None);
            // Real pointer click on the one button: press alone (checked in the
            // helper) reports nothing, release completes the matching intent.
            assert_eq!(
                pair_click(&mut ctx, &mut target, &mut app, PAIR_BUTTON_CENTER),
                Some(expected),
                "{phase:?}"
            );
            // A further settled frame without input does not repeat the intent.
            assert_eq!(app.out, None, "{phase:?} must not repeat on settle");

            // Right click is not an activation.
            reset_input(&mut ctx);
            app.out = None;
            ctx.input.pointer = Some(PAIR_BUTTON_CENTER);
            ctx.input.secondary = true;
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(app.out, None, "{phase:?} right click");
            reset_input(&mut ctx);
            let _ = ctx.frame(&mut target, &mut app);

            // A press that starts on the button but releases far outside it is
            // not a click either.
            app.out = None;
            ctx.input.pointer = Some(PAIR_BUTTON_CENTER);
            ctx.input.pressed = true;
            ctx.input.down = true;
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(app.out, None);
            ctx.input.pointer = Some((120.0, 50.0));
            ctx.input.released = true;
            ctx.input.down = false;
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(app.out, None, "{phase:?} released elsewhere");
            reset_input(&mut ctx);
            let _ = ctx.frame(&mut target, &mut app);

            // Clicking the code or the empty dialog body never reports anything.
            for nowhere in [
                (170.0, 40.0),
                (100.0, 110.0),
                (315.0, 107.0),
                (405.0, 107.0),
            ] {
                assert_eq!(
                    pair_click(&mut ctx, &mut target, &mut app, nowhere),
                    None,
                    "{phase:?} click at {nowhere:?}"
                );
            }
            reset_input(&mut ctx);
        }
    }

    #[test]
    fn pair_escape_matches_the_shown_button_and_keyboard_activation_is_accented() {
        let red_accent = Color::hex(0xff0000);
        // Waiting: Escape is Cancel, never a confirmation of anything.
        let (mut ctx, mut target, mut app) = pair_setup(pair_view(PairPhase::Waiting, false));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            pair_key(&mut ctx, &mut target, &mut app, Key::Escape),
            Some(PairIntent::Cancel)
        );
        assert_eq!(app.out, None, "Escape does not repeat after its frame");
        reset_input(&mut ctx);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.out, None, "settling without Escape reports nothing");

        // Finished phases: Escape is Close.
        for phase in [PairPhase::Paired, PairPhase::Cancelled, PairPhase::Failed] {
            let (mut ctx, mut target, mut app) = pair_setup(pair_view(phase, false));
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(
                pair_key(&mut ctx, &mut target, &mut app, Key::Escape),
                Some(PairIntent::Close),
                "{phase:?}"
            );
            reset_input(&mut ctx);
        }

        // Tab focuses the only button. The focus ring comes from the host accent
        // and the neutral button fill stays neutral.
        let mut view = pair_view(PairPhase::Waiting, false);
        view.accent = red_accent;
        let (mut ctx, mut target, mut app) = pair_setup(view);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            pixel(&target, 313, 107),
            0xf0f0f0,
            "no ring before keyboard focus"
        );
        pair_tab_focus(&mut ctx, &mut target, &mut app);
        let ring = pixel(&target, 313, 107);
        let (r, g, b) = channels(ring);
        assert!(
            r > g + 20 && r > b + 20,
            "focus ring should use red host accent, got #{ring:06x}"
        );
        let (r2, g2, b2) = channels(pixel(&target, 360, 92));
        assert!(
            r2 > g2 + 20 && r2 > b2 + 20,
            "top focus ring should use host accent"
        );
        assert_eq!(
            pixel(&target, 360, 100),
            0xfdfdfd,
            "accent never fills the button"
        );
        assert_eq!(
            pixel(&target, 360, 94),
            0xd0d0d0,
            "focus keeps the neutral border"
        );

        // A different host accent changes the ring color.
        let mut other = pair_view(PairPhase::Waiting, false);
        other.accent = Color::hex(0x0000ff);
        let (mut ctx2, mut target2, mut app2) = pair_setup(other);
        let _ = ctx2.frame(&mut target2, &mut app2);
        pair_tab_focus(&mut ctx2, &mut target2, &mut app2);
        let blue_ring = pixel(&target2, 313, 107);
        let (br, bg, bb) = channels(blue_ring);
        assert!(
            bb > br + 20 && bb > bg + 20,
            "focus ring should follow the host accent, got #{blue_ring:06x}"
        );
        assert_ne!(blue_ring, ring);

        // Enter on the focused button reports exactly one Cancel, like a click.
        assert_eq!(
            pair_key(&mut ctx, &mut target, &mut app, Key::Enter),
            Some(PairIntent::Cancel)
        );
        // Pointer hover/click alone never shows the keyboard ring.
        let (mut ctx3, mut target3, mut app3) = pair_setup({
            let mut v = pair_view(PairPhase::Waiting, false);
            v.accent = red_accent;
            v
        });
        pair_hover(&mut ctx3, &mut target3, &mut app3, PAIR_BUTTON_CENTER);
        assert_eq!(
            pixel(&target3, 313, 107),
            0xf0f0f0,
            "hover alone draws no accent ring"
        );
        assert_eq!(
            pixel(&target3, 350, 100),
            0xf5f5f5,
            "hover fill is still neutral"
        );

        // A focused finished-phase button: Space reports Close.
        let (mut ctx4, mut target4, mut app4) = pair_setup(pair_view(PairPhase::Failed, true));
        let _ = ctx4.frame(&mut target4, &mut app4);
        pair_tab_focus(&mut ctx4, &mut target4, &mut app4);
        let dark_ring = pixel(&target4, 313, 107);
        let (dr, dg, db) = channels(dark_ring);
        assert!(
            dr > dg + 10 && db > dg + 10,
            "dark ring uses the purple host accent over the dark dialog, got #{dark_ring:06x}"
        );
        assert_eq!(
            pixel(&target4, 360, 100),
            0x2b2b2b,
            "dark button stays neutral"
        );
        assert_eq!(
            pair_key(&mut ctx4, &mut target4, &mut app4, Key::Space),
            Some(PairIntent::Close)
        );
    }

    #[test]
    fn contain_size_fits_either_aspect_and_scales_both_ways() {
        assert_eq!(contain_size((8, 8), 308.0, 345.0), (308.0, 308.0));
        assert_eq!(contain_size((400, 200), 308.0, 345.0), (308.0, 154.0));
        assert_eq!(contain_size((100, 200), 308.0, 345.0), (172.5, 345.0));
        assert_eq!(contain_size((0, 8), 308.0, 345.0), (0.0, 0.0));
        assert_eq!(contain_size((8, 8), 0.0, 345.0), (0.0, 0.0));
        assert_eq!(contain_size((8, 8), f32::NAN, 345.0), (0.0, 0.0));
    }

    #[test]
    fn qr_fresh_light_shows_centered_contained_host_bitmap_status_and_close() {
        let (mut ctx, mut target, mut app) = qr_setup(qr_view(false, false, Some(toy_bitmap())));
        let first = ctx.frame(&mut target, &mut app);
        assert_eq!(first.title.as_deref(), Some(QR_TITLE));
        assert_eq!(app.out, None, "opening the scan window reports nothing");
        let snapshot = target.snapshot();
        assert_eq!((snapshot.width, snapshot.height), (340, 440));

        assert_eq!(
            visible_text(&ctx),
            vec![
                (Role::Label, QR_STATUS_DEFAULT.to_owned()),
                (Role::Button, QR_CLOSE_LABEL.to_owned()),
            ]
        );
        assert_eq!(
            label_nodes(&ctx),
            vec![(QR_STATUS_DEFAULT.to_owned(), (16.0, 371.0, 324.0, 388.0))]
        );
        assert_eq!(
            button_nodes(&ctx),
            vec![("关闭".to_owned(), (124.0, 398.0, 216.0, 430.0))]
        );
        for forbidden in ["确认", "确定", "刷新", "重新生成", "重试", "取消"] {
            assert!(visible_text(&ctx)
                .iter()
                .all(|(_, text)| !text.contains(forbidden)));
        }

        // Light dialog: body and light code-bg are both #F0F0F0. The host's
        // square bitmap is scaled up to 308x308 and centered in the 308x345
        // image area (x16..324, y16..361): blank bars above and below it.
        for (x, y, want) in [
            (0, 0, 0xf0f0f0),
            (5, 5, 0xf0f0f0),
            (170, 16, 0xf0f0f0),
            (170, 20, 0xf0f0f0),
            (170, 30, 0xf0f0f0),
            (170, 34, 0xf0f0f0),
            (170, 35, 0xff0000),
            (170, 100, 0xff0000),
            (170, 188, 0xff0000),
            (170, 341, 0xff0000),
            (170, 342, 0xff0000),
            (170, 343, 0xf0f0f0),
            (170, 350, 0xf0f0f0),
            (170, 360, 0xf0f0f0),
            (170, 369, 0xf0f0f0),
            (20, 430, 0xf0f0f0),
            (170, 439, 0xf0f0f0),
        ] {
            assert_eq!(pixel(&target, x, y), want, "light fresh pixel ({x},{y})");
        }
        // SecondaryButton chrome in light: 92x32 at (124,398), #E4E4E4 border,
        // #FBFBFB fill, #1A1A1A regular 13px label.
        for (x, y, want) in [
            (123, 410, 0xf0f0f0),
            (124, 410, 0xe4e4e4),
            (125, 410, 0xfbfbfb),
            (130, 398, 0xe4e4e4),
            (130, 399, 0xfbfbfb),
            (130, 410, 0xfbfbfb),
            (140, 400, 0xfbfbfb),
            (170, 429, 0xe4e4e4),
            (170, 430, 0xf0f0f0),
            (215, 420, 0xe4e4e4),
            (216, 410, 0xf0f0f0),
        ] {
            assert_eq!(
                pixel(&target, x, y),
                want,
                "light QR button pixel ({x},{y})"
            );
        }
        // The status sentence is painted in body color #000000.
        assert!(
            (371..388).any(|y| (16..324).any(|x| pixel(&target, x, y) == 0x000000)),
            "status text is painted in dlg-text"
        );
        reset_input(&mut ctx);
    }

    #[test]
    fn qr_dark_fresh_keeps_the_code_area_white_and_uses_dark_dialog_chrome() {
        let (mut ctx, mut target, mut app) = qr_setup(qr_view(true, false, Some(toy_bitmap())));
        let first = ctx.frame(&mut target, &mut app);
        assert_eq!(first.title.as_deref(), Some(QR_TITLE));
        assert_eq!(app.out, None);
        assert_eq!(
            visible_text(&ctx),
            vec![
                (Role::Label, QR_STATUS_DEFAULT.to_owned()),
                (Role::Button, QR_CLOSE_LABEL.to_owned()),
            ]
        );
        assert_eq!(
            button_nodes(&ctx),
            vec![("关闭".to_owned(), (124.0, 398.0, 216.0, 430.0))]
        );

        // Dark dialog #202020; the whole code area x16..324, y16..361 is white
        // behind the bitmap, not only the centered red square.
        for (x, y, want) in [
            (0, 0, 0x202020),
            (5, 5, 0x202020),
            (15, 20, 0x202020),
            (16, 16, 0xffffff),
            (20, 20, 0xffffff),
            (170, 16, 0xffffff),
            (170, 20, 0xffffff),
            (170, 30, 0xffffff),
            (170, 33, 0xffffff),
            (170, 34, 0xffffff),
            (170, 35, 0xff0000),
            (170, 100, 0xff0000),
            (170, 188, 0xff0000),
            (170, 341, 0xff0000),
            (170, 342, 0xff0000),
            (170, 343, 0xffffff),
            (170, 350, 0xffffff),
            (170, 360, 0xffffff),
            (170, 361, 0x202020),
            (170, 362, 0x202020),
            (170, 369, 0x202020),
            (20, 430, 0x202020),
        ] {
            assert_eq!(pixel(&target, x, y), want, "dark fresh pixel ({x},{y})");
        }
        // Dark SecondaryButton: #3A3A3A border, #2B2B2B fill, white label.
        for (x, y, want) in [
            (123, 410, 0x202020),
            (124, 410, 0x3a3a3a),
            (125, 410, 0x2b2b2b),
            (130, 398, 0x3a3a3a),
            (130, 399, 0x2b2b2b),
            (140, 400, 0x2b2b2b),
            (170, 429, 0x3a3a3a),
            (170, 430, 0x202020),
            (215, 420, 0x3a3a3a),
            (216, 410, 0x202020),
        ] {
            assert_eq!(pixel(&target, x, y), want, "dark QR button pixel ({x},{y})");
        }
        assert!(
            (371..388).any(|y| (16..324).any(|x| pixel(&target, x, y) == 0xffffff)),
            "dark status text is white"
        );
        reset_input(&mut ctx);
    }

    #[test]
    fn qr_expired_dims_only_the_bitmap_in_both_themes() {
        for dark in [false, true] {
            let (mut fresh_ctx, mut fresh_target, mut fresh_app) =
                qr_setup(qr_view(dark, false, Some(toy_bitmap())));
            let _ = fresh_ctx.frame(&mut fresh_target, &mut fresh_app);
            // Make the expired view carry the same bitmap but expired status.
            let mut expired_view = qr_view(dark, true, Some(toy_bitmap()));
            expired_view.status_text = SYNTHETIC_EXPIRED.to_owned();
            let (mut ctx, mut target, mut app) = qr_setup(expired_view);
            let first = ctx.frame(&mut target, &mut app);
            assert_eq!(first.title.as_deref(), Some(QR_TITLE));
            assert_eq!(app.out, None);

            // The host's expired sentence is shown verbatim; no new wording and
            // no refresh/regenerate button is invented by the view.
            assert_eq!(
                visible_text(&ctx),
                vec![
                    (Role::Label, SYNTHETIC_EXPIRED.to_owned()),
                    (Role::Button, QR_CLOSE_LABEL.to_owned()),
                ],
                "dark={dark}"
            );
            assert_eq!(
                button_nodes(&ctx),
                vec![("关闭".to_owned(), (124.0, 398.0, 216.0, 430.0))]
            );

            // Only the bitmap fades to 15% over the still-opaque code-bg.
            let faded = if dark { 0xffd9d9 } else { 0xf2cccc };
            let bar = if dark { 0xffffff } else { 0xf0f0f0 };
            assert_eq!(pixel(&fresh_target, 170, 188), 0xff0000);
            for (x, y, want) in [
                (170, 188, faded),
                (170, 35, faded),
                (170, 342, faded),
                (20, 20, bar),
                (170, 20, bar),
                (170, 350, bar),
                (170, 360, bar),
            ] {
                assert_eq!(
                    pixel(&target, x, y),
                    want,
                    "expired dark={dark} pixel ({x},{y})"
                );
            }
            // Background, status, and button are not faded: identical pixels to
            // the fresh frame except inside the bitmap itself.
            for (x, y) in [
                (0, 0),
                (170, 20),
                (170, 360),
                (124, 410),
                (130, 398),
                (140, 400),
                (170, 429),
                (170, 430),
                (215, 420),
            ] {
                assert_eq!(
                    pixel(&target, x, y),
                    pixel(&fresh_target, x, y),
                    "expired dark={dark} must not dim chrome at ({x},{y})"
                );
            }
            let text_color = if dark { 0xffffff } else { 0x000000 };
            assert!(
                (371..388).any(|y| (16..324).any(|x| pixel(&target, x, y) == text_color)),
                "expired status sentence is still painted at full strength"
            );

            // Expired still offers exactly the Close intent, by click or Escape.
            assert_eq!(
                qr_click(&mut ctx, &mut target, &mut app, QR_BUTTON_CENTER),
                Some(QrIntent::Close)
            );
            reset_input(&mut ctx);
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(
                qr_key(&mut ctx, &mut target, &mut app, Key::Escape),
                Some(QrIntent::Close)
            );
            reset_input(&mut ctx);
        }
    }

    #[test]
    fn qr_without_a_bitmap_shows_the_host_status_and_still_only_closes() {
        for dark in [false, true] {
            for expired in [false, true] {
                let view = QrView {
                    bitmap: None,
                    status_text: SYNTHETIC_NO_CODE.to_owned(),
                    dark,
                    expired,
                    accent: accent(),
                };
                let (mut ctx, mut target, mut app) = qr_setup(view);
                let first = ctx.frame(&mut target, &mut app);
                assert_eq!(first.title.as_deref(), Some(QR_TITLE));
                assert_eq!(app.out, None);
                assert_eq!(
                    visible_text(&ctx),
                    vec![
                        (Role::Label, SYNTHETIC_NO_CODE.to_owned()),
                        (Role::Button, QR_CLOSE_LABEL.to_owned()),
                    ],
                    "dark={dark} expired={expired}"
                );
                let bg = if dark { 0x202020 } else { 0xf0f0f0 };
                let code_bg = if dark { 0xffffff } else { 0xf0f0f0 };
                let border = if dark { 0x3a3a3a } else { 0xe4e4e4 };
                let fill = if dark { 0x2b2b2b } else { 0xfbfbfb };
                assert_eq!(pixel(&target, 5, 5), bg);
                assert_eq!(
                    pixel(&target, 170, 20),
                    code_bg,
                    "empty bitmap area keeps code-bg"
                );
                assert_eq!(
                    pixel(&target, 170, 188),
                    code_bg,
                    "no QR is ever generated by the view"
                );
                assert_eq!(pixel(&target, 170, 350), code_bg);
                assert_eq!(pixel(&target, 170, 361), bg);
                assert_eq!(pixel(&target, 130, 398), border);
                assert_eq!(pixel(&target, 140, 400), fill);
                assert_eq!(
                    qr_click(&mut ctx, &mut target, &mut app, QR_BUTTON_CENTER),
                    Some(QrIntent::Close)
                );
                reset_input(&mut ctx);
            }
        }
    }

    #[test]
    fn qr_buttons_keep_secondary_colors_on_hover_and_press_and_report_only_close() {
        for dark in [false, true] {
            let (rest, hover, border, text_rgb, bg) = if dark {
                (0x2b2b2b, 0x2e2e2e, 0x3a3a3a, 0xffffff, 0x202020)
            } else {
                (0xfbfbfb, 0xeeeeee, 0xe4e4e4, 0x1a1a1a, 0xf0f0f0)
            };
            let (mut ctx, mut target, mut app) = qr_setup(qr_view(dark, false, Some(toy_bitmap())));
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(pixel(&target, 140, 400), rest);
            qr_hover(&mut ctx, &mut target, &mut app, QR_BUTTON_CENTER);
            assert_eq!(pixel(&target, 140, 400), hover, "hover fill dark={dark}");
            assert_eq!(
                pixel(&target, 132, 402),
                hover,
                "hover fill away from label"
            );
            assert_eq!(pixel(&target, 130, 398), border);
            assert_eq!(pixel(&target, 170, 429), border);
            app.out = None;
            ctx.input.pressed = true;
            ctx.input.down = true;
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(app.out, None, "press alone reports nothing");
            assert_eq!(
                pixel(&target, 132, 402),
                hover,
                "held press keeps the hover fill"
            );
            ctx.input.released = true;
            ctx.input.down = false;
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(app.out, Some(QrIntent::Close));
            reset_input(&mut ctx);
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(
                pixel(&target, 132, 402),
                rest,
                "restored rest fill dark={dark}"
            );
            // The label is painted in the baseline text color at some pixel.
            let mut saw_label = false;
            for y in 404..424 {
                for x in 140..200 {
                    if pixel(&target, x, y) == text_rgb {
                        saw_label = true;
                    }
                }
            }
            assert!(
                saw_label,
                "button label is painted in its dark={dark} text color"
            );
            assert_eq!(pixel(&target, 10, 10), bg);
        }
    }

    #[test]
    fn qr_clicks_outside_or_on_the_bitmap_are_inert_and_drag_off_does_not_close() {
        let (mut ctx, mut target, mut app) = qr_setup(qr_view(false, false, Some(toy_bitmap())));
        let _ = ctx.frame(&mut target, &mut app);

        // Right click on the button is not Close.
        reset_input(&mut ctx);
        app.out = None;
        ctx.input.pointer = Some(QR_BUTTON_CENTER);
        ctx.input.secondary = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.out, None, "right click on 关闭 must not close");
        reset_input(&mut ctx);
        let _ = ctx.frame(&mut target, &mut app);

        // Press on 关闭, move off it, release: no intent.
        app.out = None;
        ctx.input.pointer = Some(QR_BUTTON_CENTER);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.out, None);
        ctx.input.pointer = Some((170.0, 188.0));
        ctx.input.released = true;
        ctx.input.down = false;
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.out, None,
            "a drag from 关闭 onto the bitmap must not close"
        );
        reset_input(&mut ctx);
        let _ = ctx.frame(&mut target, &mut app);

        // Clicks on the code, the status line, the padding and just outside the
        // button are inert. There is no refresh or regenerate hotspot.
        for nowhere in [
            (170.0, 188.0),
            (20.0, 20.0),
            (170.0, 379.0),
            (170.0, 396.0),
            (170.0, 431.0),
            (123.0, 414.0),
            (217.0, 414.0),
            (100.0, 110.0),
            (320.0, 400.0),
        ] {
            assert_eq!(
                qr_click(&mut ctx, &mut target, &mut app, nowhere),
                None,
                "click at {nowhere:?} must not report anything"
            );
            reset_input(&mut ctx);
            let _ = ctx.frame(&mut target, &mut app);
        }

        // The one button reports Close exactly once for its release frame.
        assert_eq!(
            qr_click(&mut ctx, &mut target, &mut app, QR_BUTTON_CENTER),
            Some(QrIntent::Close)
        );
        reset_input(&mut ctx);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.out, None, "settled frames do not repeat Close");
    }

    #[test]
    fn qr_escape_is_close_and_keyboard_activation_uses_the_host_accent_ring() {
        let red_accent = Color::hex(0xff0000);
        let mut view = qr_view(false, false, Some(toy_bitmap()));
        view.accent = red_accent;
        let (mut ctx, mut target, mut app) = qr_setup(view);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            qr_key(&mut ctx, &mut target, &mut app, Key::Escape),
            Some(QrIntent::Close)
        );
        assert_eq!(app.out, None, "Escape does not repeat on the settled frame");
        reset_input(&mut ctx);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.out, None);

        // Hover alone never paints an accent ring or an accent fill.
        qr_hover(&mut ctx, &mut target, &mut app, QR_BUTTON_CENTER);
        assert_eq!(
            pixel(&target, 121, 414),
            0xf0f0f0,
            "hover alone draws no accent ring"
        );
        assert_eq!(
            pixel(&target, 140, 400),
            0xeeeeee,
            "hover fill stays neutral"
        );

        // Tab gives the one button keyboard focus: accent ring around the
        // 92x32 box, neutral fill and border inside.
        qr_tab_focus(&mut ctx, &mut target, &mut app);
        let ring = pixel(&target, 121, 414);
        let (r, g, b) = channels(ring);
        assert!(
            r > g + 20 && r > b + 20,
            "QR focus ring should use red host accent, got #{ring:06x}"
        );
        let (tr, tg, tb) = channels(pixel(&target, 170, 395));
        assert!(
            tr > tg + 20 && tr > tb + 20,
            "top QR focus ring should use host accent"
        );
        assert_eq!(pixel(&target, 140, 400), 0xfbfbfb);
        assert_eq!(pixel(&target, 130, 398), 0xe4e4e4);

        // Enter on the focused button reports one Close.
        assert_eq!(
            qr_key(&mut ctx, &mut target, &mut app, Key::Enter),
            Some(QrIntent::Close)
        );
        reset_input(&mut ctx);

        // Space likewise; the dark view uses the same accent-derived ring.
        let mut dark_view = qr_view(true, true, Some(toy_bitmap()));
        dark_view.accent = Color::hex(0x00ff00);
        let (mut dctx, mut dtarget, mut dapp) = qr_setup(dark_view);
        let _ = dctx.frame(&mut dtarget, &mut dapp);
        qr_tab_focus(&mut dctx, &mut dtarget, &mut dapp);
        let dark_ring = pixel(&dtarget, 121, 414);
        let (dr, dg, db) = channels(dark_ring);
        assert!(
            dg > dr + 10 && dg > db + 10,
            "dark QR ring follows green accent, got #{dark_ring:06x}"
        );
        assert_eq!(
            pixel(&dtarget, 140, 400),
            0x2b2b2b,
            "accent never fills the button"
        );
        assert_eq!(
            qr_key(&mut dctx, &mut dtarget, &mut dapp, Key::Space),
            Some(QrIntent::Close)
        );
        reset_input(&mut dctx);
    }

    #[test]
    fn debug_never_prints_the_pairing_code_display() {
        let view = pair_view(PairPhase::Waiting, false);
        let printed = format!("{view:?}");
        assert!(printed.contains("<redacted>"));
        assert!(
            !printed.contains(SYNTHETIC_CODE_DISPLAY),
            "PairView Debug must redact code_text"
        );
        assert!(printed.contains("Waiting"));

        let qr = qr_view(false, false, Some(toy_bitmap()));
        let printed_qr = format!("{qr:?}");
        assert!(
            printed_qr.contains("Some((8, 8))"),
            "only bitmap dimensions are shown"
        );
        assert!(
            !printed_qr.contains("255"),
            "bitmap pixels are never logged"
        );
    }
}
