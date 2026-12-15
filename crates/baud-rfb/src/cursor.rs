//! The guest's pointer shape as the server sends it (RFB `Cursor`, VMware `WMVd`), kept so a
//! capture can draw the pointer into its copy of the screen, and the live view can show it as
//! the host's pointer.

use std::sync::Arc;

use crate::client::RfbEvent;
use crate::framebuffer::Rect;
use crate::limits::{CURSOR_BYTES, rgba_bytes};
use crate::reader::{Reader, Step};

/// A pointer image and its hotspot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorShape {
    pub width: u16,
    pub height: u16,
    /// The image pixel that sits at the pointer's position.
    pub hotspot: (u16, u16),
    /// `width * height * 4` bytes of premultiplied-alpha RGBA, rows top first.
    pub rgba: Vec<u8>,
}

impl CursorShape {
    /// Draws the pointer over an opaque `width` × `height` RGBA frame (rows top first) with its
    /// hotspot at `at`, clipped to the frame.
    pub fn draw(&self, frame: &mut [u8], width: u32, height: u32, at: (u16, u16)) {
        let (w, h) = (usize::from(self.width), usize::from(self.height));
        let (fw, fh) = (width as usize, height as usize);
        if self.rgba.len() != w * h * 4 || frame.len() != fw * fh * 4 {
            return;
        }
        // Where the image's top-left corner lands; it may be past any edge.
        let left = i64::from(at.0) - i64::from(self.hotspot.0);
        let top = i64::from(at.1) - i64::from(self.hotspot.1);
        let (start, end) = (
            (-left).clamp(0, w as i64),
            (fw as i64 - left).clamp(0, w as i64),
        );
        for row in 0..h {
            let y = top + row as i64;
            if start >= end || !(0..fh as i64).contains(&y) {
                continue;
            }
            let src = &self.rgba[(row * w + start as usize) * 4..(row * w + end as usize) * 4];
            let d0 = (y as usize * fw + (left + start) as usize) * 4;
            let dst = &mut frame[d0..d0 + src.len()];
            for (d, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0)
            {
                let a = u32::from(s[3]);
                // A color above its alpha isn't premultiplied; clamped, it can't overflow, and
                // a clear pixel draws nothing.
                for (dc, sc) in d[..3].iter_mut().zip(&s[..3]) {
                    *dc = (u32::from(*sc).min(a) + (u32::from(*dc) * (255 - a) + 127) / 255) as u8;
                }
            }
        }
    }
}

/// The guest's pointer as the server last described it, so that only changes become
/// [`RfbEvent::Cursor`].
#[derive(Default)]
pub(crate) struct Cursor {
    shape: Option<Arc<CursorShape>>,
    /// VMware's cursor state says the guest hides its pointer; other servers don't.
    hidden: bool,
    /// What the last event said; nothing is shown until a shape arrives.
    shown: Option<Arc<CursorShape>>,
}

impl Cursor {
    /// An RFB `Cursor` rectangle (x and y are the hotspot).
    pub(crate) fn rfb(&mut self, r: &mut Reader<'_>, rect: Rect) -> Step<Option<RfbEvent>> {
        self.shape = rfb(r, rect)?.map(Arc::new);
        Ok(self.event())
    }

    /// A VMware `WMVd` rectangle (x and y are the hotspot).
    pub(crate) fn vmware(&mut self, r: &mut Reader<'_>, rect: Rect) -> Step<Option<RfbEvent>> {
        self.shape = vmware(r, rect)?.map(Arc::new);
        Ok(self.event())
    }

    pub(crate) fn set_visible(&mut self, visible: bool) -> Option<RfbEvent> {
        self.hidden = !visible;
        self.event()
    }

    fn event(&mut self) -> Option<RfbEvent> {
        let now = self.shape.clone().filter(|_| !self.hidden);
        if now == self.shown {
            return None;
        }
        self.shown = now.clone();
        Some(RfbEvent::Cursor(now))
    }
}

/// Pixels in our pixel format (bytes B, G, R, X), then a mask of one bit per pixel, rows padded
/// to whole bytes, most significant bit leftmost, 1 where the cursor shows.
fn rfb(r: &mut Reader<'_>, rect: Rect) -> Step<Option<CursorShape>> {
    let (w, h) = (usize::from(rect.w), usize::from(rect.h));
    let size = rgba_bytes("cursor bytes", w, h, CURSOR_BYTES)?;
    let px = r.take(size)?;
    let mask = r.take(w.div_ceil(8) * h)?;
    let rgba = px.as_chunks::<4>().0.iter().enumerate().flat_map(|(i, p)| {
        let (x, y) = (i % w, i / w);
        let shows = mask[y * w.div_ceil(8) + x / 8] & (0x80 >> (x % 8)) != 0;
        if shows {
            [p[2], p[1], p[0], 255]
        } else {
            [0; 4]
        }
    });
    Ok(shape(rect, rgba.collect()))
}

