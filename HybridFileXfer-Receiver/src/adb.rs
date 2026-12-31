//! Thin wrapper around the adb command line tool.

use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug)]
pub struct Device {
    pub serial: String,
    pub state: String,
}

#[derive(Clone)]
pub struct Adb {
    pub path: PathBuf,
}

impl Adb {
    /// Locate adb: explicit config first, then next to the executable, then the
    /// bundled copy of the Java client, then `PATH`.
    pub fn detect(exe_dir: &Path, configured: Option<&Path>) -> Option<Adb> {
        if let Some(path) = configured {
            if path.is_file() {
                return Some(Adb {
                    path: path.to_path_buf(),
                });
            }
        }
        let exe_name = if cfg!(windows) { "adb.exe" } else { "adb" };
        let mut candidates: Vec<PathBuf> = vec![
            exe_dir.join(exe_name),
            exe_dir.join("platform-tools").join(exe_name),
            exe_dir.join("..").join("HybridFileXfer-PC").join(exe_name),
            exe_dir.join("..").join("adb").join(exe_name),
            exe_dir.join("..").join(exe_name),
        ];
        if let Ok(current) = std::env::current_exe() {
            if let Some(dir) = current.parent() {
                candidates.push(dir.join(exe_name));
                candidates.push(dir.join("platform-tools").join(exe_name));
            }
        }
        for candidate in candidates {
            if candidate.is_file() {
                let path = std::fs::canonicalize(&candidate).unwrap_or(candidate);
                let text = path.to_string_lossy().to_string();
                let path = match text.strip_prefix("\\\\?\\") {
                    Some(stripped) => PathBuf::from(stripped),
                    None => PathBuf::from(text),
                };
                return Some(Adb { path });
            }
        }
        if command_exists("adb") {
            return Some(Adb {
                path: PathBuf::from("adb"),
            });
        }
        None
    }

    pub fn version(&self) -> Option<String> {
        match run(&mut self.command(), Duration::from_secs(10)) {
            Ok(out) => {
                if out.success {
                    Some(out.stdout.trim().to_string())
                } else {
                    crate::log::debug(&format!(
                        "adb version failed with status, stderr: {}",
                        out.stderr.trim()
                    ));
                    None
                }
            }
            Err(e) => {
                crate::log::debug(&format!("cannot run adb: {}", e));
                None
            }
        }
    }

