# 多轨快传 3.9.0 全量测试记录

被测包（12-05 13:5x 打包，提交 `be00fb2`）：

| 项 | 值 |
|---|---|
| 电脑端 | `多轨快传-3.9.0-电脑.exe` 19,227,648 B / `617C7C0CF95BB787` |
| 手机端 | `多轨快传-3.9.0-手机.apk` `8C14794E64EC1F94`（本轮未重新编译，与 12-04 同一份） |
| 说明 | `RELEASE-3.9.0.md` `3BC67B602848D6A2` |
| 压缩包 | `多轨快传-3.9.0.zip` 11,455,659 B |

运行环境：Windows 桌面端 + 小米平板 7 Pro（`a6eb08a5`，USB 连接），
电脑局域网 `192.168.3.54`，测试目录 `C:\Users\nil\Desktop\hfx-rc-run\test-tmp`。

## 〇、15:2x 追加：无线调试 + 第二台手机（Redmi K70 Ultra）

| 项 | 结果 |
|---|---|
| `adb pair 192.168.3.119:36307 562535` | ✅ `Successfully paired to ... [guid=adb-HUHES8F6TO5X69H6-B3IqnS]` |
| `adb connect 192.168.3.119:41531` | ✅ connected（三台设备并列） |
| 手机端 App | 原来是 3.8.0（versionCode 370），`adb install -r` 升到 **3.9.0** ✅ |

### 发现并修掉的真 bug：一台手机显示成两台

无线调试下同一台手机会同时列两条 adb 通道：

```
192.168.3.119:41531                                ← adb connect 建的
adb-HUHES8F6TO5X69H6-B3IqnS._adb-tls-connect._tcp  ← mDNS 自动发现的
```

两条都是 `device` 状态，程序按 serial 当设备，于是**同一台手机连了两次**，
界面「已连接的设备」显示 **3 台**（平板 1 + 手机 2），多出来的那台永远停在「等待连接」。

改法：`adb.rs` 里按 `ro.serialno`（物理序列号，换通道不变）归并，一台设备只留一条，
优先 USB > `IP:端口` > mDNS 名。问不到序列号的设备**原样保留**（宁可多一条，不能少一条）。

4 个单元测试（`adb::dedupe_tests`）：同机两通道并成一条 / USB 优先 / 不同手机不并 / 未知身份不丢。
**改坏验证**：把 `if best.is_empty()` 改成 `if true` → 2 个用例转红（`same_phone_two_transports_collapses_to_one`、
`usb_wins_over_ip_and_mdns`），还原后 6/6 绿，全量 `cargo test` **208 passed**。

实测：改之前「已连接的设备 3 台」，改之后 **2 台**，log 里只有一条
`开始连接设备 192.168.3.119:41531` / `检测到手机 192.168.3.119:41531`。

### 配对实测（Redmi K70 Ultra，走 A 方案：电脑端配对）

| 项 | 结果 |
|---|---|
| 点「配对手机…」→ 手机端确认 | ✅ **成功** |
| 配对码一致性 | ✅ 电脑日志 `配对码 717722`，与手机端显示的数字一致后手机才确认 |
| 信任表 | ✅ `已与「2407FRK8EC」配对（指纹 a7a7c4d103f28575b72e04c9f1a53899）`，界面「已信任的设备 1 台 2407FRK8EC a7a7c4d1 2026-12-05 15:31」 |
| 加密通道 | ✅ `控制通道已加密（AES-256-GCM 记录层，cid=0xFF）` |
| 再连接（只认证，不再要人工确认） | ✅ `配对码 730422` + `安全配对：已连接「2407FRK8EC」` → `已连接，通道： wlan0, wlan0#2, wlan0#3, wlan0#4` |
| 双设备并列 | ✅ 设备页「已连接的设备 2 台」：Redmi K70 Ultra（已连接 · 0 B，wlan0×4）+ Xiaomi Pad 7 Pro |

### ⚠ 待确认：平板上没有「配对与加密」开关（看起来是真缺口）

配完手机之后，平板这条会话被拦下了：

```
[W] 手机没有进入配对（它的「配对与加密」开关多半是关的） a6eb08a5
```

但我在平板的 3.9.0 App 里**翻遍了「连接」「设置」两页，没有这个开关**（只有 USB/WLAN 各通道开关、限速、扫码连接）。
查源码也对得上：`PairingManager` / `PairHandshake.respond` 在 Android 侧**没有调用方**，
`HFXServer` 里也没有任何 `pairing` 字样 —— 也就是手机端还没接上配对协议。

所以一旦电脑点过「配对手机…」（进程内 `set_enabled(true)` 粘住），平板就连不上了。
现在的出路只有两条：重启电脑端 App，或者给平板也装一份支持配对的版本。

### 卡住：手机连上后立刻被「配对」拒掉

```
[I] 已连接，通道： USB_ADB, USB_ADB#2, wlan0, wlan0#2, wlan0#3, wlan0#4
[W] 对端要求配对，本端未开启配对 192.168.3.119:41531: 该设备已开启「配对与加密」，
    本端未开启配对，连接被拒绝。
```

这是**设计如此**：K70 Ultra 上开着「配对与加密（实验）」，电脑端 `secure_pairing = 0`。
两条路 —— 电脑端配对一次，或关掉手机那个开关。⬜ 待定