/// A kind byte and a padding byte. Kind 1 is an RGBA image with premultiplied alpha: in live
/// captures no color is above its alpha, and white edges sit just under it. Other kinds are an
/// AND and an XOR image in our pixel format.
fn vmware(r: &mut Reader<'_>, rect: Rect) -> Step<Option<CursorShape>> {
    let size = rgba_bytes("cursor bytes", rect.w.into(), rect.h.into(), CURSOR_BYTES)?;
    let kind = r.u8()?;
    r.u8()?;
    if kind == 1 {
        return Ok(shape(rect, r.take(size)?.to_vec()));
    }
    let (and, xor) = (r.take(size)?, r.take(size)?);
    let pairs = and.as_chunks::<4>().0.iter().zip(xor.as_chunks::<4>().0);
    Ok(shape(
        rect,
        pairs.flat_map(|(a, x)| and_xor(a, x)).collect(),
    ))
}

/// One AND/XOR pixel, which turns the screen under it into `(screen AND and) XOR xor`. A pixel
/// that keeps the screen and flips bits of it (an inverting one) depends on what's under it;
/// it's drawn black, as on the light backgrounds text cursors usually sit on.
fn and_xor(and: &[u8; 4], xor: &[u8; 4]) -> [u8; 4] {
    match (and[..3] == [0; 3], xor[..3] == [0; 3]) {
        (true, _) => [xor[2], xor[1], xor[0], 255],
        (false, true) => [0; 4],
        (false, false) => [0, 0, 0, 255],
    }
}

/// The shape, or `None` when no pixel shows: the guest hides its pointer (a text console sends
/// one clear pixel).
fn shape(rect: Rect, rgba: Vec<u8>) -> Option<CursorShape> {
    let shows = rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
    shows.then_some(CursorShape {
        width: rect.w,
        height: rect.h,
        hotspot: (rect.x, rect.y),
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRAY: [u8; 4] = [100, 100, 100, 255];

    /// A 3 × 2 opaque gray frame.
    fn frame() -> Vec<u8> {
        GRAY.repeat(6)
    }

    fn at(f: &[u8], x: usize, y: usize) -> [u8; 4] {
        f[(y * 3 + x) * 4..][..4].try_into().unwrap()
    }

    /// 2 × 2: red, green / blue, half-transparent white (premultiplied); hotspot on the blue
    /// one.
    fn shape() -> CursorShape {
        CursorShape {
            width: 2,
            height: 2,
            hotspot: (0, 1),
            rgba: vec![
                255, 0, 0, 255, 0, 255, 0, 255, //
                0, 0, 255, 255, 128, 128, 128, 128,
            ],
        }
    }

    #[test]
    fn drawing_clips_at_every_edge() {
        // Top-left: the hotspot at (0, 0) puts the red and green row above the frame.
        let mut f = frame();
        shape().draw(&mut f, 3, 2, (0, 0));
        assert_eq!(at(&f, 0, 0), [0, 0, 255, 255]);
        assert_eq!(at(&f, 1, 0), [178, 178, 178, 255]);
        assert_eq!(at(&f, 0, 1), GRAY);
        // Right: only the left column fits.
        let mut f = frame();
        shape().draw(&mut f, 3, 2, (2, 1));
        assert_eq!(
            (at(&f, 2, 0), at(&f, 2, 1)),
            ([255, 0, 0, 255], [0, 0, 255, 255])
        );
        assert_eq!(at(&f, 1, 0), GRAY);
        // Bottom and left: on the frame's last row, the blue row falls below and the red pixel
        // past the left edge.
        let mut f = frame();
        let mut s = shape();
        s.hotspot = (1, 0);
        s.draw(&mut f, 3, 2, (0, 1));
        assert_eq!(at(&f, 0, 1), [0, 255, 0, 255]);
        assert_eq!((at(&f, 0, 0), at(&f, 1, 1)), (GRAY, GRAY));
        // Wholly outside, or a frame of the wrong size: nothing changes.
        let mut f = frame();
        s.draw(&mut f, 3, 2, (u16::MAX, u16::MAX));
        s.draw(&mut f, 4, 2, (1, 1));
        assert_eq!(f, frame());
    }
}
