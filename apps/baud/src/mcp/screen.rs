//! A console's screen as agents see it: the guest's framebuffer scaled to fit a 1280 × 800 box,
//! never up, screenshot pixels mapped back to the guest's, and the PNG.

use baud_console::Capture;
use baud_core::tuning::SCREENSHOT_BOX;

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
        let s = (SCREENSHOT_BOX.0 / w).min(SCREENSHOT_BOX.1 / h).min(1.0);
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

/// Pixel `v` of an axis `from` long as a pixel of the same axis `to` long: pixel centers map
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
    let shot = scaled(shot, image)?;
    crate::console::png(&shot).map_err(|e| format!("couldn't encode the screenshot ({e})"))
}

/// `shot` scaled down to `(width, height)`: each screenshot pixel averages the guest pixels it
/// covers.
fn scaled(shot: Capture, (width, height): (u32, u32)) -> Result<Capture, String> {
    if (shot.width, shot.height) == (width, height) {
        return Ok(shot);
    }
    let rgba = rune::downsample_rgba(shot.width, shot.height, &shot.rgba, width, height)
        .map_err(|e| format!("couldn't scale the screenshot ({e})"))?;
    Ok(Capture {
        width,
        height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DARK: u8 = 20;

    /// A dark `guest` screen with a light 3 × 3 block centered on each of `at`.
    fn frame((w, h): (u16, u16), at: &[(u16, u16)]) -> Capture {
        let mut rgba = [DARK, DARK, DARK, 255].repeat(usize::from(w) * usize::from(h));
        for &(x, y) in at {
            for (px, py) in (x - 1..=x + 1).flat_map(|px| (y - 1..=y + 1).map(move |py| (px, py))) {
                let i = (usize::from(py) * usize::from(w) + usize::from(px)) * 4;
                rgba[i..i + 3].fill(240);
            }
        }
        Capture {
            width: u32::from(w),
            height: u32::from(h),
            rgba,
        }
    }

    fn red(shot: &Capture, (x, y): (u32, u32)) -> u8 {
        shot.rgba[((y * shot.width + x) * 4) as usize]
    }

    /// Wide and tall guests shrink to the screenshot's size, and a light spot in the guest is
    /// brightest at the screenshot pixel `to_image` gives, which maps back to within a
    /// screenshot pixel of the spot.
    #[test]
    fn a_scaled_screenshot_shows_each_guest_pixel_where_the_mapping_says() {
        for guest in [(5120, 1440), (3440, 1440), (2560, 1080), (1080, 1920)] {
            let screen = Screen::of(guest);
            let (gw, gh) = guest;
            let spots = [
                (10, 10),
                (gw / 3, gh / 2),
                (gw / 2 + 7, gh / 4 + 3),
                (gw - 11, gh - 11),
            ];
            let shot = scaled(frame(guest, &spots), screen.image).unwrap();
            assert_eq!((shot.width, shot.height), screen.image, "{guest:?}");
            assert_eq!(shot.rgba.len(), (shot.width * shot.height * 4) as usize);
            let per = f64::from(gw) / f64::from(screen.image.0);
            for spot in spots {
                let (x, y) = screen.to_image(spot);
                let around = (x.saturating_sub(1)..=(x + 1).min(shot.width - 1)).flat_map(|x| {
                    (y.saturating_sub(1)..=(y + 1).min(shot.height - 1)).map(move |y| (x, y))
                });
                let brightest = around.map(|p| red(&shot, p)).max().unwrap();
                assert_eq!(red(&shot, (x, y)), brightest, "{guest:?} {spot:?}");
                assert!(brightest > DARK + 40, "{guest:?} {spot:?}: {brightest}");
                let back = screen.to_guest((i64::from(x), i64::from(y))).unwrap();
                let off =
                    f64::from(back.0.abs_diff(spot.0)).max(f64::from(back.1.abs_diff(spot.1)));
                assert!(off <= per, "{guest:?} {spot:?} came back as {back:?}");
            }
        }
    }

    /// A screen that fits is sent as it is.
    #[test]
    fn a_screen_that_fits_isnt_scaled() {
        let shot = frame((1024, 768), &[(500, 400)]);
        let rgba = shot.rgba.clone();
        let same = scaled(shot, Screen::of((1024, 768)).image).unwrap();
        assert_eq!((same.width, same.height, same.rgba), (1024, 768, rgba));
    }
}
