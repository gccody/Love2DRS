/// Startup configuration, the equivalent of LÖVE's `conf.lua`.
///
/// ```no_run
/// # use love2drs::Conf;
/// let conf = Conf::new("My Game").size(1280, 720).resizable(true).msaa(4);
/// ```
#[derive(Debug, Clone)]
pub struct Conf {
    /// Window title.
    pub title: String,
    /// Window width in logical pixels.
    pub width: u32,
    /// Window height in logical pixels.
    pub height: u32,
    /// Whether the user can resize the window.
    pub resizable: bool,
    /// Start in borderless fullscreen.
    pub fullscreen: bool,
    /// Synchronise presentation with the display refresh rate.
    pub vsync: bool,
    /// Multisample anti-aliasing for the screen (1 = off, 4 = typical).
    pub msaa: u32,
    /// Smallest size the window may be resized to.
    pub min_size: Option<(u32, u32)>,
    /// Upper bound for the `dt` passed to `update`, in seconds. Prevents huge
    /// simulation steps after the window was dragged or the game was paused by the OS.
    pub max_dt: f32,
    /// Always prefer the integrated GPU on machines with two (like
    /// `t.graphics.lowpower` in LÖVE). Phones and most PCs have one GPU, so this
    /// changes nothing there.
    pub low_power: bool,
    /// Always prefer the faster GPU on machines with two, even on battery.
    pub high_performance: bool,
    /// Leave the GPU and the display alone while the game draws the same frame again.
    pub skip_unchanged: bool,
}

impl Default for Conf {
    fn default() -> Self {
        Conf {
            title: "love2drs".into(),
            width: 800,
            height: 600,
            resizable: false,
            fullscreen: false,
            vsync: true,
            msaa: 1,
            min_size: None,
            max_dt: 0.25,
            low_power: false,
            high_performance: false,
            skip_unchanged: true,
        }
    }
}

impl Conf {
    /// A default 800x600 configuration with the given title.
    pub fn new(title: impl Into<String>) -> Self {
        Conf {
            title: title.into(),
            ..Default::default()
        }
    }

    /// Window size in logical pixels.
    pub fn size(mut self, width: u32, height: u32) -> Self {
        self.width = width;
        self.height = height;
        self
    }

    /// Whether the user can resize the window (default `false`).
    pub fn resizable(mut self, resizable: bool) -> Self {
        self.resizable = resizable;
        self
    }

    /// Start in borderless fullscreen (default `false`).
    pub fn fullscreen(mut self, fullscreen: bool) -> Self {
        self.fullscreen = fullscreen;
        self
    }

    /// Synchronise with the display refresh rate (default `true`). Turn off to
    /// measure raw frame rate.
    pub fn vsync(mut self, vsync: bool) -> Self {
        self.vsync = vsync;
        self
    }

    /// Sample count for screen anti-aliasing. Values other than 1 and 4 are
    /// rounded to the closest of the two, as those are universally supported.
    pub fn msaa(mut self, samples: u32) -> Self {
        self.msaa = if samples >= 2 { 4 } else { 1 };
        self
    }

    /// Smallest size, in logical pixels, a resizable window may be shrunk to.
    pub fn min_size(mut self, width: u32, height: u32) -> Self {
        self.min_size = Some((width, height));
        self
    }

    /// Upper bound for `dt` in seconds (default `0.25`).
    pub fn max_dt(mut self, max_dt: f32) -> Self {
        self.max_dt = max_dt;
        self
    }

    /// Always prefer the integrated GPU on machines with two, such as laptops with a
    /// graphics card (default `false`). It uses far less power, and a 2D game
    /// rarely needs more. Without this, it's only preferred if the game starts while
    /// the machine runs on battery.
    pub fn low_power(mut self, low_power: bool) -> Self {
        self.low_power = low_power;
        self
    }

    /// Always prefer the faster GPU on machines with two, even on battery (default
    /// `false`). For games with shaders that are too much for an integrated one.
    pub fn high_performance(mut self, high_performance: bool) -> Self {
        self.high_performance = high_performance;
        self
    }

    /// While `draw` gives the same picture as the frame before, leave the GPU and the
    /// display alone (default `true`). Nothing else changes: `update` and `draw` run
    /// as often as ever, and the first frame that differs is shown at once. A menu or a
    /// board waiting for a move then costs next to nothing.
    ///
    /// Turn it off if something hooks into the game's frames to draw on top of them,
    /// and freezes. Steam's overlay does, so in a game started by Steam on a desktop
    /// this is off by itself.
    pub fn skip_unchanged(mut self, skip_unchanged: bool) -> Self {
        self.skip_unchanged = skip_unchanged;
        self
    }
}
