# 多轨快传 3.9.3：全新电脑端界面、安全配对增强、动态右键设备菜单与全架构正式版

## 版本与兼容性

| 项 | 值 |
| --- | --- |
| 项目 / 安卓版本 | **3.9.3**（versionCode **380**，versionName `3.9.3-reconnect-r31`） |
| 电脑接收器版本 | **1.8.2**（`receiver.version`，供内置更新器判定升级） |
| 协议版本 | **319**（与 3.9.0–3.9.2 / 3.8.x 相同，可与这些版本两端分别升级） |
| 不兼容 | 3.7.x（协议 309）必须与电脑端一起升级到 3.9.x |

## 3.9.3 重点更新

### 电脑端（正式版 r47）

- **新 CPUI 界面成为正式入口**：正式版程序仍为 `HybridFileXfer-Receiver.exe`，普通目录即可运行；`config.ini`、`receiver.log`、`pairing/` 与 exe 同级，采用可移植布局，不再有试用前缀或隔离 marker。
- **自定义二级右键菜单**：在资源管理器右键文件/文件夹 → **多轨快传** → 当前已连接设备名，直接发送到所选设备，不再使用 Windows 11 不级联展开的「发送到」文件夹菜单。
- **单击/多选直发**：单击设备即可直接入队，不弹设备选择窗；多选文件时 Explorer 逐文件启动的请求会在短暂静默窗口内聚合为同一设备的一个批次。
- **设备菜单动态维护**：无已连接设备时自动隐藏并写入 `LegacyDisable`；连接后自动恢复设备子菜单；旧静态/旧动态 SendTo 自有快捷方式自动清理，不碰用户自己在 SendTo 文件夹里的数据。
- **冷启动直发**：应用未运行时点击设备菜单命令，接收器自动开始接收、等待设备连接并完成发送。
- **发送进度窗与校验**：直接发送大文件时显示独立「正在发送」进度窗，完成后报告 SHA-256 与手机端一致。
- **安全配对与可信设备增强**：扫码连接、AES-256-GCM 加密记录层、可信设备移除/改用这台、后台配对保护等能力保留并加固。
- **架构补齐**：PC 正式版提供 **x64 / x86（32 位）/ ARM64** 三套 GUI 与 CLI；内置更新器按架构读取 `HybridFileXfer-Receiver.exe`、`HybridFileXfer-Receiver-x86.exe`、`HybridFileXfer-Receiver-arm64.exe`。

### 安卓端（release r31）

- 版本号 **3.9.3-reconnect-r31 / versionCode 380**，沿用正式版 3.9.1 的同一应用签名证书，可直接覆盖安装。
- 重连与连接稳定性增强；扫码配对后配对开关持久化、后台配对码通知、自动重连。
- 通知与进度窗口相关策略完善，全局传输进度/通知与主流程接线保持一致。
- 单个正式签名 APK 同时包含 **arm64-v8a / armeabi-v7a / x86 / x86_64** 四套 ABI（含 `libnative-memory.so` 与 `libandroidx.graphics.path.so`）。

## 发布文件（Release 资产）

| 文件 | 平台 / 入口 | 版本 | 大小 | SHA-256（完整） |
| --- | --- | --- | --- | --- |
| `HybridFileXfer-Receiver.exe` | Windows x64 · GUI | 1.8.2 | 10,703,872 B | `2E79B4087C16D3F3AD36C0EDC869B07D101C58BBC9047463A476C2A86A82FA08` |
| `HybridFileXfer-Receiver-cli.exe` | Windows x64 · CLI | 1.8.2 | 1,620,992 B | `AC05A9B081249B55FC812A94D7FD7443FA996DA69764180A91DBB477D5A77585` |
| `HybridFileXfer-Receiver-x86.exe` | Windows x86（32 位）· GUI | 1.8.2 | 9,125,376 B | `B6B63BD694D298617C64E457F713B286731EEE265E32347E89E1D522769E147E` |
| `HybridFileXfer-Receiver-cli-x86.exe` | Windows x86（32 位）· CLI | 1.8.2 | 1,240,576 B | `7D3D5D78D8D03D07AD70F0EE79CDB7B3163FA38A13D1858DD8AE4E20EC92B5A9` |
| `HybridFileXfer-Receiver-arm64.exe` | Windows ARM64 · GUI | 1.8.2 | 8,694,272 B | `8E93B450CDD9B0860E5E77704F9B1A5D1FAF2DCEEE46250A07E77FC98CD991CA` |
| `HybridFileXfer-Receiver-cli-arm64.exe` | Windows ARM64 · CLI | 1.8.2 | 1,436,160 B | `9297D807DBA141F3B43C06CEFEEAF730E628010E1932B4DA0ECC737DA81AA0FF` |
| `app-release.apk` | Android（四 ABI 通用） | 3.9.3（380） | 3,405,954 B | `94A934900FA22619EE6E90646D0B551A63F29672D890616F7A34D3A5AF727DAF` |
| `receiver.version` | 内置更新器版本号 | `1.8.2` | 5 B | `2B890E16822B93CA79F71138E845C25FF5054E0FD9345130495E0838301FE9DC` |

> 文件名请保持原样：x64 → 无后缀，x86 → `-x86`，ARM64 → `-arm64`；x86 不会回退到 x64，ARM64 仅在缺少 ARM64 资产时才回退 x64。

## 构建工具链

| 平台 | 工具链 / target |
| --- | --- |
| Windows x64 | Rust 1.95.0，target `x86_64-pc-windows-msvc`（正式 r47 原构建） |
| Windows x86 | Rust 1.100.0，target `i686-pc-windows-msvc`（VS2022 MSVC x86 库） |
| Windows ARM64 | Rust 1.100.0，target `aarch64-pc-windows-msvc`，Visual Studio 2022 MSVC v14.44.35207 ARM64 生成工具（`lib\arm64`、`bin\Hostx64\arm64`），`ring` 的 C 代码由 Clang 23 编译 |
| Android | JDK 17 + Android SDK / NDK 25.1.8937393，`gradlew assembleRelease --offline`，正式签名 v2 |

全部 Windows 可执行文件与 APK 由同一源码提交 `052522ba1c757531ccf717a4132894c7337d5bfe` 构建；PE 校验：x64 `0x8664`（PE32+）、x86 `0x014C`（PE32）、ARM64 `0xAA64`（PE32+）。

## 验证范围与已知限制

- **自动测试**：CPUI 可执行测试目标 **677 passed / 0 failed / 0 ignored**；核心库 **392 passed / 0 failed / 1 ignored**；rustfmt 通过。
- **PC x64 真机实测**：真实桌面右键二级菜单显示已连接设备；单击直发 44 B 校验一致；多选两份文件聚合为同一批次发送 89 B 校验一致；应用未运行时命令自动启动并发送成功；512 MB 六通道 8.8 s 完成、SHA-256 一致；独立「正在发送」进度窗显示正常。
- **PC x86**：release 构建成功，CLI 实跑输出帮助；GUI 在 64 位 Windows 上作为唯一实例独立启动并响应正常（WOW64 烟测）。**未在纯 32 位 Windows 上做完整发送链路测试。**
- **PC ARM64**：使用 MSVC ARM64 工具链交叉编译成功，PE Machine `0xAA64`、PE32+ 已核对。**本机为 x64，未在 ARM64 真机实际运行发送链路。**
- **Android**：release 构建成功且与既有正式签名产物同哈希；`apksigner verify` 通过（APK Signature Scheme v2）；四套 ABI 与原生库条目均已核对。
