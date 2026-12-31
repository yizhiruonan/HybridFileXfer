//! 二维码渲染：把「连接这台电脑」的信息编成二维码，再画成 Slint 能直接显示的位图。
//!
//! 只做两件事：编码（交给 qrcodegen 库）和上色（黑模块 + 白底 + 静区）。
//! 不生成 PNG、不依赖图形库 —— 界面那边拿 Image::from_rgba8 直接用。
//!
//! 为什么自己画而不是出 SVG：Slint 显示位图最省事，且这样整条链路（编码 → 像素）
//! 都能在单元测试里验，不用起窗口。

use qrcodegen::{QrCode, QrCodeEcc};

/// 一张画好的二维码（RGBA8，行优先）。
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// 静区（quiet zone）的模块数。规范要求至少 4，扫码器靠它把码和周围内容分开。
pub const QUIET_MODULES: u32 = 4;

/// 把一个字符串编成二维码位图。
///
/// - module_px：一个模块画多少像素（整数，避免半像素导致扫码器认不出边界）
/// - quiet_modules：静区宽度（模块数）
pub fn render(text: &str, module_px: u32, quiet_modules: u32) -> Result<Bitmap, String> {
    render_on(text, module_px, quiet_modules, [0xFF, 0xFF, 0xFF])
}

/// 同 render，但静区（也就是"底色"）可以指定颜色。
///
/// 界面那边要它和窗口背景同色 —— 白方块贴在灰底对话框里像贴纸（用户 12-04 要求）。
/// 注意：底色必须比模块亮，否则扫不出来；调用方负责挑一个够亮的颜色。
pub fn render_on(
    text: &str,
    module_px: u32,
    quiet_modules: u32,
    bg: [u8; 3],
) -> Result<Bitmap, String> {
    render_with_bg(text, module_px, quiet_modules, QrCodeEcc::Medium, bg)
}

/// 同 render，但可以指定纠错等级（测试和调试用）。
pub fn render_with(
    text: &str,
    module_px: u32,
    quiet_modules: u32,
    ecc: QrCodeEcc,
) -> Result<Bitmap, String> {
    render_with_bg(text, module_px, quiet_modules, ecc, [0xFF, 0xFF, 0xFF])
}

/// 真正的画图函数：纠错等级 + 底色都能指定。
pub fn render_with_bg(
    text: &str,
    module_px: u32,
    quiet_modules: u32,
    ecc: QrCodeEcc,
    bg: [u8; 3],
) -> Result<Bitmap, String> {
    if text.is_empty() {
        return Err("二维码内容为空".to_string());
    }
    if module_px == 0 {
        return Err("module_px 不能是 0".to_string());
    }
    let code = QrCode::encode_text(text, ecc).map_err(|e| format!("二维码编码失败：{e}"))?;
    let modules = code.size() as u32;
    let side_modules = modules + quiet_modules * 2;
    let side_px = side_modules * module_px;

    // 先整体刷成底色（静区就是这个色），再把黑模块画上去
    let mut rgba = vec![0u8; (side_px * side_px * 4) as usize];
    for px in rgba.chunks_exact_mut(4) {
        px[0] = bg[0];
        px[1] = bg[1];
        px[2] = bg[2];
        px[3] = 0xFF;
    }
    for y in 0..modules {
        for x in 0..modules {
            if !code.get_module(x as i32, y as i32) {
                continue;
            }
            let px0 = (x + quiet_modules) * module_px;
            let py0 = (y + quiet_modules) * module_px;
            for py in py0..py0 + module_px {
                for px in px0..px0 + module_px {
                    let offset = ((py * side_px + px) * 4) as usize;
                    rgba[offset] = 0;
                    rgba[offset + 1] = 0;
                    rgba[offset + 2] = 0;
                    rgba[offset + 3] = 255;
                }
            }
        }
    }
    Ok(Bitmap {
        width: side_px,
        height: side_px,
        rgba,
    })
}

// ───────────────────────── 配对令牌与连接串 ─────────────────────────

/// 令牌字符集：去掉 0/O/1/I/l 这些肉眼容易认错的，方便用户核对二维码旁边那行字。
const TOKEN_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

