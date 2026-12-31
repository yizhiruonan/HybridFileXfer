//! Prepare an explicit Start intent using the tabbed baseline validation order.
//! No daemon, listener, or state transition starts from this module.

use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use hfx_receiver::engine::ConnectMode;

pub(super) struct StartRequest {
    pub mode: ConnectMode,
    pub port: u16,
    pub directory: PathBuf,
}

/// Ordinary receive / QR entry only enforces the isolated config's explicit
/// secure-pairing requirement. Six-digit pairing leaves the core pairing
/// backend enabled in this process (so paired devices can authenticate and a
/// QR handshake can use its one-time secret); it is not a reason to require a
/// restart. Core pairing protections are never disabled to allow this path.
pub(super) fn ordinary_mode_refusal(secure_required: bool) -> Option<&'static str> {
    if secure_required {
        Some("此配置需要安全配对，请使用配对入口或 Slint 接收器")
    } else {
        None
    }
}

#[derive(Debug)]
pub(super) enum InvalidStart {
    Port,
    Ip,
    MissingDirectory,
    Directory(io::Error),
}

impl InvalidStart {
    pub(super) fn message(&self) -> String {
        match self {
            Self::Port => "端口号不正确".to_owned(),
            Self::Ip => "IP 地址不正确".to_owned(),
            Self::MissingDirectory => "请选择接收文件夹".to_owned(),
            Self::Directory(error) => format!("无法创建接收文件夹：{error}"),
        }
    }
}

pub(super) fn prepare(
    port: &str,
    specified_ip: Option<&str>,
    directory: &str,
    ensure_directory: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<StartRequest, InvalidStart> {
    let port = port.trim().parse::<u16>().map_err(|_| InvalidStart::Port)?;
    let mode = match specified_ip {
        None => ConnectMode::Auto,
        Some(ip) => ConnectMode::Ip(ip.trim().parse::<IpAddr>().map_err(|_| InvalidStart::Ip)?),
    };
    let directory = PathBuf::from(directory.trim());
    if directory.as_os_str().is_empty() {
        return Err(InvalidStart::MissingDirectory);
    }
    ensure_directory(&directory).map_err(InvalidStart::Directory)?;
    Ok(StartRequest {
        mode,
        port,
        directory,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_mode_is_not_blocked_after_six_digit_pairing() {
        // Six-digit pairing no longer leaves a process-lifetime refusal here:
        // QR and ordinary reception may be used later in the same process.
        assert!(ordinary_mode_refusal(false).is_none());
        let secure = ordinary_mode_refusal(true).unwrap();
        assert!(secure.contains("需要安全配对"));
        assert!(!secure.contains("退出并重开"));
        assert!(!secure.contains("已使用六位码配对"));
    }

    #[test]
    fn port_then_ip_then_directory_validation_matches_the_gui() {
        let unexpected =
            |_: &Path| -> io::Result<()> { panic!("no file action before validation") };
        assert!(matches!(
            prepare("65536", Some("bad"), "", unexpected),
            Err(InvalidStart::Port)
        ));
        assert!(matches!(
            prepare("5740", Some("bad"), "", unexpected),
            Err(InvalidStart::Ip)
        ));
        assert!(matches!(
            prepare("5740", None, "  ", unexpected),
            Err(InvalidStart::MissingDirectory)
        ));
    }

    #[test]
    fn valid_inputs_prepare_exact_params_but_do_not_start_the_engine() {
        let mut inspected = false;
        let request = prepare("5740 ", Some(" ::1 "), "  receive fixtures ", |p| {
            assert_eq!(p, Path::new("receive fixtures"));
            inspected = true;
            Ok(())
        })
        .expect("valid fields");
        assert!(inspected);
        assert_eq!(request.port, 5740);
        assert!(matches!(request.mode, ConnectMode::Ip(IpAddr::V6(_))));
        assert_eq!(request.directory, Path::new("receive fixtures"));
        assert!(matches!(
            prepare("5740", None, "inbox", |_| Ok(())).unwrap().mode,
            ConnectMode::Auto
        ));
    }

    #[test]
    fn directory_failure_reports_the_problem_without_a_start_request() {
        let failure = prepare("5740", None, "file instead of directory", |_| {
            Err(io::Error::other("unavailable"))
        });
        let Err(error) = failure else {
            panic!("forbidden directory accepted")
        };
        assert_eq!(error.message(), "无法创建接收文件夹：unavailable");
    }
}
