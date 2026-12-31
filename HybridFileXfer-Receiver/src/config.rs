//! Persistent configuration stored next to the executable (`config.ini`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::i18n::Lang;

pub const DEFAULT_PORT: u16 = 5740;
pub const DEFAULT_COMPONENT: &str = "top.weixiansen574.hybridfilexfer/.ServerService";
const FILE_NAME: &str = "config.ini";

#[derive(Clone, Debug)]
pub struct Config {
    /// Folder that received files are written to (also reported to the phone as
    /// the remote "home directory").
    pub receive_dir: PathBuf,
    pub port: u16,
    /// Path of adb.exe, `None` means auto detect.
    pub adb_path: Option<PathBuf>,
    /// Only connect to this device serial, `None` means "the only / first one".
    pub device: Option<String>,
    /// Component started on the phone so that it starts listening for us.
    pub service_component: String,
    pub lang: Option<Lang>,
    /// 关闭窗口时是否最小化到系统托盘（后台继续等待连接）
    pub minimize_to_tray: bool,
    /// 同时连接的手机数量上限（多设备）
    pub max_devices: usize,
    /// 是否在右键「发送到」菜单里放一个「发送到手机」快捷方式
    pub sendto: bool,
    /// 电脑全部会话的聚合限速（MB/s），0 = 不限速；不发给手机。
    pub speed_limit_mb: u32,
    /// 各设备单独同步的限速（MB/s）。显式 0 与未配置不同。
    pub device_speed_limits: BTreeMap<String, u32>,
    /// 安全配对（PAIR）总开关，默认**关闭**。
    ///
    /// 关闭时（默认）握手与**同为 319** 的对端逐字节一致：不插 PAIR 消息、不加密。
    /// 与 3.7.1（309）相比结构与字段次序完全相同，**只有版本字段从 309 变成 319** ——
    /// 而版本判定是严格相等，所以 309 与 319 **不会**互通（有意打断，见 proto::VERSION_CODE），
    /// 发版说明里必须写明这一条。
    /// 这样任何一个 KAT 不过、或真机上出现回归，改这一行就能整条链路退回明文，
    /// 不用回滚代码。打开后要求两端都是 319 且都开着，否则按版本不匹配拒绝
    /// （见 _worklog/dev-docs/PAIRING-PLAN.md 的 §6 兼容矩阵）。
    /// **3.8.0 的配对是实验功能**：电脑端目前只有命令行 `--pair` 能发起，图形界面版
    /// 没有「配对手机」按钮 —— 只打开手机端开关、坐等电脑弹窗是等不到的。
    pub secure_pairing: bool,
    /// 独立传输窗口上次被用户拖到的位置（物理像素，窗口左上角）。
    /// None = 还没摆过 / 用户没拖过，第一次出现时自己贴到工作区右下角。
    /// 两个坐标都必须有：文件被手改坏、只剩半行时当作没存过。
    pub xfer_win_pos: Option<(i32, i32)>,
    /// 界面明暗：0 跟随系统 / 1 浅色 / 2 深色（和手机端一个说法，存文件所以冷启动不闪）
    pub theme_mode: u8,
    /// 使用 Windows 系统强调色（设置里的「使用系统强调色」），默认**关**。
    ///
    /// 默认关的理由和手机端的动态取色一致：开着它，同一台机器、同一份日志，
    /// 用户改一下强调色界面就不一样，别人收到的 bug 截图复现不出来。
    /// 想用的人自己去设置里打开。
    pub use_system_accent: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            receive_dir: default_receive_dir(),
            port: DEFAULT_PORT,
            adb_path: None,
            device: None,
            service_component: DEFAULT_COMPONENT.to_string(),
            lang: None,
            minimize_to_tray: true,
            max_devices: 3,
            sendto: false,
            speed_limit_mb: 0,
            device_speed_limits: BTreeMap::new(),
            // 默认关闭：这个开关是新协议的"安全绳"，不许默认打开。
            secure_pairing: false,
            xfer_win_pos: None,
            // 默认跟随系统：老用户升级后看到的就是系统该有的样子，不用重新选一遍
            theme_mode: 0,
            // 默认关：界面主色保持品牌蓝，谁想要跟着系统变谁自己开
            use_system_accent: false,
        }
    }
}

pub fn default_receive_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    match home {
        Some(home) => home.join("Downloads").join("HybridFileXfer"),
        None => PathBuf::from("HybridFileXfer"),
    }
}

