//! Private delivery admission for the isolated CPUI trial's own send entry.
//!
//! Threat model
//! ------------
//! The production receiver accepts Explorer SendTo and the public
//! `HfxTrayWindow` WM_COPYDATA path. This module deliberately changes none of
//! that and registers no OS shortcut, class, mutex, protocol handler or IPC
//! endpoint of its own. It accepts exactly three explicit origins, each
//! handed over by CPUI's own code:
//!
//! * `MainWindowDrop`: the user physically drops files onto the CPUI main
//!   window; cpui's own OLE target hands the paths to `ui.dropped_files()`
//!   inside that window's frame. The source window must be `Window::MAIN`.
//! * `FilePicker`: the user activates the visible "发送文件…" footer button
//!   or the window's own Ctrl+Shift+S shortcut, then confirms the native file
//!   dialog. The source window must again be `Window::MAIN`.
//! * `SendToShortcut`: the user invokes CPUI's own Explorer SendTo static
//!   shortcut, CPUI's own `--cpui-receiver-pilot --send <files...>` launch
//!   arguments, or a same-user handoff already delivered to the running CPUI
//!   instance. Such a delivery has no CPUI window frame, so it is not bound
//!   to `Window::MAIN`; it is admitted only through `admit_sendto_shortcut`,
//!   never through the production receiver's SendTo or WM_COPYDATA path.
//!
//! No raw window message is exposed for other processes to post, and the
//! production receiver's SendTo/WM_COPYDATA path is not connected here. A
//! same-user process can cause a drop only by being the drag source while
//! the human performs the drop; it can cause the Choose draft only by
//! invoking CPUI's own SendTo shortcut, launch arguments or same-user
//! handoff. That is the same trust level as Explorer SendTo. A same-user
//! process can at most trigger the Choose draft: nothing here selects a
//! device, enqueues or sends automatically, and the human must still confirm
//! in CPUI's own picker (after which the phone must take the batch). This is
//! not a claim of authentication against a malicious same-user process that
//! controls the user's input, and it is not a cross-process send API.
//!
//! Length and origin checks happen before any staging. Every path is measured
//! in UTF-16 code units, matching the Windows path unit, and the whole finite
//! delivery is rejected unchanged on overflow (no truncation, no partial
//! staging). These checks are resource bounds and source binding only: the
//! existing `PilotSend::stage` / `PilotSendDraft` lexical and duplicate checks
//! still run, and no file is opened, copied, moved or deleted here.

use std::path::{Path, PathBuf};

use cpui::{Shortcut, Window};

use super::pilot_send::MAX_STAGED_PATHS;

/// Same ceiling as the existing draft collector; kept here so admission can
/// reject an oversized drop before cloning or staging it.
pub(super) const MAX_ENTRY_PATHS: usize = MAX_STAGED_PATHS;
/// Windows' extended maximum path length in UTF-16 code units.
pub(super) const MAX_PATH_UNITS: usize = 32_767;
/// Bound on the complete UTF-16 payload of one explicit delivery (1 MiB in
/// UTF-16 code units). Real multi-file drops fit comfortably; pathological
/// drops fail closed as a whole.
pub(super) const MAX_DELIVERY_UNITS: usize = 524_288;

/// The only visible command wired to the CPUI file dialog.
pub(super) const SEND_FILES_LABEL: &str = "发送文件…";
pub(super) const SEND_DIALOG_TITLE: &str = "选择要发送的文件";
/// Display/documentation copy for the in-window shortcut handled in
/// `PilotApp::main_ui`; it is not registered with the OS.
pub(super) const SEND_SHORTCUT_LABEL: &str = "Ctrl+Shift+S";

/// CPUI window-local shortcut. `command` is Ctrl on Windows.
pub(super) fn send_shortcut() -> Shortcut {
    Shortcut::command('s').shift()
}

/// True only for the exact CPUI-owned shortcut pressed while the CPUI main
/// window is the active window. Other windows, other chords and OS-global
/// registrations are never accepted.
pub(super) fn is_send_shortcut(source: Window, shortcut: Shortcut) -> bool {
    source == Window::MAIN && shortcut == send_shortcut()
}

/// Which explicit CPUI gesture produced a delivery. Presentation/diagnostics
/// only; every origin passes the same length gate, and the two in-window
/// origins additionally require the CPUI main-window binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeliveryOrigin {
    MainWindowDrop,
    FilePicker,
    SendToShortcut,
}