    pub fn start_server(&self) -> io::Result<()> {
        let mut cmd = self.command();
        cmd.arg("start-server");
        let out = run(&mut cmd, Duration::from_secs(30))?;
        if out.success {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Other,
                format!("adb start-server failed: {}", out.stderr.trim()),
            ))
        }
    }

    pub fn list_devices(&self) -> io::Result<Vec<Device>> {
        let mut cmd = self.command();
        cmd.arg("devices");
        let out = run(&mut cmd, Duration::from_secs(15))?;
        if !out.success {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("adb devices failed: {}", out.stderr.trim()),
            ));
        }
        let mut devices = Vec::new();
        for line in out.stdout.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with("List of devices") || line.starts_with('*') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let Some(serial) = parts.next() else { continue };
            let state = parts.next().unwrap_or("unknown");
            devices.push(Device {
                serial: serial.to_string(),
                state: state.to_string(),
            });
        }
        Ok(self.dedupe_transports(devices))
    }

    /// 同一台手机在「无线调试」下会同时列出**两条** adb 通道：
    ///
    /// ```text
    /// 192.168.3.119:41531                                ← adb connect 建的那条
    /// adb-HUHES8F6TO5X69H6-B3IqnS._adb-tls-connect._tcp  ← mDNS 自动发现那条
    /// ```
    ///
    /// 两条都是 `device` 状态。按 serial 当设备就会同一台手机连两次：
    /// 一条连得上，另一条永远停在「等待连接」。2026-12-05 15:2x 实测 ——
    /// 手机开无线调试后界面显示「已连接的设备 3 台」（平板 1 + 手机 2）。
    ///
    /// 这里按 `ro.serialno`（物理序列号，换通道不变）归并，一台设备只留一条：
    /// 优先 USB（不带冒号），其次 `IP:端口`，最后 mDNS 名。
    fn dedupe_transports(&self, devices: Vec<Device>) -> Vec<Device> {
        if devices.len() < 2 {
            return devices;
        }
        let mut ids: HashMap<String, String> = HashMap::new();
        for device in &devices {
            if device.state != "device" {
                continue;
            }
            if let Some(id) = self.serial_no(&device.serial) {
                ids.insert(device.serial.clone(), id);
            }
        }
        dedupe_by_identity(devices, &ids)
    }

    /// 问一次物理序列号（只读 getprop）。同一 serial 一辈子不会变，问过就缓存。
    fn serial_no(&self, serial: &str) -> Option<String> {
        static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Some(hit) = cache.lock().ok().and_then(|m| m.get(serial).cloned()) {
            return Some(hit);
        }
        let mut cmd = self.command();
        cmd.arg("-s")
            .arg(serial)
            .arg("shell")
            .arg("getprop")
            .arg("ro.serialno");
        let out = run(&mut cmd, Duration::from_secs(10)).ok()?;
        if !out.success {
            return None;
        }
        let id = out.stdout.trim().to_string();
        if id.is_empty() {
            return None;
        }
        if let Ok(mut m) = cache.lock() {
            m.insert(serial.to_string(), id.clone());
        }
        Some(id)
    }

    /// 本机 <local_port> → 手机 <remote_port>（多设备时每台用不同的本机端口）
    pub fn forward(&self, serial: &str, local_port: u16, remote_port: u16) -> io::Result<bool> {
        let mut cmd = self.command();
        cmd.arg("-s")
            .arg(serial)
            .arg("forward")
            .arg(format!("tcp:{local_port}"))
            .arg(format!("tcp:{remote_port}"));
        let out = run(&mut cmd, Duration::from_secs(15))?;
        Ok(out.success)
    }

    #[allow(dead_code)]
    pub fn remove_forward(&self, serial: &str, port: u16) {
        let mut cmd = self.command();
        cmd.arg("-s")
            .arg(serial)
            .arg("forward")
            .arg("--remove")
            .arg(format!("tcp:{port}"));
        let _ = run(&mut cmd, Duration::from_secs(10));
    }

    /// Ask the phone's foreground service to start (or restart) listening.
    /// Returns Ok(true) when the component was started by the shell.
    pub fn start_service(
        &self,
        serial: &str,
        component: &str,
        fresh: bool,
    ) -> io::Result<(bool, String)> {
        let mut cmd = self.command();
        cmd.arg("-s")
            .arg(serial)
            .arg("shell")
            .arg("am")
            .arg("start-foreground-service")
            .arg("-n")
            .arg(component);
        if fresh {
            cmd.arg("--ez").arg("fresh").arg("true");
        }
        let out = run(&mut cmd, Duration::from_secs(20))?;
        let text = format!("{}{}", out.stdout.trim(), out.stderr.trim());
        let ok = out.success
            && !text.contains("Error:")
            && !text.contains("Exception")
            && !text.contains("does not exist");
        Ok((ok, text))
    }

    /// 把手机上的 App 拉到前台（等价于用户自己点一下图标）。
    ///
    /// 为什么需要它：`am start-foreground-service` 不一定拉得起来。真机实测
    /// （小米平板 7 Pro，App 被系统收掉之后）am 直接回
    /// `Starting service: ... Error: Not found; no service started.`，之后每 2~3 秒重试一次
    /// 全是同一个失败，界面就一直停在「等待手机连接」，日志里只剩每 10 秒一行的
    /// `adb 连接没成功（稍后重试）` —— 用户根本不知道要去手机上点一下。
    /// 而 `am start <launcher activity>` 在同一种状态下是能起来的（实测 5 秒内自动连上），
    /// 所以服务拉不起来时退到这一招。只在「这一轮还没连上过」时调用，不会打断正在传的任务。
    pub fn launch_app(&self, serial: &str, package: &str) -> io::Result<(bool, String)> {
        let activity = self
            .launcher_activity(serial, package)
            .unwrap_or_else(|| format!("{}/.compose.MiuixMainActivity", package));
        let mut cmd = self.command();
        cmd.arg("-s")
            .arg(serial)
            .arg("shell")
            .arg("am")
            .arg("start")
            .arg("-n")
            .arg(&activity);
        let out = run(&mut cmd, Duration::from_secs(20))?;
        let text = format!("{}{}", out.stdout.trim(), out.stderr.trim());
        let ok = out.success && !text.contains("Error:") && !text.contains("Exception");
        Ok((ok, text))
    }

    /// 问系统要 App 的入口 Activity（`包名/activity` 这种形式）。
    /// 问不到（老系统没有 `cmd package`）就返回 None，调用方用写死的组件名兜底 ——
    /// 写死的那一个以后被改名也不会让整个兜底路径失效，因为有这一层现问现用。
    fn launcher_activity(&self, serial: &str, package: &str) -> Option<String> {
        let mut cmd = self.command();
        cmd.arg("-s")
            .arg(serial)
            .arg("shell")
            .arg("cmd")
            .arg("package")
            .arg("resolve-activity")
            .arg("--brief")
            .arg("-c")
            .arg("android.intent.category.LAUNCHER")
            .arg(package);
        let out = run(&mut cmd, Duration::from_secs(8)).ok()?;
        if !out.success {
            return None;
        }
        // --brief 只打一行 `包名/activity`；带上别的行（例如优先级）就认最后一行能用的
        let line = out
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| l.contains('/') && !l.contains(' '))
            .last()?;
        Some(line.to_string())
    }

    /// 手机的名字：优先「市场名」（`ro.product.marketname`，例如「Xiaomi Pad 7 Pro」），
    /// 其次 `ro.product.model`（「24091RPADC」这种型号代码）。
    ///
    /// 界面上原来拿序列号前 8 位当名字（`a6eb08a5`），用户认不出是谁 —— 换成手机自己的名字。
    /// 全是只读 getprop，几百毫秒；调用方在后台线程里解析一次、缓存起来，别拖慢界面。
    /// 拿不到（老系统没有 marketname、或者 adb 没授权）就返回 None，界面退回序列号。
    pub fn device_name(&self, serial: &str) -> Option<String> {
        for prop in ["ro.product.marketname", "ro.product.model"] {
            let mut cmd = self.command();
            cmd.arg("-s")
                .arg(serial)
                .arg("shell")
                .arg("getprop")
                .arg(prop);
            let Ok(out) = run(&mut cmd, Duration::from_secs(8)) else {
                continue;
            };
            if !out.success {
                continue;
            }
            if let Some(name) = clean_device_name(&out.stdout) {
                return Some(name);
            }
        }
        None
    }

    /// Non-loopback IPv4/IPv6 addresses of this ADB device's network interfaces.
    /// Used to recognize that a wireless ADB device and a LAN/QR session are the
    /// same physical phone (otherwise the same phone gets two sessions and the
    /// UI counts it as two computers). Read-only `ip -4 addr show`; empty when
    /// unavailable (dedupe then conservatively stays off).
    pub fn device_ips(&self, serial: &str) -> Vec<IpAddr> {
        let mut cmd = self.command();
        cmd.arg("-s")
            .arg(serial)
            .arg("shell")
            .arg("ip")
            .arg("-4")
            .arg("addr")
            .arg("show");
        let Ok(out) = run(&mut cmd, Duration::from_secs(8)) else {
            return Vec::new();
        };
        if !out.success {
            return Vec::new();
        }
        parse_inet_ips(&out.stdout)
    }

    fn command(&self) -> Command {
        Command::new(&self.path)
    }
}

