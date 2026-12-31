//! Explicit, Windows-only CPUI receiver trial. The Slint binary is unchanged.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod accent_win;
#[cfg(windows)]
#[path = "cpui_tabs/mod.rs"]
mod cpui_tabs;

#[cfg(windows)]
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // Strict gate before any filesystem, mutex or legacy window access: no
    // arguments (double-click), --cpui-receiver-pilot, --cpui-receiver-pilot
    // --autostart, and --cpui-receiver-pilot --send <path>... are accepted
    // (argv[0] excluded).
    if !cpui_tabs::startup_args_valid(&args) {
        eprintln!(
            "Open this exe directly (double-click), or use --cpui-receiver-pilot, --cpui-receiver-pilot --autostart, or --cpui-receiver-pilot --send <path>..."
        );
        std::process::exit(2);
    }
    if let Err(error) = cpui_tabs::run(args) {
        let caption = "无法启动 CPUI 试用"
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let message = error
            .to_string()
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        // Report failures only after the strict startup gate accepted one of
        // the explicit trial forms; ordinary arguments never reach this point.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                message.as_ptr(),
                caption.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("The isolated CPUI receiver trial is available only on Windows.");
    std::process::exit(2);
}
