//! 构建期/测试期断言：两端（电脑 Rust / 安卓 Java）的协议版本号必须一致。
//!
//! ## 为什么要有这一条
//!
//! 2026-12-06 的 3.9.1 就是这样发出去的：电脑接收器早就是协议 **319**，而安卓端
//! `HFXService.VERSION_CODE` 还停在 **309**。版本判定是**严格相等**，于是 3.9.1 的
//! APK 与 3.9.1 的电脑接收器**根本连不上** —— 而现场表现（连上了、说了几句、被关掉）
//! 与「配对开关不一致」一模一样，用户照着提示去手机上点配对开关，点一万次也不会好。
//!
//! 根因不在任何一侧的实现，而在**两次独立搬迁**：安卓的 319 一直停在
//! `feature/pairing-android` 上没合进 main。这种漏合**没有编译错误、没有测试失败**，
//! 只有真机连不上才发现。所以这里把它变成一条会红的断言。
//!
//! ## 做法
//!
//! 直接读安卓源码里的那个常量，不引入 gradle 依赖、也不需要先构建 App：
//! 两个文件都在同一个仓库里，这条测试跑在 `cargo test` 里，是发布前必过的一关。
//!
//! 读不到文件时**失败而不是跳过**：这条断言存在的意义就是「漏了要红」。若将来有人
//! 只想单独构建电脑端（仓库里没有安卓目录），显式设 `HFX_SKIP_ANDROID_PARITY=1`
//! 才会降级为跳过 —— 默认口径是「必须有」。

use std::path::{Path, PathBuf};

/// 从仓库根往下找安卓那个常量文件。
fn android_hfxservice_path() -> PathBuf {
    // 测试的工作目录是 crate 根（HybridFileXfer-Receiver），仓库根在它上一层。
    Path::new("..")
        .join("HybridFileXfer-Android/app/src/main/java")
        .join("top/weixiansen574/hybridfilexfer/core/HFXService.java")
}

/// 把 `public static final int VERSION_CODE = 319;` 里的数字抠出来。
fn parse_version_code(src: &str) -> Option<i32> {
    let line = src
        .lines()
        .find(|l| l.contains("VERSION_CODE") && l.contains('=') && !l.trim_start().starts_with("//"))?;
    let after = line.split('=').nth(1)?;
    let digits: String = after
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

#[test]
fn android_protocol_version_matches_pc() {
    let path = android_hfxservice_path();
    let Ok(src) = std::fs::read_to_string(&path) else {
        if std::env::var("HFX_SKIP_ANDROID_PARITY").is_ok() {
            eprintln!("跳过：找不到 {}（HFX_SKIP_ANDROID_PARITY 已设置）", path.display());
            return;
        }
        panic!(
            "读不到安卓协议版本文件 {}。\n\n\
             这一条断言的存在意义就是「两端协议版本漏合要红」（3.9.1 事故的教训）。\n\
             若你确实只构建电脑端、仓库里没有安卓目录，请显式设置 HFX_SKIP_ANDROID_PARITY=1。",
            path.display()
        );
    };
    let android = parse_version_code(&src)
        .unwrap_or_else(|| panic!("没能从 {} 里解析出 VERSION_CODE", path.display()));
    let pc = hfx_receiver::proto::VERSION_CODE;

    assert_eq!(
        pc, android,
        "\n\n两端协议版本不一致：电脑 {} / 安卓 {}。\n\
         版本判定是严格相等，这两个数不同 = 手机与电脑**永远连不上**，\n\
         而现场表现与「配对开关不一致」完全一样（用户会照着提示去点开关，怎么点都不会好）。\n\n\
         修法：把安卓侧协议升到与电脑一致（通常意味着某个 feature 分支的记录层/握手改动\n\
         没有合进 main），然后两端一起重新发布。\n",
        pc, android
    );
}

/// 反向护栏：解析器本身必须真的读的是那个常量，不是碰巧。
#[test]
fn version_parser_reads_the_declaration() {
    let sample = "public class HFXService {\n    public static final int VERSION_CODE = 319;\n}\n";
    assert_eq!(parse_version_code(sample), Some(319));
    // 注释行不算
    let commented = "//    public static final int VERSION_CODE = 999;\n    public static final int VERSION_CODE = 319;\n";
    assert_eq!(parse_version_code(commented), Some(319));
}

/// 证明这道闸门**真的会红**：把 3.9.1 当时的两个数（电脑 319 / 安卓 309）喂进来，
/// 判据必须报不一致。
///
/// 为什么值得单独写一条：一条永远为真的断言等于没有。这一条钉住「比较本身」这件事，
/// 将来谁把上面那条改成恒真（比如两边都读同一个来源、或早退成跳过），这里会红。
#[test]
fn the_guard_would_have_caught_the_three_nine_one_accident() {
    let android_391 = "public static final int VERSION_CODE = 309;";
    let parsed = parse_version_code(android_391).expect("309 必须能解析出来");
    let pc = hfx_receiver::proto::VERSION_CODE;
    assert_ne!(
        pc, parsed,
        "3.9.1 事故的两个数（电脑 {} / 安卓 {}）居然相等了 —— 这条断言已经测不出东西了",
        pc, parsed
    );
}
