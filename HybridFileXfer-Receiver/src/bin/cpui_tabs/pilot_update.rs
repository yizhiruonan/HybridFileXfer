//! Update check and release-page opener for the CPUI receiver.
//!
//! Mirrors the existing official receiver's update behavior: check the
//! repository's latest GitHub release, compare `receiver.version` with this
//! binary's version, show an optional update notice, and open the release
//! page in the browser (it never downloads/replaces the executable).

use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

pub(super) const REPO: &str = "yizhiruonan/HybridFileXfer";
const VERSION_ASSET: &str = "receiver.version";
const RELEASES_PAGE: &str = "https://github.com/yizhiruonan/HybridFileXfer/releases/latest";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum UpdateOutcome {
    Available(String),
    UpToDate,
    Failed(String),
}

pub(super) fn spawn_check(tx: Sender<UpdateOutcome>) {
    thread::spawn(move || {
        let outcome = check();
        let _ = tx.send(outcome);
    });
}

fn check() -> UpdateOutcome {
    let (exe_asset, exe_asset_fallback) = asset_names_for_arch(std::env::consts::ARCH);
    let api = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let release: serde_json::Value = match ureq::get(&api)
        .set("User-Agent", "HybridFileXfer-Receiver")
        .set("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .call()
        .and_then(|r| r.into_json::<serde_json::Value>().map_err(Into::into))
    {
        Ok(v) => v,
        Err(_) => return UpdateOutcome::Failed("检查更新失败（网络不可用）".to_owned()),
    };
    let mut version_url = String::new();
    let mut exe_url = String::new();
    let mut exe_fallback = String::new();
    if let Some(assets) = release["assets"].as_array() {
        for asset in assets {
            let name = asset["name"].as_str().unwrap_or_default();
            let url = asset["browser_download_url"].as_str().unwrap_or_default();
            if name == VERSION_ASSET {
                version_url = url.to_string();
            } else if name == exe_asset {
                exe_url = url.to_string();
            } else if !exe_asset_fallback.is_empty() && name == exe_asset_fallback {
                exe_fallback = url.to_string();
            }
        }
    }
    if exe_url.is_empty() {
        exe_url = exe_fallback;
    }
    if version_url.is_empty() || exe_url.is_empty() {
        return UpdateOutcome::Failed("更新信息不完整（缺少接收器附件）".to_owned());
    }
    let latest_text = match ureq::get(&version_url)
        .timeout(Duration::from_secs(15))
        .call()
        .and_then(|r| r.into_string().map_err(Into::into))
    {
        Ok(text) => text,
        Err(_) => return UpdateOutcome::Failed("检查更新失败（无法读取版本号）".to_owned()),
    };
    let Some(latest) = parse_version(&latest_text) else {
        return UpdateOutcome::Failed("更新信息格式不正确".to_owned());
    };
    let current = parse_version(env!("CARGO_PKG_VERSION")).unwrap_or((0, 0, 0));
    if latest > current {
        UpdateOutcome::Available(format!(
            "发现新版本 v{}.{}.{}（当前 v{}.{}.{}）",
            latest.0, latest.1, latest.2, current.0, current.1, current.2
        ))
    } else {
        UpdateOutcome::UpToDate
    }
}

/// Open the GitHub release page in the default browser; never replaces the exe.
pub(super) fn open_release_page() -> Result<(), String> {
    thread::spawn(|| {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", RELEASES_PAGE])
            .spawn();
    });
    Ok(())
}

fn asset_names_for_arch(arch: &str) -> (&'static str, &'static str) {
    match arch {
        "aarch64" => (
            "HybridFileXfer-Receiver-arm64.exe",
            "HybridFileXfer-Receiver.exe",
        ),
        "x86" => ("HybridFileXfer-Receiver-x86.exe", ""),
        _ => ("HybridFileXfer-Receiver.exe", ""),
    }
}

fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let t = text.trim();
    let t = t.strip_prefix('v').unwrap_or(t);
    let mut parts = t.split('.');
    let a = parts.next()?.trim().parse().ok()?;
    let b = parts.next()?.trim().parse().ok()?;
    let c = parts
        .next()
        .and_then(|x| x.trim().parse().ok())
        .unwrap_or(0);
    Some((a, b, c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_and_arch_parsing_match_official_assets() {
        assert_eq!(parse_version("1.8.2\n"), Some((1, 8, 2)));
        assert_eq!(parse_version("v2.0"), Some((2, 0, 0)));
        assert_eq!(parse_version("bad"), None);
        assert_eq!(
            asset_names_for_arch("x86_64"),
            ("HybridFileXfer-Receiver.exe", "")
        );
        assert_eq!(
            asset_names_for_arch("aarch64").0,
            "HybridFileXfer-Receiver-arm64.exe"
        );
        assert_eq!(
            asset_names_for_arch("x86").0,
            "HybridFileXfer-Receiver-x86.exe"
        );
        assert!(RELEASES_PAGE.contains("/releases/latest"));
    }
}
