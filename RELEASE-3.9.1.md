# 多轨快传 3.9.1：修复 3.9.0 相对 3.7.1 的回退 + 支持 Windows 32 位

> 3.9.0 的说明见 [RELEASE-3.9.0.md](RELEASE-3.9.0.md)，3.8.0 见 [HybridFileXfer-Receiver/RELEASE-3.8.0.md](HybridFileXfer-Receiver/RELEASE-3.8.0.md)。
>
> **3.9.0 有一个必须知道的缺陷**：它在合并时没有带上 3.7.1 已有的三个修复（见下节），相对 3.7.1 是回退。
> **3.9.1 把这几个修复补回来了，强烈建议从 3.9.0 升级。** 3.9.0 的安装包保留在原 Release，不再改动。

## 版本与协议兼容

| 项 | 值 |
|---|---|
| 项目 / 安卓版本 | **3.9.1**（versionCode **373**） |
| 电脑接收器版本 | **1.8.1**（`receiver.version`，供内置更新器判定升级） |
| 协议版本 | **319**（与 3.9.0 / 3.8.0 相同，可与 3.9.0 两端分别升级） |

- 协议仍是 **319**：3.9.1 与 3.9.0 / 3.8.0 **互通**，两端可分别升级。
- 与 **3.7.x（协议 309）不通**：跨这条线要两端一起换。

## 3.9.1 修了什么

### 1. 补回 3.9.0 遗漏的三个修复（相对 3.7.1 的回退）

3.9.0 的发布产物是从功能分支构建的，没有并入 `main` 上 3.7.1 已有的三个提交，导致：

- **传输通道共用等待预算**：一条通道首次连接失败会拖累同批其它通道（`HFXServer.java`）。
- **发送面板误报**：把「电脑连上了但通道没建起来」误报成「没连电脑」（`SendTask.java` / `ServerService.java`）。
- **越界路径可观测**：手机报来的越界路径被静默规范化到接收目录时，现在会记一行日志（原始路径 + 落点），
  方便排查「文件跑到别的目录」（`receiver.rs`）。

3.9.1 从包含这三个修复的 `main` 重新构建，全部平台一致。

### 2. 新增 Windows 32 位（x86）支持

- 新增 `HybridFileXfer-Receiver-x86.exe`（GUI）与 `HybridFileXfer-Receiver-cli-x86.exe`（CLI），
  适配仍在使用 32 位 Windows 的旧电脑。
- 顺带修了 32 位下的一个可移植性问题：窗口过程里 Win32 `LONG_PTR` 在 32 位是 `i32`、64 位是 `isize`，
  原代码硬编码 `isize`，32 位编不过；现按指针宽度取别名。

### 3. 内置更新器支持按架构选资产（含 x86）

- `x86_64` → `HybridFileXfer-Receiver.exe`
- `x86`（32 位）→ `HybridFileXfer-Receiver-x86.exe`，**不再回退 x64**（32 位系统跑不了 x64 exe）
- `aarch64` → `HybridFileXfer-Receiver-arm64.exe`（找不到时回退 x64，Windows on ARM 可用仿真）

### 4. 安卓「榨干 IO」一键开启按钮闪现修复

旧实现按 `privilege != null` 渲染，配合 30 秒权限探测缓存，探测落地前会用旧结论先渲染一次，
表现为点「榨干 IO」时闪一下「用 ROOT 一键开启」再消失。现在：

- 「一键开启」只出现在**点「确定」之后的子窗口**里；确定前、探测中、无权限、等待授权、取消/重建一律不渲染。
- 点确定仍只自动尝试一次；子窗口里的「一键开启」按条补开、同一条只补一次。
- 视觉层级：确定 = 主色蓝按钮；稍后 / 不再提示 = 灰色次级。

## 发布文件（Release 资产）