impl DeliveryOrigin {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::MainWindowDrop => "CPUI 主窗拖放",
            Self::FilePicker => "CPUI 发送文件对话框",
            Self::SendToShortcut => "Explorer 发送到快捷方式",
        }
    }
}

/// A delivery that passed origin/window binding and length admission.
/// Fields stay private so a safe value can only come from the admission
/// functions below; the later host layer cannot fabricate one from a raw
/// command-line argument, tray message or other untrusted input.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ExplicitDelivery {
    origin: DeliveryOrigin,
    paths: Vec<PathBuf>,
    encoded_units: usize,
}

impl ExplicitDelivery {
    pub(super) fn origin(&self) -> DeliveryOrigin {
        self.origin
    }

    pub(super) fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Total UTF-16 code units across all admitted paths.
    pub(super) fn encoded_units(&self) -> usize {
        self.encoded_units
    }

    /// Moves the exact, unmodified paths on to `PilotSend::stage`.
    pub(super) fn into_paths(self) -> Vec<PathBuf> {
        self.paths
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum EntryRefusal {
    WrongWindow,
    EmptyDelivery,
    TooManyPaths {
        count: usize,
        max: usize,
    },
    EmptyPath {
        index: usize,
    },
    PathTooLong {
        index: usize,
        units: usize,
        max: usize,
    },
    DeliveryTooLong {
        units: usize,
        max: usize,
    },
}

impl EntryRefusal {
    /// Neutral refusal copy: nothing was staged, queued, sent or deleted.
    pub(super) fn message(&self) -> String {
        match self {
            Self::WrongWindow => "不是 CPUI 主窗口的显式发送操作（未开始发送）".to_owned(),
            Self::EmptyDelivery => "没有可发送的文件（未开始发送）".to_owned(),
            Self::TooManyPaths { count, max } => {
                format!("一次选择的文件过多（{count} 项，上限 {max}），未开始发送")
            }
            Self::EmptyPath { index } => {
                format!("第 {} 项路径为空，未开始发送", index + 1)
            }
            Self::PathTooLong { index, units, max } => format!(
                "第 {} 项路径过长（{units} 单元，上限 {max}），未开始发送",
                index + 1
            ),
            Self::DeliveryTooLong { units, max } => {
                format!("发送路径总长度超过上限（{units} 单元，上限 {max}），未开始发送")
            }
        }
    }
}

/// UTF-16 code-unit length of a Windows path. Purely lexical.
fn path_units(path: &Path) -> usize {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().count()
}

/// Origin-independent payload gate shared by every explicit origin: non-empty
/// delivery, path count, per-path and total UTF-16 code-unit bounds. Purely
/// lexical; nothing is resolved, canonicalized, stat'ed, opened or modified.
fn admit_bounded(
    origin: DeliveryOrigin,
    paths: Vec<PathBuf>,
) -> Result<ExplicitDelivery, EntryRefusal> {
    if paths.is_empty() {
        return Err(EntryRefusal::EmptyDelivery);
    }
    if paths.len() > MAX_ENTRY_PATHS {
        return Err(EntryRefusal::TooManyPaths {
            count: paths.len(),
            max: MAX_ENTRY_PATHS,
        });
    }
    let mut total: usize = 0;
    for (index, path) in paths.iter().enumerate() {
        let units = path_units(path);
        if units == 0 {
            return Err(EntryRefusal::EmptyPath { index });
        }
        if units > MAX_PATH_UNITS {
            return Err(EntryRefusal::PathTooLong {
                index,
                units,
                max: MAX_PATH_UNITS,
            });
        }
        total = match total.checked_add(units) {
            Some(sum) if sum <= MAX_DELIVERY_UNITS => sum,
            Some(sum) => {
                return Err(EntryRefusal::DeliveryTooLong {
                    units: sum,
                    max: MAX_DELIVERY_UNITS,
                });
            }
            None => {
                return Err(EntryRefusal::DeliveryTooLong {
                    units: usize::MAX,
                    max: MAX_DELIVERY_UNITS,
                });
            }
        };
    }
    Ok(ExplicitDelivery {
        origin,
        paths,
        encoded_units: total,
    })
}

/// Window-bound admission shared by the two in-window origins. The sender
/// binding fails closed before inspecting the payload.
fn admit(
    origin: DeliveryOrigin,
    source: Window,
    paths: Vec<PathBuf>,
) -> Result<ExplicitDelivery, EntryRefusal> {
    if source != Window::MAIN {
        return Err(EntryRefusal::WrongWindow);
    }
    admit_bounded(origin, paths)
}

/// Admit files handed to the CPUI main window by cpui's own drop target.
/// Only the exact paths reported for that window are accepted; nothing is
/// resolved, canonicalized, stat'ed or opened here.
pub(super) fn admit_main_window_drop(
    source: Window,
    paths: &[PathBuf],
) -> Result<ExplicitDelivery, EntryRefusal> {
    admit(DeliveryOrigin::MainWindowDrop, source, paths.to_vec())
}

/// Admit files explicitly chosen from CPUI's own native file dialog. The
/// caller must pass the window whose frame collected the dialog outcome.
pub(super) fn admit_file_picker(
    source: Window,
    paths: Vec<PathBuf>,
) -> Result<ExplicitDelivery, EntryRefusal> {
    admit(DeliveryOrigin::FilePicker, source, paths)
}

/// Admit files delivered through CPUI's own Explorer SendTo static shortcut,
/// CPUI's own `--cpui-receiver-pilot --send <files...>` launch arguments, or
/// a same-user handoff already received by the running CPUI instance. These
/// deliveries carry no CPUI window frame, so no `Window::MAIN` binding
/// applies; the count, empty-path and UTF-16 length bounds are identical to
/// the in-window origins and fail closed as a whole. The exact paths are kept
/// unmodified: nothing is resolved, canonicalized, stat'ed, opened, copied or
/// deleted here. This is still only a Choose-draft admission; it never
/// selects a device, enqueues or sends.
pub(super) fn admit_sendto_shortcut(paths: Vec<PathBuf>) -> Result<ExplicitDelivery, EntryRefusal> {
    admit_bounded(DeliveryOrigin::SendToShortcut, paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(name: &str) -> PathBuf {
        PathBuf::from(format!("C:/hfx-send-fixture/{name}"))
    }

    #[test]
    fn explicit_main_window_drop_preserves_exact_paths_and_bounds() {
        let paths = vec![
            p("报告 一.txt"),
            p("z.bin"),
            PathBuf::from(r"C:\\文件夹\\二.dat"),
        ];
        let delivery = admit_main_window_drop(Window::MAIN, &paths).expect("main drop admitted");
        assert_eq!(delivery.origin(), DeliveryOrigin::MainWindowDrop);
        assert_eq!(delivery.paths(), paths.as_slice());
        assert!(delivery.encoded_units() > 0);
        assert_eq!(delivery.into_paths(), paths);
        assert_eq!(DeliveryOrigin::MainWindowDrop.label(), "CPUI 主窗拖放");
    }

    #[test]
    fn file_picker_is_a_distinct_origin_with_the_same_window_binding() {
        let paths = vec![p("one.bin"), p("two.bin")];
        let delivery = admit_file_picker(Window::MAIN, paths.clone()).expect("picker admitted");
        assert_eq!(delivery.origin(), DeliveryOrigin::FilePicker);
        assert_eq!(delivery.paths(), paths.as_slice());
        assert_ne!(
            DeliveryOrigin::FilePicker.label(),
            DeliveryOrigin::MainWindowDrop.label()
        );
    }

    #[test]
    fn other_windows_are_never_admitted() {
        let other = Window::named("isolated-cpui-other-window");
        assert_eq!(
            admit_main_window_drop(other, &[p("a.bin")]),
            Err(EntryRefusal::WrongWindow)
        );
        assert_eq!(
            admit_file_picker(other, vec![p("a.bin")]),
            Err(EntryRefusal::WrongWindow)
        );
        assert_eq!(
            admit_main_window_drop(other, &[]),
            Err(EntryRefusal::WrongWindow),
            "sender binding fails closed before inspecting payload"
        );
    }

    #[test]
    fn sendto_shortcut_is_a_distinct_windowless_origin_that_preserves_exact_paths() {
        let paths = vec![
            p("SendTo 一.bin"),
            PathBuf::from(r"C:\\文件夹\\二.txt"),
            p("three.dat"),
        ];
        let expected_units: usize = paths.iter().map(|path| path_units(path)).sum();
        let delivery = admit_sendto_shortcut(paths.clone()).expect("sendto shortcut admitted");
        assert_eq!(delivery.origin(), DeliveryOrigin::SendToShortcut);
        assert_eq!(delivery.paths(), paths.as_slice());
        assert_eq!(delivery.encoded_units(), expected_units);
        assert_eq!(delivery.into_paths(), paths);
        assert_eq!(
            DeliveryOrigin::SendToShortcut.label(),
            "Explorer 发送到快捷方式"
        );
        assert_ne!(
            DeliveryOrigin::SendToShortcut.label(),
            DeliveryOrigin::MainWindowDrop.label()
        );
        assert_ne!(
            DeliveryOrigin::SendToShortcut.label(),
            DeliveryOrigin::FilePicker.label()
        );
        assert_ne!(
            DeliveryOrigin::SendToShortcut,
            DeliveryOrigin::MainWindowDrop
        );
        assert_ne!(DeliveryOrigin::SendToShortcut, DeliveryOrigin::FilePicker);
    }

    #[test]
    fn sendto_shortcut_keeps_the_same_bounds_and_never_reports_wrong_window() {
        assert_eq!(
            admit_sendto_shortcut(Vec::new()),
            Err(EntryRefusal::EmptyDelivery)
        );
        assert_eq!(
            admit_sendto_shortcut(vec![p("ok.bin"), PathBuf::new()]),
            Err(EntryRefusal::EmptyPath { index: 1 })
        );

        // The count ceiling is identical to the in-window origins.
        let at_limit: Vec<PathBuf> = (0..MAX_ENTRY_PATHS)
            .map(|index| p(&format!("f{index}")))
            .collect();
        let admitted = admit_sendto_shortcut(at_limit.clone()).expect("at limit admitted");
        assert_eq!(admitted.paths().len(), MAX_ENTRY_PATHS);
        let mut over = at_limit;
        over.push(p("one-too-many"));
        let refusal = admit_sendto_shortcut(over).unwrap_err();
        assert_eq!(
            refusal,
            EntryRefusal::TooManyPaths {
                count: MAX_ENTRY_PATHS + 1,
                max: MAX_ENTRY_PATHS
            }
        );
        assert_ne!(refusal, EntryRefusal::WrongWindow);

        // Per-path and whole-delivery UTF-16 ceilings stay enforced without
        // truncation, and never turn into a window-binding refusal.
        let prefix = "C:/";
        let too_long = PathBuf::from(format!("{prefix}{}", "b".repeat(MAX_PATH_UNITS)));
        let refusal = admit_sendto_shortcut(vec![p("before.bin"), too_long]).unwrap_err();
        assert_eq!(
            refusal,
            EntryRefusal::PathTooLong {
                index: 1,
                units: MAX_PATH_UNITS + prefix.len(),
                max: MAX_PATH_UNITS
            }
        );
        assert_ne!(refusal, EntryRefusal::WrongWindow);

        let per_path = 32_767usize;
        let count = MAX_DELIVERY_UNITS / per_path + 1;
        let paths: Vec<PathBuf> = (0..count)
            .map(|_| PathBuf::from(format!("{prefix}{}", "c".repeat(per_path - prefix.len()))))
            .collect();
        let refusal = admit_sendto_shortcut(paths).unwrap_err();
        assert_eq!(
            refusal,
            EntryRefusal::DeliveryTooLong {
                units: count * per_path,
                max: MAX_DELIVERY_UNITS
            }
        );
        assert_ne!(refusal, EntryRefusal::WrongWindow);

        // A windowless origin is admitted with no CPUI window frame at all.
        let admitted =
            admit_sendto_shortcut(vec![p("windowless.bin")]).expect("windowless origin admitted");
        assert_eq!(admitted.origin(), DeliveryOrigin::SendToShortcut);
    }

    #[test]
    fn empty_delivery_is_refused_without_staging() {
        assert_eq!(
            admit_main_window_drop(Window::MAIN, &[]),
            Err(EntryRefusal::EmptyDelivery)
        );
        assert_eq!(
            admit_file_picker(Window::MAIN, Vec::new()),
            Err(EntryRefusal::EmptyDelivery)
        );
        assert_eq!(
            admit_main_window_drop(Window::MAIN, &[p("ok.bin"), PathBuf::new()]),
            Err(EntryRefusal::EmptyPath { index: 1 })
        );
    }

    #[test]
    fn count_bound_is_exact_and_overflow_is_rejected_as_a_whole() {
        let at_limit: Vec<PathBuf> = (0..MAX_ENTRY_PATHS)
            .map(|index| p(&format!("f{index}")))
            .collect();
        let admitted = admit_main_window_drop(Window::MAIN, &at_limit).expect("at limit admitted");
        assert_eq!(admitted.paths().len(), MAX_ENTRY_PATHS);
        assert_eq!(MAX_ENTRY_PATHS, 4096);

        let mut over = at_limit.clone();
        over.push(p("one-too-many"));
        assert_eq!(
            admit_main_window_drop(Window::MAIN, &over),
            Err(EntryRefusal::TooManyPaths {
                count: MAX_ENTRY_PATHS + 1,
                max: MAX_ENTRY_PATHS
            })
        );
        assert_eq!(
            admit_file_picker(Window::MAIN, over),
            Err(EntryRefusal::TooManyPaths {
                count: MAX_ENTRY_PATHS + 1,
                max: MAX_ENTRY_PATHS
            })
        );
    }

    #[test]
    fn per_path_and_total_utf16_lengths_fail_closed_without_truncation() {
        let prefix = "C:/";
        let exact = PathBuf::from(format!(
            "{prefix}{}",
            "a".repeat(MAX_PATH_UNITS - prefix.len())
        ));
        let first = admit_main_window_drop(Window::MAIN, &[exact.clone(), p("tail.bin")])
            .expect("exact per-path ceiling is accepted");
        assert_eq!(first.paths()[0], exact);
        assert_eq!(path_units(&exact), MAX_PATH_UNITS);

        let too_long = PathBuf::from(format!("{prefix}{}", "b".repeat(MAX_PATH_UNITS)));
        assert_eq!(path_units(&too_long), MAX_PATH_UNITS + prefix.len());
        assert_eq!(
            admit_main_window_drop(Window::MAIN, &[p("before.bin"), too_long.clone()]),
            Err(EntryRefusal::PathTooLong {
                index: 1,
                units: MAX_PATH_UNITS + prefix.len(),
                max: MAX_PATH_UNITS
            })
        );

        // Every path is individually legal but their sum exceeds the payload cap.
        let per_path = 32_767usize;
        let count = MAX_DELIVERY_UNITS / per_path + 1;
        let paths: Vec<PathBuf> = (0..count)
            .map(|_| PathBuf::from(format!("{prefix}{}", "c".repeat(per_path - prefix.len()))))
            .collect();
        assert!(paths.len() < MAX_ENTRY_PATHS);
        assert_eq!(
            admit_file_picker(Window::MAIN, paths),
            Err(EntryRefusal::DeliveryTooLong {
                units: count * per_path,
                max: MAX_DELIVERY_UNITS
            })
        );
    }

    #[test]
    fn only_the_exact_cpui_main_window_shortcut_matches() {
        assert_eq!(send_shortcut().to_string(), SEND_SHORTCUT_LABEL);
        assert!(is_send_shortcut(Window::MAIN, send_shortcut()));
        assert!(!is_send_shortcut(
            Window::named("isolated-cpui-other-window"),
            send_shortcut()
        ));
        assert!(!is_send_shortcut(Window::MAIN, Shortcut::command('s')));
        assert!(!is_send_shortcut(
            Window::MAIN,
            Shortcut::command('o').shift()
        ));
        assert!(!is_send_shortcut(Window::MAIN, Shortcut::new('s')));
        assert_eq!(SEND_FILES_LABEL, "发送文件…");
    }

    #[test]
    fn refusal_copy_is_neutral_and_never_claims_enqueue_or_delivery() {
        let refusals = [
            EntryRefusal::WrongWindow,
            EntryRefusal::EmptyDelivery,
            EntryRefusal::TooManyPaths {
                count: 5000,
                max: MAX_ENTRY_PATHS,
            },
            EntryRefusal::EmptyPath { index: 2 },
            EntryRefusal::PathTooLong {
                index: 0,
                units: 40_000,
                max: MAX_PATH_UNITS,
            },
            EntryRefusal::DeliveryTooLong {
                units: 600_000,
                max: MAX_DELIVERY_UNITS,
            },
        ];
        for refusal in refusals {
            let text = refusal.message();
            assert!(text.contains("未开始发送"), "unexpected copy: {text}");
            for forbidden in ["已发送", "发送成功", "已入队", "已加入待发送列表", "已成功"]
            {
                assert!(!text.contains(forbidden), "forbidden {forbidden}: {text}");
            }
        }
    }
}