/// 令牌长度（8 位 ≈ 40 bit，够挡局域网里的瞎猜；反正还有 5 分钟过期）。
pub const TOKEN_LEN: usize = 8;

/// 二维码里带的连接串前缀。
pub const PAIR_SCHEME: &str = "hfx://pair";

/// 生成一枚新令牌。
///
/// 用 ring 的系统随机源（和配对握手用的是同一套，不另外引 rand crate）。
pub fn new_token() -> String {
    let rng = ring::rand::SystemRandom::new();
    let mut raw = [0u8; TOKEN_LEN];
    // 系统随机源失败的概率极低，真失败了宁可明确 panic 也不要发一枚可预测的令牌
    ring::rand::SecureRandom::fill(&rng, &mut raw).expect("系统随机源不可用");
    raw.iter()
        .map(|b| TOKEN_ALPHABET[(*b as usize) % TOKEN_ALPHABET.len()] as char)
        .collect()
}

/// 独立的 QR 认证密钥，不通过 HTTP 报到发送。
pub fn new_pairing_secret() -> [u8; 32] {
    let mut secret = [0; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut secret)
        .expect("系统随机源不可用");
    secret
}

pub fn secure_pair_url(host: std::net::Ipv4Addr, port: u16, token: &str, secret: &[u8; 32]) -> String {
    use std::fmt::Write;
    let mut url = pair_url(host, port, token);
    url.push_str("&k=");
    for byte in secret {
        write!(url, "{byte:02x}").expect("写入字符串不会失败");
    }
    url
}

/// 拼出二维码里的连接串：`hfx://pair?h=<电脑IP>&p=<端口>&t=<令牌>`。
///
/// 手机扫到它之后去 `http://h:p/qr?t=<令牌>` 报到，电脑再按报到的来源 IP 反向连手机。
pub fn pair_url(host: std::net::Ipv4Addr, port: u16, token: &str) -> String {
    format!("{PAIR_SCHEME}?h={host}&p={port}&t={token}")
}

/// 从连接串里解出来的目标。
#[derive(Debug, PartialEq, Eq)]
pub struct PairTarget {
    pub host: std::net::Ipv4Addr,
    pub port: u16,
    pub token: String,
}