/// Extract non-loopback addresses from `ip -4 addr show` output.
fn parse_inet_ips(text: &str) -> Vec<IpAddr> {
    let mut ips = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("inet ") else {
            continue;
        };
        let Some(addr) = rest.split_whitespace().next() else {
            continue;
        };
        let Some((ip, _prefix)) = addr.split_once('/') else {
            continue;
        };
        let Ok(ip) = ip.parse::<IpAddr>() else {
            continue;
        };
        if !ip.is_loopback() && !ip.is_unspecified() {
            ips.push(ip);
        }
    }
    ips.sort();
    ips.dedup();
    ips
}

/// getprop 的输出收拾成能直接上界面的样子：去掉首尾空白/回车，
/// 空串和 "unknown" 都算没拿到（很多 ROM 的 marketname 是空串）。
fn clean_device_name(raw: &str) -> Option<String> {
    let text = raw.trim().trim_matches('\r').trim();
    if text.is_empty() || text.eq_ignore_ascii_case("unknown") {
        return None;
    }
    // 太长的截断（有些 ROM 会把整串型号描述塞进来），界面上就一行
    let text: String = text.chars().take(40).collect();
    Some(text)
}

#[cfg(windows)]
fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window(_cmd: &mut Command) {}

struct Output {
    success: bool,
    stdout: String,
    stderr: String,
}