## 一、自动化测试

| # | 项 | 命令 | 结果 |
|---|---|---|---|
| 1 | Rust 单元 / 集成测试 | `cargo test` | ✅ **204 passed / 0 failed / 1 ignored**（16.36 s） |
| 2 | Android 单元测试 | `:app:testDebugUnitTest` | ✅ **36 passed / 0 failed**（BUILD SUCCESSFUL 22 s） |

Android 细分：`PairCryptoTest` 8、`PairHandshakeTest` 5、`PairingManagerTest` 2、
`PairTrustTest` 8、`PairWireTest` 12、`ExampleUnitTest` 1。

## 二、功能（单设备，本轮实测）

| # | 项 | 做法 | 结果 |
|---|---|---|---|
| 3 | adb 连接 | 点「开始接收」 | ✅ 6 条通道 `USB_ADB, USB_ADB#2, wlan0, wlan0#2, wlan0#3, wlan0#4` |
| 4 | 手机 → 电脑 | 平板上双栏「传输文件」，长按 `hfx-390-test.bin` → 复制 → | ✅ 电脑端 `hfx-390-test.bin` 65,536 B，md5 两边都是 `876f6cb4532183f2d0083bb1cbf73118` |
| 5 | 电脑 → 手机 | 长按电脑侧 `hfxbig.bin`（200 MB）→ ← 复制 | ✅ 平板 `/sdcard/Documents/hfxbig.bin` 209,715,200 B，md5 两边都是 `3566de3a97906edb98d004d6b947ae9b` |
| 6 | 窗口拉伸 | 真实鼠标拖边框（窗口置顶） | ✅ 往外 536→736、往里停在 470；拉高到 796×446 卡片不被拉长 |
| 7 | 页高跟随内容 | 切到「设备」页 | ✅ 窗口 286 → 447（内容变高，窗口跟着长） |

## 二·补、停止/重启接收、扫码窗口外观（本轮实测）

| # | 项 | 做法 | 结果 |
|---|---|---|---|
| 7a | 停止接收 | 点右下「停止接收」 | ✅ 按钮变回「开始接收」，「已连接」卡片消失 |
| 7b | 重新开始接收 | 再点「开始接收」 | ✅ 6 条通道重新建立，计数从 64 KB 起（上一步传的那个文件） |
| 7c | 扫码连接窗口 | 点「扫码连接」 | ✅ 窗口标题「扫码连接」，QR + 「用手机扫这个码」 + 关闭 |
| 7d | 接缝（逐行取像素） | PrintWindow 抓整窗后扫第 0–39 行 | ✅ y=1..39 **全是 #F0F0F0**；改之前 y=31 是 #E4E4E4 那条线，现在没了 |
| 7e | 标题栏同色 | 同上，取标题栏一格 | ✅ #F0F0F0，与正文一致 |

## 三、待测（需要第二台设备 / 需要人工扫码）

| # | 项 | 为什么还没测 |
|---|---|---|
| 8 | 双机同传（两台同时连、并发传） | ⬜ **设备已就位**（平板 USB + K70 无线），可直接测 |
| 9 | 扫码配对（本轮包） | ⬜ 上一版 12-05 13:03 扫过；这版改过对话框边框和标题栏，需要再扫一次 |
| 10 | 局域网扫码（没有 adb 时走广播 + 报到） | ⬜ 需要拔掉 USB 或第二台手机走 Wi-Fi |
| 11 | 取消接收 / 取消发送 交互 | ⬜ 需要一台设备在传的过程中点取消 |
| 12 | 断点续传（`.hfxpart`） | ⬜ 大文件中途断开，需要人工断线 |
| 13 | 界面卡顿 ≤ 1 帧（UI 线程 2561 ms 那次） | ⬜ 需要两台设备同时传，抓 16 ms tick 的掉帧数 |

## 三·补、15:5x 状态：配对门禁改动未验证（**测试当前是红的**）

点过「配对手机…」之后，进程内 `pairing::set_enabled(true)` 一直粘着，`gate()` 把它当成
"本端开着配对"，于是没接配对协议的小米平板被一起拒掉。改法是新增
`wire::request_user_pairing()`，`gate()` 只认用户显式要求过的配对。

改动已落盘，但**编译验证没做完**，`cargo test --lib` 有 5 个会话用例红：

- `pairing_on_makes_the_whole_session_encrypted`
- `pairing_mode_stays_on_across_retries`
- `first_pairing_reports_the_six_digit_code_before_confirm`
- `every_channel_header_goes_out_before_the_first_reply`
- `without_pairing_mode_an_unknown_phone_is_aborted`

原因：`session::secure_session_e2e` 的 `PairingOn` 夹具（`session.rs` ~6388 行）只调
`set_enabled_for_test(true)`，缺一句 `request_user_pairing()`。⬜ 待修

**在这个全绿之前，上面 §三 的待测项与发布都要等。**

## 四、这轮顺手确认的历史问题

- 12-04 修的「没有 adb 设备时 PC 不建会话、扫码报到白报」：本轮 adb 在位，仍走 6 通道，没退化成 `__lan__` 会话 ✅
- 12-05 修的窗口/标题栏：见上表 6、7 ✅
