# HybridFileXfer 电脑接收器（Rust + 图形界面）

多轨快传的手机端可以把文件直接"发送到电脑"。这个接收器在电脑后台运行，负责：

1. 自动发现插在电脑上的手机（通过 adb），端口转发后连接；
2. 用 adb 拉起手机端的后台服务，**插上数据线就自动连上**；
3. 把手机发来的文件写进你设置的接收文件夹（手机界面上显示的"电脑主目录"）；
4. 拔线 / 断线后自动回去等待，下次插上继续用。

## 连接方式（自适应）

接收器按下面的顺序自动选择，不需要你手动配置：

1. **数据线（adb）**：检测到 adb 设备就端口转发并拉起手机服务；
2. **局域网发现**：手机端每 2 秒广播一次 `HFX1 <端口> <设备名>`（UDP 5741），
   电脑收到后直接连它的 IP —— 不用数据线、不用开 USB 调试、也不用输 IP；
3. **指定 IP**：`-c 192.168.1.5` 或界面里选"指定 IP"。

连上之后，手机端会把**所有可用网卡**（USB_ADB、WLAN、以太网……）都报给电脑，
电脑能连上的通道会**同时使用**：数据线和 WIFI 一起跑；
连不上的通道（比如不在同一网段）会被自动跳过，不会影响其它通道。

## 两个程序

| 程序 | 说明 |
| --- | --- |
| `HybridFileXfer-Receiver.exe` | **图形界面版（x64）**，日常使用这个：可以选文件夹、开始/停止、扫码、配对 |
| `HybridFileXfer-Receiver-cli.exe` | 命令行版（x64），适合开机脚本 / 自动化 |
| `HybridFileXfer-Receiver-arm64.exe` | 图形界面版（Windows on ARM） |
| `HybridFileXfer-Receiver-cli-arm64.exe` | 命令行版（Windows on ARM） |

> 文件名不能改：内置更新器在 ARM64 机器上先找 `-arm64` 那两个名字，找不到才回退 x64 版。

## 图形界面版

主界面是三个主标签 **接收 / 设备 / 设置**，底栏常驻 **「配对手机…」「扫码连接」** 和 **「开始接收 / 停止接收」**。

1. 双击 `HybridFileXfer-Receiver.exe`（Windows on ARM 用 `HybridFileXfer-Receiver-arm64.exe`）；
2. **接收**页「接收文件夹」点 **浏览…** 选保存位置（默认 `%USERPROFILE%\Downloads\HybridFileXfer`），**打开** 直接打开这个文件夹；
3. 点右下角 **开始接收**，状态卡片变成「已连接」就说明连上了；运行中这颗按钮变成 **停止接收**；
4. 想开机自动在后台等手机：设置 → **连接** → 勾选 **开机自动启动**（会在启动文件夹里放一个 vbs，开机后最小化运行）；
5. 广播被掐掉的网络（公司/学校、AP 隔离、多 VLAN）：点底栏 **扫码连接** 出码，手机「连接」页点「扫一扫」报到 —— 电脑拿到地址后**反向连上手机**。码 5 分钟有效、扫一次作废。

三个标签里各有什么：

| 标签 | 内容 |
| --- | --- |
| **接收** | 状态卡片（未开始接收 / 等待手机连接 / 已连接 / 正在重试）、接收文件夹（浏览 / 打开）、有新版本时的提示条 |
| **设备** | 已连接的设备（多台并列显示）、已信任的设备（配对过的指纹，可移除） |
| **设置** | 卡片内两个二级标签：**常规** = 主题（跟随系统 / 浅色 / 深色）、使用系统强调色、关闭窗口后最小化到托盘、右键「发送到」显示「发送到手机」；**连接** = 限速（MB/s，0 = 不限速）、端口（默认 5740）、连接方式（自动发现 / 指定 IP）、开机自动启动 |

> 3.9 起设置页没有「更多设置」折叠行了：原来的折叠内容按语义分进「常规 / 连接」两个二级标签，
> 窗口高度不再随展开变化，键盘 ←/→ 也能切换。源码里有钉子测试 `more_settings_fold_is_gone`。

## 命令行版

```text
HybridFileXfer-Receiver-cli.exe                自动检测 USB 手机（默认）
HybridFileXfer-Receiver-cli.exe -c 192.168.1.5  直接连接指定 IP（WIFI）
HybridFileXfer-Receiver-cli.exe -c discover     只用局域网发现（UDP 广播）
HybridFileXfer-Receiver-cli.exe -d D:\接收       设置并保存接收文件夹
HybridFileXfer-Receiver-cli.exe -s <序列号>       多台设备时只连其中一台
HybridFileXfer-Receiver-cli.exe --print-config  查看当前配置
HybridFileXfer-Receiver-cli.exe -v              输出调试信息
```

