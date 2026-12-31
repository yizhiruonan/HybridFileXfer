//! Same-sized software captures of real Slint components and CPUI views.
//! The renderers are different: a pair is diagnostic, never native parity.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint::{ComponentHandle, PhysicalSize, Rgb8Pixel, SharedPixelBuffer};

pub(super) const OUTPUT_ENV: &str = "HFX_CPUI_TABS_VISUAL_DIR";

struct SlintSoftwarePlatform(Rc<MinimalSoftwareWindow>);

impl Platform for SlintSoftwarePlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

pub(super) struct Captures {
    dir: PathBuf,
    slint: Rc<MinimalSoftwareWindow>,
}

impl Captures {
    /// One instance per export test. Ordinary `cargo test` never writes images.
    pub(super) fn from_env() -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os(OUTPUT_ENV)?);
        assert!(
            dir.is_absolute(),
            "{OUTPUT_ENV} must be a dedicated absolute path"
        );
        fs::create_dir_all(&dir).expect("create capture output directory");
        assert!(
            fs::read_dir(&dir)
                .expect("open capture output directory")
                .next()
                .is_none(),
            "refusing to overwrite prior capture files",
        );
        let slint = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(SlintSoftwarePlatform(slint.clone())))
            .expect("install isolated Slint software platform");
        Some(Self { dir, slint })
    }

    pub(super) fn pair<C: ComponentHandle, A: cpui::App>(
        &self,
        name: &str,
        size: (u32, u32),
        reference: &C,
        settle_reference: impl FnOnce(&C),
        app: &mut A,
        theme: cpui::Theme,
    ) {
        assert!(!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        let (width, height) = size;
        let slint = self.slint_pixels(reference, width, height, settle_reference);
        let cpui = cpui_pixels(app, theme, width, height);
        write_ppm(&self.dir.join(format!("{name}-slint.ppm")), size, &slint)
            .expect("export Slint diagnostic frame");
        write_ppm(&self.dir.join(format!("{name}-cpui.ppm")), size, &cpui)
            .expect("export CPUI diagnostic frame");
    }

    fn slint_pixels<C: ComponentHandle>(
        &self,
        component: &C,
        width: u32,
        height: u32,
        settle: impl FnOnce(&C),
    ) -> Vec<u8> {
        component
            .show()
            .expect("show real Slint component in software");
        let size = PhysicalSize::new(width, height);
        self.slint.set_size(size);
        assert_eq!(self.slint.size(), size);
        let mut buffer = SharedPixelBuffer::<Rgb8Pixel>::new(width, height);
        let mut render = || {
            (0..4).any(|_| {
                self.slint.request_redraw();
                self.slint.draw_if_needed(|renderer| {
                    renderer.render(buffer.make_mut_slice(), width as usize);
                })
            })
        };
        assert!(render(), "initial Slint software layout did not draw");
        slint::platform::update_timers_and_animations();
        settle(component);
        let rendered = render();
        component.hide().expect("hide Slint software component");
        assert!(rendered, "Slint software renderer produced no frame");
        buffer.as_bytes().to_vec()
    }
}

fn cpui_pixels<A: cpui::App>(app: &mut A, theme: cpui::Theme, width: u32, height: u32) -> Vec<u8> {
    let mut target = cpui::Offscreen::new(width as f32, height as f32, 1.0)
        .expect("initialize CPUI offscreen renderer");
    let mut ctx = cpui::Context::new(theme);
    let _ = ctx.frame(&mut target, app);
    let shot = target.snapshot();
    assert_eq!((shot.width, shot.height), (width, height));
    let mut rgb = Vec::with_capacity(shot.pixels.len() * 3);
    for &pixel in &shot.pixels {
        rgb.extend_from_slice(&[(pixel >> 16) as u8, (pixel >> 8) as u8, pixel as u8]);
    }
    rgb
}

fn write_ppm(path: &Path, (width, height): (u32, u32), rgb: &[u8]) -> io::Result<()> {
    assert_eq!(rgb.len(), width as usize * height as usize * 3);
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    write!(file, "P6\n{width} {height}\n255\n")?;
    file.write_all(rgb)
}
