//! The client-side copy of the remote screen: straight RGBA8, rows top first, always opaque.

/// A rectangle in framebuffer pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub const fn new(x: u16, y: u16, w: u16, h: u16) -> Rect {
        Rect { x, y, w, h }
    }

    /// This rectangle clipped to a `width × height` screen.
    pub fn clip(&self, width: u16, height: u16) -> Rect {
        let x = self.x.min(width);
        let y = self.y.min(height);
        let w = (self.x as u32 + self.w as u32).min(width as u32) as u16 - x;
        let h = (self.y as u32 + self.h as u32).min(height as u32) as u16 - y;
        Rect::new(x, y, w, h)
    }
}

/// Past this many changed rectangles, the whole screen counts as changed: Rune uploads a whole
/// image past 64 anyway, and a long list costs more to walk than it saves.
const DAMAGE_RECTS: usize = 64;

/// The decoded remote screen.
#[derive(Clone, Debug)]
pub struct Framebuffer {
    width: u16,
    height: u16,
    rgba: Vec<u8>,
    /// What changed since [`Framebuffer::take_damage`], clipped to the screen.
    damage: Vec<Rect>,
}

impl Framebuffer {
    /// An opaque black screen.
    pub fn new(width: u16, height: u16) -> Framebuffer {
        let mut rgba = vec![0u8; width as usize * height as usize * 4];
        rgba.as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|p| p[3] = 255);
        Framebuffer {
            width,
            height,
            rgba,
            damage: Vec::new(),
        }
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    /// `width * height * 4` bytes of straight RGBA, rows top first.
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// The pixel at (x, y) as RGBA, or `None` outside the screen.
    pub fn pixel(&self, x: u16, y: u16) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let i = (y as usize * self.width as usize + x as usize) * 4;
        Some([
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ])
    }

    /// Notes `r`, already clipped, as changed.
    pub(crate) fn touch(&mut self, r: Rect) {
        let all = Rect::new(0, 0, self.width, self.height);
        if r.w == 0 || r.h == 0 || self.damage == [all] {
            return;
        }
        if self.damage.len() == DAMAGE_RECTS {
            self.damage = vec![all];
        } else {
            self.damage.push(r);
        }
    }

    /// The rectangles changed since the last call, oldest first; empty when nothing did.
    pub(crate) fn take_damage(&mut self) -> Vec<Rect> {
        std::mem::take(&mut self.damage)
    }

    pub(crate) fn fill(&mut self, r: Rect, rgb: [u8; 3]) {
        let c = r.clip(self.width, self.height);
        self.touch(c);
        let px = [rgb[0], rgb[1], rgb[2], 255];
        for y in c.y..c.y + c.h {
            let row = (y as usize * self.width as usize + c.x as usize) * 4;
            for p in self.rgba[row..row + c.w as usize * 4]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
            {
                p.copy_from_slice(&px);
            }
        }
    }

    /// Copies `r.w × r.h` source pixels with `channels` bytes each into `r`. One channel is
    /// grey, two grey + alpha, three RGB, four RGBA. Alpha is dropped: the screen stays opaque.
    pub(crate) fn blit(&mut self, r: Rect, src: &[u8], channels: usize) {
        let (sw, sh) = (r.w as usize, r.h as usize);
        if src.len() < sw * sh * channels {
            return;
        }
        let c = r.clip(self.width, self.height);
        self.touch(c);
        for row in 0..c.h as usize {
            let s0 = (row * sw) * channels;
            let d0 = ((c.y as usize + row) * self.width as usize + c.x as usize) * 4;
            let dst = &mut self.rgba[d0..d0 + c.w as usize * 4];
            let src_row = &src[s0..s0 + c.w as usize * channels];
            match channels {
                3 => {
                    for (d, s) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src_row.as_chunks::<3>().0.iter())
                    {
                        d[..3].copy_from_slice(s);
                    }
                }
                4 => {
                    for (d, s) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src_row.as_chunks::<4>().0.iter())
                    {
                        d[..3].copy_from_slice(&s[..3]);
                    }
                }
                1 | 2 => {
                    for (d, s) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src_row.chunks_exact(channels))
                    {
                        d[..3].fill(s[0]);
                    }
                }
                _ => return,
            }
        }
    }

    /// Writes rows of 32-bit little-endian pixels with red at bit 16, green at 8, blue at 0
    /// (bytes B, G, R, X): the pixel format this client asks for.
    pub(crate) fn blit_bgrx(&mut self, r: Rect, src: &[u8]) {
        let sw = r.w as usize;
        if src.len() < sw * r.h as usize * 4 {
            return;
        }
        let c = r.clip(self.width, self.height);
        self.touch(c);
        for row in 0..c.h as usize {
            let s0 = row * sw * 4;
            let d0 = ((c.y as usize + row) * self.width as usize + c.x as usize) * 4;
            let dst = &mut self.rgba[d0..d0 + c.w as usize * 4];
            for (d, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src[s0..s0 + c.w as usize * 4].as_chunks::<4>().0.iter())
            {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
            }
        }
    }

    /// CopyRect: moves the `r`-sized block at (sx, sy) to `r`, correct when they overlap.
    pub(crate) fn copy(&mut self, r: Rect, sx: u16, sy: u16) {
        let (w, h) = (self.width as usize, self.height as usize);
        let cw = (r.w as usize)
            .min(w.saturating_sub(r.x as usize))
            .min(w.saturating_sub(sx as usize));
        let ch = (r.h as usize)
            .min(h.saturating_sub(r.y as usize))
            .min(h.saturating_sub(sy as usize));
        if cw == 0 || ch == 0 {
            return;
        }
        self.touch(Rect::new(r.x, r.y, cw as u16, ch as u16));
        let rows: Box<dyn Iterator<Item = usize>> = if (sy as usize) < r.y as usize {
            Box::new((0..ch).rev())
        } else {
            Box::new(0..ch)
        };
        for row in rows {
            let s = ((sy as usize + row) * w + sx as usize) * 4;
            let d = ((r.y as usize + row) * w + r.x as usize) * 4;
            self.rgba.copy_within(s..s + cw * 4, d);
        }
    }
}