| 文件 | 平台 / 入口 | 版本 | 大小 | SHA-256（完整） |
|---|---|---|---|---|
| `HybridFileXfer-Receiver.exe` | Windows x64 · GUI | 1.8.1 | 19,370,496 B | `26928937B6F6EC84E52E2AB372DF39FFEA131807565EAAE5190E537E13C535A1` |
| `HybridFileXfer-Receiver-cli.exe` | Windows x64 · 命令行 | 1.8.1 | 1,559,040 B | `2CC436770067D4D8CEBBDB725EC0C398373981C2DBAC65222FBACCF7F5A6569F` |
| `HybridFileXfer-Receiver-x86.exe` | Windows x86（32 位）· GUI | 1.8.1 | 16,291,328 B | `C2E28CB4EBBC75703BD84FB3C15CFEEB8EEE8D098F067B0CC45900ED82AD79A5` |
| `HybridFileXfer-Receiver-cli-x86.exe` | Windows x86（32 位）· 命令行 | 1.8.1 | 1,161,216 B | `3F8F86E1944D3F0385C97BA2D68940196DF8AD1479DCA225D3BDE93E1E2CE537` |
| `HybridFileXfer-Receiver-arm64.exe` | Windows ARM64 · GUI | 1.8.1 | 14,606,848 B | `32C15C502AD5223B8D4E46EE5C9EBED0005D0ACCEFB9553B53EFB1038F1F1B79` |
| `HybridFileXfer-Receiver-cli-arm64.exe` | Windows ARM64 · 命令行 | 1.8.1 | 1,227,264 B | `81436A6AB1CC0AC1D5912B941FA4C6DD720A4E694C510AAFB26CF755DB97B536` |
| `app-release.apk` | Android（arm64-v8a / armeabi-v7a / x86 / x86_64） | 3.9.1（373） | 3,371,067 B | `0C59495501585D8C189757E671A5A6087B495317B47E31BCAC11477CF23F2FF0` |
| `receiver.version` | 内置更新器版本号 | `1.8.1` | 5 B | `A580A789F915DFFAA40B58CE5FA3CAF74103981E0DE681D68CD66C1A064475CA` |

> 全部资产由**同一个最终 `main` commit** 构建，版本一致，不可混用 3.9.0 的安装包。

### 构建工具链

| 平台 | 工具链 / target |
|---|---|
| Windows x64 | Rust **1.95.0** stable-msvc，target `x86_64-pc-windows-msvc` |
| Windows x86 | Rust **1.95.0** stable-msvc，target `i686-pc-windows-msvc`（VS2022 x86 工具链） |
| Windows ARM64 | rustup stable（rustc **1.100.0**），target `aarch64-pc-windows-gnullvm`，链接器 llvm-mingw |
| Android | JDK 17 + Android SDK build-tools 37.0.0，`gradlew :app:assembleRelease` |

## 界面截图（3.9.1 构建实拍）

下面几张与 README 用的是同一批，均已去掉窗口阴影、手机状态栏，以及任何内网地址 / 设备串号 / 用户目录：

> 主页与「榨干 IO」确认框取自 **3.9.1（versionCode 373）** 构建；双窗口与进度条两张取自同一条功能线（3.9.0 → 3.9.1 这两个界面没有改动，画面上也不显示版本号），电脑端进度窗口同理（1.8.0 → 1.8.1 无界面改动）。

| 图 | 说明 |
| --- | --- |
| [docs/android-theme-light.png](docs/android-theme-light.png) / [docs/android-theme-dark.png](docs/android-theme-dark.png) | 手机主页 · 浅色 / 深色 |
| [docs/android-dual-window.png](docs/android-dual-window.png) | 「传输文件」双窗口：左手机、右电脑 |
| [docs/android-boost-dialog.png](docs/android-boost-dialog.png) | 「榨干 IO」确认框（未点确定，不动系统状态） |
| [docs/android-progress.png](docs/android-progress.png) | 传输中：总进度 + 每条通道速度 |
| [docs/pc-progress-collapsed.png](docs/pc-progress-collapsed.png) / [docs/pc-progress-expanded.png](docs/pc-progress-expanded.png) | 电脑端传输窗口 · 收起 / 展开详情（同一进度状态） |

## 已知限制

- **x86 版内置自动更新器需 3.9.1 的更新器才正确**：3.9.0 及更早的更新器没有 x86 分支，会把 x64 版当更新下载。
  用 3.9.1 的 x86 包即可正常按架构更新；如从更早版本手动换到 x86，请手动下载对应文件。
- 扫码连接、安全、设置页二级标签等 3.9.0 的新功能与行为不变，详见 [RELEASE-3.9.0.md](RELEASE-3.9.0.md)。