pub fn config_path(exe_dir: &Path) -> PathBuf {
    exe_dir.join(FILE_NAME)
}

impl Config {
    pub fn load(path: &Path) -> Config {
        let mut cfg = Config::default();
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(_) => return cfg,
        };
        // 传输窗口的坐标分两个键存，两行都读到才算数
        let mut win_x: Option<i32> = None;
        let mut win_y: Option<i32> = None;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            match key.as_str() {
                "receive_dir" | "receive-dir" | "home_dir" => {
                    if !value.is_empty() {
                        cfg.receive_dir = PathBuf::from(value);
                    }
                }
                "port" => {
                    if let Ok(port) = value.parse::<u16>() {
                        cfg.port = port;
                    }
                }
                "adb" | "adb_path" => {
                    cfg.adb_path = if value.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(value))
                    }
                }
                "device" | "serial" => {
                    cfg.device = if value.is_empty() {
                        None
                    } else {
                        Some(value.to_string())
                    }
                }
                "service_component" | "component" => {
                    if !value.is_empty() {
                        cfg.service_component = value.to_string();
                    }
                }
                "lang" | "language" => {
                    cfg.lang = match value.to_ascii_lowercase().as_str() {
                        "zh" | "zh-cn" | "cn" | "chinese" => Some(Lang::Zh),
                        "en" | "english" => Some(Lang::En),
                        _ => None,
                    };
                }
                "max_devices" | "devices" => {
                    if let Ok(count) = value.parse::<usize>() {
                        cfg.max_devices = count.clamp(1, 8);
                    }
                }
                "minimize_to_tray" | "tray" => {
                    cfg.minimize_to_tray = !(value == "0" || value.eq_ignore_ascii_case("false"));
                }
                "sendto" | "send_to" => {
                    cfg.sendto = !(value == "0" || value.eq_ignore_ascii_case("false"));
                }
                // 上限给到 1000：和手机端 Config.setSpeedLimit 的钳制范围一致。
                // 0 = 不限速；解析不了就保持默认（不限速），不要让一个手滑的字符堵死传输。
                "speed_limit" | "speed_limit_mb" | "limit" => {
                    if let Ok(mb) = value.parse::<u32>() {
                        cfg.speed_limit_mb = mb.min(1000);
                    }
                }
                "device_speed_limit" => {
                    if let Some((device, mb)) = value.rsplit_once(',') {
                        let device = device.trim();
                        if !device.is_empty() {
                            if let Ok(mb) = mb.trim().parse::<u32>() {
                                cfg.device_speed_limits.insert(device.to_owned(), mb.min(1000));
                            }
                        }
                    }
                }
                // 1 = 打开（默认关闭）。写法与 minimize_to_tray / sendto 一致，
                // 免得同一份文件里出现两种布尔解析规则。
                "secure_pairing" | "pairing" => {
                    cfg.secure_pairing = !(value == "0" || value.eq_ignore_ascii_case("false"));
                }
                // 明暗 / 风格：越界一律钳回 0，别让一个手改坏的数字把界面弄成空白
                "theme_mode" | "dark_mode" => {
                    cfg.theme_mode = match value.parse::<u8>() {
                        Ok(m) if m <= 2 => m,
                        _ => 0,
                    };
                }
                // 1 = 打开（默认关闭），写法与 minimize_to_tray / sendto 一致
                "use_system_accent" | "system_accent" => {
                    cfg.use_system_accent = !(value == "0" || value.eq_ignore_ascii_case("false"));
                }
                "xfer_win_x" => {
                    win_x = value.parse::<i32>().ok();
                }
                "xfer_win_y" => {
                    win_y = value.parse::<i32>().ok();
                }
                _ => {}
            }
        }
        if let (Some(x), Some(y)) = (win_x, win_y) {
            cfg.xfer_win_pos = Some((x, y));
        }
        cfg
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let mut text = format!(
            "# HybridFileXfer 接收器配置 / receiver settings\n\
             # 接收文件保存的文件夹（也是手机上显示的电脑主目录）\n\
             receive_dir = {}\n\
             # 控制通道端口，需与手机端一致\n\
             port = {}\n\
             # adb 路径，留空自动查找（程序目录、HybridFileXfer-PC 目录、PATH）\n\
             adb = {}\n\
             # 只连接指定设备序列号，留空表示任意一台\n\
             device = {}\n\
             # 在手机上启动的组件（接收服务）\n\
             service_component = {}\n\
             # zh / en，留空跟随系统\n\
             lang = {}\n\
             # 关闭窗口时最小化到托盘（1 开启 / 0 关闭）\n\
             minimize_to_tray = {}\n\
             # 同时连接的手机数量上限（1-8）\n\
             max_devices = {}\n\
             # 右键「发送到」菜单里显示「发送到手机」（1 显示 / 0 不显示）\n\
             sendto = {}\n\
             # 电脑聚合限速（MB/s，0 = 不限速）；不发给手机。\n\
             speed_limit = {}\n\
             # 独立传输窗口上次的位置（物理像素，窗口左上角；留空 = 自动贴工作区右下角）\n\
             # 用户拖过就记住；拔掉副屏 / 改分辨率后位置落到屏幕外会自动回落右下角\n\
             xfer_win_x = {}\n\
             xfer_win_y = {}\n\
             # 安全配对（1 开启 / 0 关闭，默认 0 = 与 3.7.x 行为一致）。开启要求两端都支持配对。\n\
             # 开启后「每次连接都允许配对新设备」（与命令行 --pair 的粘性语义相同）：\n\
             #   * 已配对过的设备：每次连接都走认证（2 秒级，无需人工比对，通道加密）；\n\
             #   * 没配对过的设备：**明确报错**并提示在电脑端点「配对手机…」（不会静默重试）；\n\
             #   * 手机上没开「配对与加密」时：按明文老路径连接，不受影响。\n\
             # 只想临时配一台、不想常开这个开关：用界面上的「配对手机…」按钮（它不写配置）。\n\
             secure_pairing = {}\n\
             # 界面明暗：0 跟随系统 / 1 浅色 / 2 深色\n\
             theme_mode = {}\n\
             # 使用系统强调色（1 开启 / 0 关闭）。开启后主按钮/选中/进度条跟随\n\
             # Windows「个性化 → 颜色」里的强调色；默认关\n\
             use_system_accent = {}\n\
",
            self.receive_dir.display(),
            self.port,
            self.adb_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            self.device.clone().unwrap_or_default(),
            self.service_component,
            match self.lang {
                Some(Lang::Zh) => "zh",
                Some(Lang::En) => "en",
                None => "",
            },
            if self.minimize_to_tray { "1" } else { "0" },
            self.max_devices,
            if self.sendto { "1" } else { "0" },
            self.speed_limit_mb,
            self.xfer_win_pos
                .map(|(x, _)| x.to_string())
                .unwrap_or_default(),
            self.xfer_win_pos
                .map(|(_, y)| y.to_string())
                .unwrap_or_default(),
            if self.secure_pairing { "1" } else { "0" },
            self.theme_mode,
            if self.use_system_accent { "1" } else { "0" }
        );
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if !self.device_speed_limits.is_empty() {
            text.push_str("# 单设备同步限速：设备键,MB/s（0 = 不限速）\n");
            for (key, mb) in &self.device_speed_limits {
                if !key.is_empty() && !key.contains(['\r', '\n']) {
                    let _ = writeln!(text, "device_speed_limit = {key},{}", (*mb).min(1000));
                }
            }
        }
        fs::write(path, text)
    }

    pub fn describe(&self) -> String {
        format!(
            "receive_dir = {}\nport = {}\nadb = {}\ndevice = {}\nservice_component = {}\n",
            self.receive_dir.display(),
            self.port,
            self.adb_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(auto)".to_string()),
            self.device.clone().unwrap_or_else(|| "(any)".to_string()),
            self.service_component
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_and_per_device_limits_round_trip_separately() {
        let dir = std::env::temp_dir().join(format!("hfx-device-limits-{}", std::process::id()));
        let path = dir.join("config.ini");
        let cfg = Config {
            speed_limit_mb: 25,
            device_speed_limits: [
                ("ADB-Serial".to_string(), 0),
                ("192.168.3.123:5740".to_string(), 15),
            ]
            .into(),
            ..Config::default()
        };
        cfg.save(&path).unwrap();
        let loaded = Config::load(&path);
        assert_eq!(loaded.speed_limit_mb, 25);
        assert_eq!(loaded.device_speed_limits, cfg.device_speed_limits);
        let _ = fs::remove_file(path);
        let _ = fs::remove_dir(dir);
    }
}