fn run(cmd: &mut Command, timeout: Duration) -> io::Result<Output> {
    hide_window(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait()? {
            Some(status) => {
                let output = child.wait_with_output()?;
                return Ok(Output {
                    success: status.success(),
                    stdout: String::from_utf8_lossy(&output.stdout).to_string(),
                    stderr: String::from_utf8_lossy(&output.stderr).to_string(),
                });
            }
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("command timed out after {:?}", timeout),
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn command_exists(name: &str) -> bool {
    let mut cmd = Command::new(name);
    cmd.arg("version");
    run(&mut cmd, Duration::from_secs(10))
        .map(|out| out.success)
        .unwrap_or(false)
}

/// 通道优先级：USB(0) < IP:端口(1) < mDNS 服务名(2)，越小越优先。
fn transport_rank(serial: &str) -> u8 {
    if serial.starts_with("adb-") && serial.contains("_adb-tls-") {
        2
    } else if serial.contains(':') {
        1
    } else {
        0
    }
}

/// 按「物理身份」（ro.serialno）把同一台设备的多条 adb 通道并成一条。
///
/// `ids` 里没有的 serial（getprop 失败 / 设备没就绪）原样保留 —— 宁可多显示一条，
/// 也不能因为问不到序列号就把能用的设备丢掉。
fn dedupe_by_identity(devices: Vec<Device>, ids: &HashMap<String, String>) -> Vec<Device> {
    // 每组（同一物理设备）留下 rank 最小的那条
    let mut best: HashMap<&str, usize> = HashMap::new();
    for (index, device) in devices.iter().enumerate() {
        let Some(id) = ids.get(&device.serial) else {
            continue;
        };
        match best.get(id.as_str()) {
            Some(&current)
                if transport_rank(&devices[current].serial) <= transport_rank(&device.serial) => {}
            _ => {
                best.insert(id.as_str(), index);
            }
        }
    }
    if best.is_empty() {
        return devices;
    }
    let keep: std::collections::HashSet<usize> = best.values().copied().collect();
    let mut merged = Vec::with_capacity(devices.len());
    for (index, device) in devices.into_iter().enumerate() {
        let drop_it = match ids.get(&device.serial) {
            Some(_) => !keep.contains(&index),
            None => false,
        };
        if drop_it {
            continue;
        }
        merged.push(device);
    }
    merged
}

/// 多设备：返回所有就绪设备（可按 serial 过滤），最多 `limit` 台
pub fn pick_devices<'a>(
    devices: &'a [Device],
    wanted: Option<&str>,
    limit: usize,
) -> Vec<&'a Device> {
    let mut ready: Vec<&'a Device> = devices.iter().filter(|d| d.state == "device").collect();
    if let Some(wanted) = wanted {
        let wanted = wanted.trim();
        if !wanted.is_empty() {
            ready.retain(|d| d.serial == wanted);
        }
    }
    ready.truncate(limit.max(1));
    ready
}

pub fn pick_device<'a>(devices: &'a [Device], wanted: Option<&str>) -> Result<&'a Device, String> {
    if let Some(wanted) = wanted {
        if let Some(device) = devices.iter().find(|d| d.serial == wanted) {
            if device.state == "device" {
                return Ok(device);
            }
            return Err(format!(
                "device {} is {}, not ready",
                device.serial, device.state
            ));
        }
        return Err(format!("device {} not found", wanted));
    }
    let ready: Vec<&Device> = devices.iter().filter(|d| d.state == "device").collect();
    match ready.len() {
        0 => Err("no authorized device".to_string()),
        1 => Ok(ready[0]),
        _ => Err("more than one device connected, please set \"device\" in config.ini".to_string()),
    }
}

