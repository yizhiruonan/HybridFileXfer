//! 系统强调色（设置里的「使用系统强调色」）。
//!
//! 为什么是"强调色"而不是"动态取色"：桌面没有"取壁纸主色"这个能力，能取到的就是
//! Windows 个性化里那个强调色。界面文案因此写「使用系统强调色」，不写「动态取色」。
//!
//! 两个注册表值**语义不同，不能混用**（实测本机两个都指向同一个颜色，所以更要写清楚）：
//!   · HKCU\...\Explorer\Accent\AccentColorMenu —— DWORD，**ABGR**，a=FF，就是用户在
//!     「设置 → 个性化 → 颜色」里选的那个强调色（菜单/选中态用的那个）。**优先用这个。**
//!   · HKCU\...\DWM\ColorizationColor —— DWORD，**ARGB**，a 不是 FF（DWM 着色强度），
//!     它是"标题栏着色"，不是强调色。只在第一个值读不到时兜底，且丢掉 alpha。
//!
//! 护栏为什么必须有：强调色是**任意颜色**，用户选了浅黄/浅绿，白字直接不可读。
//! 所以取到色之后要算 WCAG 对比度，不到 4.5:1 就**只往深里调**（往浅里调会让白字更糟），
//! 调到刚好达标为止；原始色、最终色、实测对比度全部写进日志 —— 否则以后没人说得清
//! 界面上那个蓝是哪来的。

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

/// 白字压在强调色上，至少要有这么多对比度（WCAG AA 正文标准）
pub const MIN_CONTRAST: f64 = 4.5;

/// 主按钮/进度条用的强调色（白字）
pub type Rgb = (u8, u8, u8);

/// 读到的强调色 + 它的来源，方便日志里写清"这个颜色是从哪个值来的"
pub struct Reading {
    pub rgb: Rgb,
    /// "AccentColorMenu" / "ColorizationColor"
    pub source: &'static str,
    /// 两个注册表值的原始 DWORD，日志里一起打，方便对账
    pub raw_accent_menu: Option<u32>,
    pub raw_colorization: Option<u32>,
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn read_dword(key: &str, value: &str) -> Option<u32> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let k = wide(key);
    let v = wide(value);
    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut data as *mut u32 as *mut _,
            &mut size,
        )
    };
    if rc == 0 && size == 4 {
        Some(data)
    } else {
        None
    }
}