/// 解析连接串（手机端扫码后走同一套规则；PC 端单测也用它验往返）。
pub fn parse_pair_url(text: &str) -> Result<PairTarget, String> {
    let rest = text
        .strip_prefix(PAIR_SCHEME)
        .ok_or("不是配对二维码")?;
    let query = rest
        .strip_prefix('?')
        .ok_or("配对串缺少参数")?;
    let mut host = None;
    let mut port = None;
    let mut token = None;
    for pair in query.split('&') {
        let (key, value) = pair
            .split_once('=')
            .ok_or("参数格式不对")?;
        match key {
            "h" => {
                host = Some(
                    value
                        .parse::<std::net::Ipv4Addr>()
                        .map_err(|_| format!("IP 不合法：{value}"))?,
                )
            }
            "p" => {
                port = Some(
                    value
                        .parse::<u16>()
                        .map_err(|_| format!("端口不合法：{value}"))?,
                )
            }
            "t" => token = Some(value.to_string()),
            _ => {}
        }
    }
    let host = host.ok_or("配对串缺少 IP")?;
    let port = port.ok_or("配对串缺少端口")?;
    let token = token.ok_or("配对串缺少令牌")?;
    if token.len() != TOKEN_LEN || !token.bytes().all(|b| TOKEN_ALPHABET.contains(&b)) {
        return Err("令牌不合法".into());
    }
    Ok(PairTarget { host, port, token })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 取某个模块中心的像素颜色（true = 黑）
    fn module_is_dark(bitmap: &Bitmap, module_px: u32, quiet: u32, x: u32, y: u32) -> bool {
        let px = (x + quiet) * module_px + module_px / 2;
        let py = (y + quiet) * module_px + module_px / 2;
        let offset = ((py * bitmap.width + px) * 4) as usize;
        bitmap.rgba[offset] == 0 && bitmap.rgba[offset + 3] == 255
    }

    #[test]
    fn bitmap_matches_symbol_and_has_a_white_quiet_zone() {
        let text = "hfx://pair?h=192.168.3.54&p=5742&t=ABCDEFGH";
        let bitmap = render(text, 6, QUIET_MODULES).unwrap();
        let code = QrCode::encode_text(text, QrCodeEcc::Medium).unwrap();
        // 连接串 40 多个字符，Medium 纠错下 qrcodegen 会自动往上挑版本。
        // 这里不写死版本，只要求位图尺寸严格等于（模块数 + 静区）* 每模块像素。
        assert!(code.size() >= 21 && code.size() % 4 == 1, "二维码边长应当是 21/25/29…");
        let expected = (code.size() as u32 + QUIET_MODULES * 2) * 6;
        assert_eq!(bitmap.width, expected);
        assert_eq!(bitmap.height, expected);
        assert_eq!(bitmap.rgba.len(), (expected * expected * 4) as usize);
        let side_px = bitmap.width;
        for px in 0..side_px {
            for (x, y) in [(px, 0u32), (px, side_px - 1), (0u32, px), (side_px - 1, px)] {
                let offset = ((y * side_px + x) * 4) as usize;
                assert_eq!(
                    &bitmap.rgba[offset..offset + 4],
                    &[255, 255, 255, 255],
                    "静区像素 ({x},{y}) 应该是纯白"
                );
            }
        }
    }

    /// 三个角上的定位图案（7×7 的「回」字）是二维码最硬的几何特征：
    /// 编码器或坐标算错，这里立刻红。
    #[test]
    fn finder_patterns_sit_in_three_corners() {
        let bitmap = render("HELLO", 4, QUIET_MODULES).unwrap();
        let modules = 21u32;
        for (x, y) in [(0u32, 0u32), (modules - 7, 0), (0, modules - 7)] {
            for i in 0..7u32 {
                assert!(
                    module_is_dark(&bitmap, 4, QUIET_MODULES, x + i, y),
                    "定位图案上边 ({},{}) 应为黑",
                    x + i,
                    y
                );
                assert!(
                    module_is_dark(&bitmap, 4, QUIET_MODULES, x, y + i),
                    "定位图案左边 ({},{}) 应为黑",
                    x,
                    y + i
                );
            }
            assert!(
                !module_is_dark(&bitmap, 4, QUIET_MODULES, x + 1, y + 1),
                "定位图案内圈 ({},{}) 应为白",
                x + 1,
                y + 1
            );
            assert!(
                module_is_dark(&bitmap, 4, QUIET_MODULES, x + 3, y + 3),
                "定位图案中心 ({},{}) 应为黑",
                x + 3,
                y + 3
            );
        }
    }

    #[test]
    fn tiny_payload_stays_version_1() {
        let code = QrCode::encode_text("HELLO", QrCodeEcc::Medium).unwrap();
        assert_eq!(code.size(), 21, "5 个字符必须落在版本 1（21×21）");
        let bitmap = render("HELLO", 3, QUIET_MODULES).unwrap();
        assert_eq!(bitmap.width, (21 + QUIET_MODULES * 2) * 3);
    }

    #[test]
    fn longer_payload_grows_the_symbol() {
        let short = QrCode::encode_text("a", QrCodeEcc::Medium).unwrap().size();
        let long = render(&"x".repeat(400), 4, QUIET_MODULES)
            .map(|b| b.width / 4 - QUIET_MODULES * 2)
            .unwrap() as i32;
        assert!(long > short, "内容变长，版本必须往上涨：{long} vs {short}");
    }

    #[test]
    fn rejects_empty_payload_and_zero_module_size() {
        assert!(render("", 4, QUIET_MODULES).is_err());
        assert!(render("HELLO", 0, QUIET_MODULES).is_err());
    }

    #[test]
    fn token_uses_the_readable_alphabet_and_is_random() {
        let a = new_token();
        let b = new_token();
        assert_eq!(a.len(), TOKEN_LEN);
        assert!(a.bytes().all(|c| TOKEN_ALPHABET.contains(&c)), "令牌只能来自可读字符集：{a}");
        assert!(!a.contains('0') && !a.contains('O') && !a.contains('1') && !a.contains('I'));
        assert_ne!(a, b, "两次生成的令牌不该一样");
    }

    #[test]
    fn pair_url_round_trips() {
        let token = new_token();
        let url = pair_url(std::net::Ipv4Addr::new(192, 168, 3, 54), 5742, &token);
        assert!(url.starts_with("hfx://pair?"));
        let target = parse_pair_url(&url).unwrap();
        assert_eq!(target.host, std::net::Ipv4Addr::new(192, 168, 3, 54));
        assert_eq!(target.port, 5742);
        assert_eq!(target.token, token);
    }

    #[test]
    fn parse_rejects_foreign_or_broken_payloads() {
        // 普通网址：不该被当成配对码
        assert!(parse_pair_url("https://example.com").is_err());
        assert!(parse_pair_url("hfx://pair").is_err());
        assert!(parse_pair_url("hfx://pair?h=999.1.1.1&p=5742&t=ABCDEFGH").is_err());
        assert!(parse_pair_url("hfx://pair?h=192.168.3.54&p=99999&t=ABCDEFGH").is_err());
        // 令牌里混进容易认错的字符（0/O）也要拒
        assert!(parse_pair_url("hfx://pair?h=192.168.3.54&p=5742&t=ABCDEFG0").is_err());
        assert!(parse_pair_url("hfx://pair?h=192.168.3.54&p=5742&t=SHORT").is_err());
    }

    /// 最硬的一条：把画出来的位图**解码回字符串**。
    ///
    /// 前面那些测试只能证明「几何形状像二维码」；只有真解码一次，才能证明这张图
    /// 拿去给手机扫是能认出来的（模块尺寸、静区、黑白极性任何一处错了这里都会红）。
    #[test]
    fn rendered_bitmap_decodes_back_to_the_same_text() {
        let text = "hfx://pair?h=192.168.3.54&p=5742&t=CHR3UCTG";
        let bitmap = render(text, 6, QUIET_MODULES).unwrap();
        let w = bitmap.width as usize;
        let h = bitmap.height as usize;
        // 取红色通道当灰度：黑模块是 0，白底是 255
        let gray: Vec<u8> = bitmap.rgba.chunks(4).map(|px| px[0]).collect();
        let mut img = rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| gray[y * w + x]);
        let grids = img.detect_grids();
        assert_eq!(grids.len(), 1, "应该正好认出一个二维码");
        let (_, content) = grids[0].decode().expect("解码失败");
        assert_eq!(content, text);
    }

    #[test]
    fn secure_qr_payload_still_decodes() {
        let text = secure_pair_url("192.168.255.254".parse().unwrap(), 65535, "CHR3UCTG", &[0xab; 32]);
        assert!(text.ends_with(&format!("&k={}", "ab".repeat(32))));
        let bitmap = render(&text, 6, QUIET_MODULES).unwrap();
        let w = bitmap.width as usize;
        let h = bitmap.height as usize;
        let mut image = rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| bitmap.rgba[(y * w + x) * 4]);
        let grids = image.detect_grids();
        assert_eq!(grids.len(), 1);
        assert_eq!(grids[0].decode().unwrap().1, text);
    }

    /// 换底色之后，静区真的变成那个颜色，而且照样能扫出来。
    ///
    /// 界面那边把底色设成对话框背景（#F0F0F0）：视觉上是融进去了，但底色一旦暗到
    /// 和模块分不开，码就废了 —— 这条测试把「还能解码」钉住。
    #[test]
    fn coloured_background_paints_the_quiet_zone_and_still_scans() {
        let text = "hfx://pair?h=192.168.3.54&p=5742&t=CHR3UCTG";
        let bg = [0xF0u8, 0xF0, 0xF0];
        let bitmap = render_on(text, 6, QUIET_MODULES, bg).unwrap();
        // 左上角一定落在静区里
        assert_eq!(&bitmap.rgba[0..3], &bg);
        // 而且整块图必须还能解回来
        let w = bitmap.width as usize;
        let h = bitmap.height as usize;
        let gray: Vec<u8> = bitmap.rgba.chunks(4).map(|px| px[0]).collect();
        let mut img = rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| gray[y * w + x]);
        let grids = img.detect_grids();
        assert_eq!(grids.len(), 1, "换底色后应该还能认出一个二维码");
        let (_, content) = grids[0].decode().expect("换底色后解码失败");
        assert_eq!(content, text);
    }
}