#[cfg(test)]
mod dedupe_tests {
    use super::*;

    fn dev(serial: &str, state: &str) -> Device {
        Device {
            serial: serial.to_string(),
            state: state.to_string(),
        }
    }

    fn ids(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(serial, id)| (serial.to_string(), id.to_string()))
            .collect()
    }

    fn serials(devices: &[Device]) -> Vec<String> {
        devices.iter().map(|d| d.serial.clone()).collect()
    }

    /// 真机现场：无线调试时同一台手机两条通道，界面显示成两台。
    #[test]
    fn parses_non_loopback_device_ips_for_lan_adb_dedupe() {
        let text = "1: lo: <LOOPBACK> mtu 65536\n    inet 127.0.0.1/8 scope host lo\n2: wlan0: <BROADCAST>\n    inet 192.168.3.123/24 brd 192.168.3.255 scope global wlan0\n3: ccmni2: <POINTOPOINT>\n    inet 10.17.109.21/8 scope global ccmni2\n";
        assert_eq!(
            parse_inet_ips(text),
            vec![
                "10.17.109.21".parse::<IpAddr>().unwrap(),
                "192.168.3.123".parse::<IpAddr>().unwrap(),
            ]
        );
        assert!(parse_inet_ips("").is_empty());
        assert!(parse_inet_ips("inet broken/24\ninet 127.0.0.1/8\n").is_empty());
    }

    #[test]
    fn same_phone_two_transports_collapses_to_one() {
        let devices = vec![
            dev("192.168.3.119:41531", "device"),
            dev(
                "adb-HUHES8F6TO5X69H6-B3IqnS._adb-tls-connect._tcp",
                "device",
            ),
        ];
        let ids = ids(&[
            ("192.168.3.119:41531", "HUHES8F6TO5X69H6"),
            (
                "adb-HUHES8F6TO5X69H6-B3IqnS._adb-tls-connect._tcp",
                "HUHES8F6TO5X69H6",
            ),
        ]);
        let out = dedupe_by_identity(devices, &ids);
        assert_eq!(serials(&out), vec!["192.168.3.119:41531"]);
    }

    /// 优先 USB：USB 那条永远最先连上，也不用担心 IP 变了。
    #[test]
    fn usb_wins_over_ip_and_mdns() {
        let devices = vec![
            dev("adb-XXX._adb-tls-connect._tcp", "device"),
            dev("192.168.3.119:41531", "device"),
            dev("a6eb08a5", "device"),
        ];
        let ids = ids(&[
            ("adb-XXX._adb-tls-connect._tcp", "SAME"),
            ("192.168.3.119:41531", "SAME"),
            ("a6eb08a5", "SAME"),
        ]);
        let out = dedupe_by_identity(devices, &ids);
        assert_eq!(serials(&out), vec!["a6eb08a5"]);
    }

    /// 两台**不同**的手机（序列号不同）不能被并掉。
    #[test]
    fn different_phones_are_kept() {
        let devices = vec![
            dev("a6eb08a5", "device"),
            dev("192.168.3.119:41531", "device"),
        ];
        let ids = ids(&[("a6eb08a5", "PAD"), ("192.168.3.119:41531", "PHONE")]);
        let out = dedupe_by_identity(devices, &ids);
        assert_eq!(out.len(), 2);
    }

    /// 问不到序列号（getprop 失败 / 设备没就绪）时原样保留 —— 宁可多一条也不能少一条。
    #[test]
    fn unknown_identity_is_never_dropped() {
        let devices = vec![
            dev("192.168.3.119:41531", "device"),
            dev("adb-XXX._adb-tls-connect._tcp", "offline"),
        ];
        let ids = ids(&[("192.168.3.119:41531", "PHONE")]);
        let out = dedupe_by_identity(devices, &ids);
        assert_eq!(out.len(), 2);
    }
}
