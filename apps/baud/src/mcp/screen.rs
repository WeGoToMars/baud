//! A console's screen as agents see it: the guest's framebuffer scaled to fit a 1280 × 800 box,
//! never up, screenshot pixels mapped back to the guest's, and the PNG.

use baud_console::Capture;
use image::imageops::{self, FilterType};

/// The box screenshots fit: about 1,334 of a model's visual tokens, the largest desktop
/// Anthropic recommends for computer use.
const BOX: (f64, f64) = (1280.0, 800.0);

/// A guest's resolution and the size of the screenshot that shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Screen {
    /// The guest's framebuffer, in its pixels.
    pub guest: (u16, u16),
    /// The screenshot, in its pixels.
    pub image: (u32, u32),
}

impl Screen {
    /// The guest's screen at `guest`, scaled by `min(1, 1280 / w, 800 / h)`.
    pub fn of(guest: (u16, u16)) -> Screen {
        let (w, h) = (f64::from(guest.0.max(1)), f64::from(guest.1.max(1)));
        let s = (BOX.0 / w).min(BOX.1 / h).min(1.0);
        let side = |v: f64| ((v * s).round() as u32).max(1);
        Screen {
            guest,
            image: (side(w), side(h)),
        }
    }

    /// What a screenshot says as `screen` and `console_act` takes back: `"1920x1080"`.
    pub fn label(&self) -> String {
        format!("{}x{}", self.guest.0, self.guest.1)
    }

    /// The guest pixel that screenshot pixel `(x, y)` shows, each axis by its own ratio. A
    /// point outside the screenshot gets an error that gives the range.
    pub fn to_guest(self, (x, y): (i64, i64)) -> Result<(u16, u16), String> {
        let (w, h) = self.image;
        if !(0..i64::from(w)).contains(&x) || !(0..i64::from(h)).contains(&y) {
            return Err(format!(
                "({x}, {y}) is outside the {w}x{h} screenshot: x goes from 0 to {} and y from 0 \
                 to {}",
                w - 1,
                h - 1
            ));
        }
        let x = map(x as f64, f64::from(w), f64::from(self.guest.0));
        let y = map(y as f64, f64::from(h), f64::from(self.guest.1));
        Ok((x as u16, y as u16))
    }

    /// The screenshot pixel that shows guest pixel `(x, y)`.
    pub fn to_image(self, (x, y): (u16, u16)) -> (u32, u32) {
        let (w, h) = self.image;
        let x = map(f64::from(x), f64::from(self.guest.0), f64::from(w));
        let y = map(f64::from(y), f64::from(self.guest.1), f64::from(h));
        (x as u32, y as u32)
    }
}

/// Pixel `v` of an axis `from` long as a pixel of the same axis `to` long: pixel centres map
/// onto each other, and the ends clamp.
fn map(v: f64, from: f64, to: f64) -> f64 {
    ((v + 0.5) * to / from - 0.5)
        .round()
        .clamp(0.0, (to - 1.0).max(0.0))
}

/// The `screen` a screenshot gave: `"1920x1080"`.
pub fn parse(screen: &str) -> Option<(u16, u16)> {
    let (w, h) = screen.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// `shot` scaled to `image` and encoded as a PNG. It takes a while for a large screen: run it
/// off the async threads.
pub fn png(shot: Capture, image: (u32, u32)) -> Result<Vec<u8>, String> {
    let shot = if (shot.width, shot.height) == image {
        shot
    } else {
        let full = image::RgbaImage::from_raw(shot.width, shot.height, shot.rgba)
            .ok_or("the frame's size doesn't match its pixels")?;
        let small = imageops::resize(&full, image.0, image.1, FilterType::Triangle);
        Capture {
            width: image.0,
            height: image.1,
            rgba: small.into_raw(),
        }
    };
    crate::console::png(&shot).map_err(|e| format!("couldn't encode the screenshot ({e})"))
}