安全配对（**实验功能，默认关闭**）—— 图形界面和命令行都可以发起：

```text
图形界面：底栏点「配对手机…」（本次运行有效，不写配置）
命令行  ：HybridFileXfer-Receiver-cli.exe -c 192.168.1.5 --pair
```

- 发起之后电脑进入配对模式（180 秒等待），**两边显示同一组 6 位数字**，一致才在手机上点确认；
  不一致说明有人在中间拦截，请取消；
- `--pair` 在本次运行内一直有效：连接会每 ~20 秒重试，直到配对成功（不用反复重启）；
- 想每次连接都要认证/加密：在 `config.ini` 里设 `secure_pairing = 1`（常开，与本机配对过的设备自动认证，
  没配对过的会被明确拒绝并提示去点「配对手机…」）；
- **手机端没有这个开关**（安卓 3.9.0 包里没有配对入口），配对只能从电脑端发起；手机侧不需要任何设置；
- 协议 319 与 3.7.x（协议 309）**故意不互通**。

无界面的开机自启（如果你想连窗口都不要）：

- 双击 `install-autostart.bat`（把命令行版放进启动项，无窗口）
- 取消用 `uninstall-autostart.bat`

## 编译

需要 **Rust 1.85 或更新版本**：`Cargo.lock` 里的依赖（hashbrown 0.17 / icu_* 等）已经
用了 **edition 2024**，1.83 的 cargo 连依赖都读不进来，报的是
``feature `edition2024` is required``（看着像解析失败，其实只是工具链太旧）。
实测 1.95 可以正常编译；`build.bat` 会先自检版本并给出这句话。

双击 `build.bat`，或手动：

```bat
cargo build --release
```

产物在 `target\release\`，`build.bat` 会自动复制到本目录。

> 如果你的 `cargo` 不是 rustup 管理的（比如独立安装的旧版），
> 请把 `%USERPROFILE%\.cargo\bin` 加到 PATH，或设置 `RUSTC` 指向新版 rustc。

## config.ini

```ini
receive_dir = C:\Users\你\Downloads\HybridFileXfer   # 接收文件夹
port = 5740                                         # 控制通道端口，与手机端一致
adb =                                               # adb.exe 路径，留空自动查找
device =                                            # 只连接这台设备，留空任意
service_component = top.weixiansen574.hybridfilexfer/.ServerService
lang = zh                                           # zh / en，留空跟随系统
minimize_to_tray = 1                                # 关闭窗口时最小化到托盘
max_devices = 3                                     # 同时连接的手机上限（1-8）
sendto = 0                                          # 右键「发送到」显示「发送到手机」
speed_limit = 0                                     # 限速 MB/s，0 = 不限速
secure_pairing = 0                                  # 常开安全配对（实验），详见上面「安全配对」
theme_mode = 0                                      # 0 跟随系统 / 1 浅色 / 2 深色
use_system_accent = 0                               # 使用系统强调色
```

adb 的查找顺序：本程序目录 → `platform-tools\adb.exe` → 上一级的 `HybridFileXfer-PC\adb.exe` → PATH。
仓库里已经带了 `adb.exe`，所以一般不用管。

## 手机端需要什么

- 安装带有"发送到电脑"功能的多轨快传 APK；
- 手机打开 **USB 调试**，允许这台电脑调试（只需要一次）；
- 手机端应用里允许"所有文件访问权限"，并保持设置的 **自动连接** 开启。

| 场景 | 操作 |
| --- | --- |
| 数据线连接 | 接收器开着，插上数据线 1~2 秒自动连上 |
| 同一 WIFI | 手机保持自动连接，电脑用 `-c 手机IP` 启动命令行版 |
| 发送文件 | 手机文件管理器长按文件 → 分享/发送 → **发送到电脑**；或"用其他方式打开"里选 **发送到电脑** |

## 日志

- `receiver.log`：带时间戳的完整日志，写在 exe 同目录，方便事后排查（3.9 起界面上不再有日志面板）；
- 扫码出码时会把那次用的令牌写进日志（`扫码连接：出码 … 令牌 …`），排查「扫了没反应」用得上。

## 限制

- 接收器只做"手机 → 电脑"方向。要用双栏文件管理器（电脑 → 手机、浏览目录）继续使用原来的 Java 客户端 `HybridFileXfer-PC`。
- USB 方式依赖 adb，必须打开 USB 调试；不想开可以用同一 WIFI 的 IP 方式。
- 如果手机端只勾选了 WIFI 网卡，电脑必须能访问到该网卡的 IP 才能连上。