/// 读系统强调色。两个值都读出来放进 Reading（日志要对照），实际用哪个见 source。
pub fn read_system_accent() -> Option<Reading> {
    #[cfg(windows)]
    {
        const ACCENT_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Accent";
        const DWM_KEY: &str = "Software\\Microsoft\\Windows\\DWM";
        let menu = read_dword(ACCENT_KEY, "AccentColorMenu");
        let dwm = read_dword(DWM_KEY, "ColorizationColor");
        // ABGR：低字节是 R
        if let Some(v) = menu {
            let rgb = (
                (v & 0xFF) as u8,
                ((v >> 8) & 0xFF) as u8,
                ((v >> 16) & 0xFF) as u8,
            );
            return Some(Reading {
                rgb,
                source: "AccentColorMenu",
                raw_accent_menu: menu,
                raw_colorization: dwm,
            });
        }
        // ARGB 兜底：高字节是 alpha，这里丢掉
        if let Some(v) = dwm {
            let rgb = (
                ((v >> 16) & 0xFF) as u8,
                ((v >> 8) & 0xFF) as u8,
                (v & 0xFF) as u8,
            );
            return Some(Reading {
                rgb,
                source: "ColorizationColor",
                raw_accent_menu: menu,
                raw_colorization: dwm,
            });
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn channel_linear(c: u8) -> f64 {
    let s = c as f64 / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 相对亮度
pub fn luminance(c: Rgb) -> f64 {
    0.2126 * channel_linear(c.0) + 0.7152 * channel_linear(c.1) + 0.0722 * channel_linear(c.2)
}

/// WCAG 对比度（1..21）
pub fn contrast(a: Rgb, b: Rgb) -> f64 {
    let la = luminance(a);
    let lb = luminance(b);
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn mix_toward_black(c: Rgb, t: f64) -> Rgb {
    let f = |v: u8| (v as f64 * (1.0 - t)).round().clamp(0.0, 255.0) as u8;
    (f(c.0), f(c.1), f(c.2))
}

fn mix_toward_white(c: Rgb, t: f64) -> Rgb {
    let f = |v: u8| (v as f64 + (255.0 - v as f64) * t).round().clamp(0.0, 255.0) as u8;
    (f(c.0), f(c.1), f(c.2))
}

/// 对比度护栏：把颜色往深里调，直到白字对它的对比度 >= min。
///
/// 为什么要二分：直接乘个系数会调过头（本来只差一点点的色被压成黑），二分能找到
/// **刚好达标**的那一档，界面上的颜色和用户选的差别最小。
/// 返回 (最终颜色, 最终对比度, 是否调过)。
pub fn fit_for_white_text(c: Rgb, min: f64) -> (Rgb, f64, bool) {
    const WHITE: Rgb = (255, 255, 255);
    let start = contrast(c, WHITE);
    if start >= min {
        return (c, start, false);
    }
    // t=1 是纯黑，对比度 21:1，一定达标
    let mut lo = 0.0f64;
    let mut hi = 1.0f64;
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if contrast(mix_toward_black(c, mid), WHITE) >= min {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let out = mix_toward_black(c, hi);
    (out, contrast(out, WHITE), true)
}

/// 悬停/按下态：在已经达标的颜色上**往浅里提一档**（Fluent 的按钮 hover 就是变亮），
/// 提完还要再过一遍护栏，避免提亮之后白字又不达标。
pub fn hover_of(c: Rgb) -> (Rgb, f64) {
    let light = mix_toward_white(c, 0.12);
    let (out, ct, _) = fit_for_white_text(light, MIN_CONTRAST);
    (out, ct)
}

/// 把 ColorizationColor 的原始 DWORD（ARGB）解成 RGB，只给日志对账用
pub fn dwm_rgb(raw: u32) -> Rgb {
    (
        ((raw >> 16) & 0xFF) as u8,
        ((raw >> 8) & 0xFF) as u8,
        (raw & 0xFF) as u8,
    )
}

/// #RRGGBB，日志用
pub fn hex(c: Rgb) -> String {
    format!("#{:02X}{:02X}{:02X}", c.0, c.1, c.2)
}

// ---------------- 改色不重启 ----------------
//
// DWM 在用户改「个性化 → 颜色」后会广播 WM_DWMCOLORIZATIONCOLORCHANGED(0x0320) 给所有顶层窗口。
// 这里做的事很小：**只置一个标志位**。
// 为什么不在窗口过程里直接读注册表 + 改界面：
//   1) 注册表/DWM 的落盘可能比这条消息晚一点点，立刻读有概率读到旧值；
//   2) 窗口过程跑在消息循环里，在这里碰 UI 容易踩重入。
// 真正的读取与应用由 UI 线程上一个 300ms 的定时器来做（见 gui_slint.rs 的 accent_timer），
// 定时器只在标志位为真时动手，没改色的时候等于空转一次原子读。

#[cfg(windows)]
static ACCENT_CHANGED: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static ORIG_WNDPROC: AtomicIsize = AtomicIsize::new(0);

/// Win32 的 `LONG_PTR`：64 位是 isize，32 位是 i32。
///
/// windows-sys 的 `SetWindowLongPtrW` 在 32 位下把 `LONG_PTR` 定义成 i32（映射到
/// `SetWindowLongW`），而 `WNDPROC`/`LPARAM`/`LRESULT` 仍是 isize —— 二者宽度相同，
/// 但类型不同，所以要在这里显式按指针宽度取别名，32 位才编得过。
#[cfg(all(windows, target_pointer_width = "64"))]
type LongPtr = isize;
#[cfg(all(windows, target_pointer_width = "32"))]
type LongPtr = i32;

/// DWM 颜色变化消息
pub const WM_DWMCOLORIZATIONCOLORCHANGED: u32 = 0x0320;

/// 窗口尺寸限制消息（ptMinTrackSize / ptMaxTrackSize）
const WM_GETMINMAXINFO: u32 = 0x0024;

#[repr(C)]
struct MinMaxPoint {
    x: i32,
    y: i32,
}

#[repr(C)]
struct MINMAXINFO {
    pt_reserved: MinMaxPoint,
    pt_max_size: MinMaxPoint,
    pt_max_position: MinMaxPoint,
    pt_min_track_size: MinMaxPoint,
    pt_max_track_size: MinMaxPoint,
}

/// 窗口所在显示器的 DPI（拿不到就返回 96，按 100% 缩放算）。
#[cfg(windows)]
unsafe fn dpi_of(hwnd: windows_sys::Win32::Foundation::HWND) -> u32 {
    #[link(name = "user32")]
    extern "system" {
        fn GetDpiForWindow(hwnd: *mut core::ffi::c_void) -> u32;
    }
    let d = unsafe { GetDpiForWindow(hwnd as *mut core::ffi::c_void) };
    if d == 0 {
        96
    } else {
        d
    }
}

/// 装上窗口过程（包一层，只为了截 0x0320）。参数是 tray_win 那边统一的 isize 句柄。
#[cfg(windows)]
pub fn install(hwnd: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_WNDPROC};
    if hwnd == 0 || ORIG_WNDPROC.load(Ordering::SeqCst) != 0 {
        return;
    }
    unsafe extern "system" fn hook(
        hwnd: windows_sys::Win32::Foundation::HWND,
        msg: u32,
        wp: usize,
        lp: isize,
    ) -> isize {
        use windows_sys::Win32::UI::WindowsAndMessaging::{CallWindowProcW, DefWindowProcW};
        if msg == WM_DWMCOLORIZATIONCOLORCHANGED {
            ACCENT_CHANGED.store(true, Ordering::SeqCst);
        }
        let prev = ORIG_WNDPROC.load(Ordering::SeqCst);
        let out = if prev != 0 {
            let f: windows_sys::Win32::UI::WindowsAndMessaging::WNDPROC =
                unsafe { std::mem::transmute::<isize, windows_sys::Win32::UI::WindowsAndMessaging::WNDPROC>(prev) };
            if let Some(f) = f {
                unsafe { CallWindowProcW(Some(f), hwnd, msg, wp, lp) }
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
            }
        } else {
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        };
        // 窗口的最小尺寸：winit 会按 Slint 布局的约束填 ptMinTrackSize，
        // 但布局里到处是 100%（没有明确的最小宽），于是能一直拖到内容全被裁掉
        // （用户 12-05 的截图：326 宽时「设置」页右边整列文字被切）。
        // 这里补一个"能看清"的下限。
        //
        // **必须放在原过程之后**：winit 自己也会写 ptMinTrackSize，
        // 之前写在前面的版本实测无效 —— 往里拖还是能缩到 356 宽（= 布局最小宽）。
        if msg == WM_GETMINMAXINFO && lp != 0 {
            const MIN_W: i32 = 470;
            let dpi = unsafe { dpi_of(hwnd) } as f32;
            let s = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
            let mmi = lp as *mut MINMAXINFO;
            unsafe {
                let min_w = (MIN_W as f32 * s) as i32;
                if (*mmi).pt_min_track_size.x < min_w {
                    (*mmi).pt_min_track_size.x = min_w;
                }
                let max_w = (1600.0 * s) as i32;
                let max_h = (1200.0 * s) as i32;
                if (*mmi).pt_max_track_size.x < max_w {
                    (*mmi).pt_max_track_size.x = max_w;
                }
                if (*mmi).pt_max_track_size.y < max_h {
                    (*mmi).pt_max_track_size.y = max_h;
                }
            }
        }
        out
    }
    let prev = unsafe {
        SetWindowLongPtrW(
            hwnd as windows_sys::Win32::Foundation::HWND,
            GWLP_WNDPROC,
            hook as *const () as usize as LongPtr,
        )
    };
    if prev != 0 {
        ORIG_WNDPROC.store(prev as isize, Ordering::SeqCst);
    }
}

#[cfg(not(windows))]
pub fn install(_hwnd: isize) {}

/// 系统强调色变了没有（读一次就清掉）
#[cfg(windows)]
pub fn take_change() -> bool {
    ACCENT_CHANGED.swap(false, Ordering::SeqCst)
}

#[cfg(not(windows))]
pub fn take_change() -> bool {
    false
}
