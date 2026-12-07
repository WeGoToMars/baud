//! Tight (7) and TightPNG (-260) rectangles, per the community RFB extension registry.
//!
//! The control byte's high nibble picks the kind: `8` fill, `9` JPEG, `A` PNG (TightPNG), and
//! `0..7` basic compression (zlib stream in bits 4–5, a filter id byte when bit 6 is set). The
//! low nibble resets zlib streams. VMware also sends `B` tiles when `WMV\x16` is advertised: a
//! JPEG that reuses the start of the previous one (see [`rebuild_jpeg`]).
//!
//! Every byte a rectangle needs is read before anything changes, so a rectangle split across
//! WebSocket frames rewinds cleanly.

use flate2::{Decompress, FlushDecompress};

use crate::RfbError;
use crate::framebuffer::{Framebuffer, Rect};
use crate::limits::{FRAME_BYTES, check_limit, rgba_bytes};
use crate::reader::{Reader, Step, Stop};

/// Basic compression sends data shorter than this uncompressed.
const MIN_TO_COMPRESS: usize = 12;
// Progressive JPEG decoding also keeps coefficient buffers proportional to the tile area.
const JPEG_TILE_BYTES: usize = 32 * 1024 * 1024;
const PNG_WORK_BYTES: usize = 8 * 1024 * 1024;

pub(crate) enum Drawn {
    Yes,
    /// The rectangle was well-formed but not decodable; the area keeps its old pixels.
    Skipped(String),
}

/// How much of the last JPEG a `B` tile can copy from.
const JPEG_PREFIX: usize = 1024;

#[derive(Default)]
pub(crate) struct Tight {
    zlib: [Option<Decompress>; 4],
    /// The start of the last JPEG (`9` or `B`), which the next `B` tile builds on.
    jpeg_prefix: Vec<u8>,
}

impl Tight {
    pub(crate) fn rect(
        &mut self,
        r: &mut Reader<'_>,
        rect: Rect,
        fb: &mut Framebuffer,
    ) -> Step<Drawn> {
        let ctrl = r.u8()?;
        let (w, h) = (rect.w as usize, rect.h as usize);
        match ctrl >> 4 {
            0x8 => {
                let c = r.take(3)?;
                fb.fill(rect, [c[0], c[1], c[2]]);
                Ok(Drawn::Yes)
            }
            0x9 => {
                let len = r.compact_len()?;
                let data = r.take(len)?;
                self.keep_prefix(data);
                Ok(draw_or_skip(decode_jpeg(data, w, h), rect, fb))
            }
            0xA => {
                let len = r.compact_len()?;
                let data = r.take(len)?;
                Ok(draw_or_skip(decode_png(data, w, h), rect, fb))
            }
            0xB => {
                let len = r.compact_len()?;
                let data = r.take(len)?;
                let jpeg = match rebuild_jpeg(&self.jpeg_prefix, data) {
                    Ok(jpeg) => jpeg,
                    Err(e) => return Ok(Drawn::Skipped(e.to_string())),
                };
                self.keep_prefix(&jpeg);
                Ok(draw_or_skip(decode_jpeg(&jpeg, w, h), rect, fb))
            }
            n if n < 8 => self.basic(r, ctrl, rect, fb),
            _ => Err(RfbError::Protocol(format!("unknown Tight control byte 0x{ctrl:02x}")).into()),
        }
    }

    fn keep_prefix(&mut self, jpeg: &[u8]) {
        self.jpeg_prefix.clear();
        self.jpeg_prefix
            .extend_from_slice(&jpeg[..jpeg.len().min(JPEG_PREFIX)]);
    }

    fn basic(
        &mut self,
        r: &mut Reader<'_>,
        ctrl: u8,
        rect: Rect,
        fb: &mut Framebuffer,
    ) -> Step<Drawn> {
        let (w, h) = (rect.w as usize, rect.h as usize);
        let stream = ((ctrl >> 4) & 3) as usize;
        let filter = if ctrl & 0x40 != 0 { r.u8()? } else { 0 };
        let mut palette: &[u8] = &[];
        let raw_len = match filter {
            0 | 2 => w * h * 3,
            1 => {
                let n = r.u8()? as usize + 1;
                palette = r.take(n * 3)?;
                if n == 2 { w.div_ceil(8) * h } else { w * h }
            }
            f => return Err(RfbError::Protocol(format!("unknown Tight filter {f}")).into()),
        };
        let data = if raw_len < MIN_TO_COMPRESS {
            r.take(raw_len)?
        } else {
            let len = r.compact_len()?;
            r.take(len)?
        };
        // Everything is buffered: now it is safe to touch decoder state.
        for (i, z) in self.zlib.iter_mut().enumerate() {
            if ctrl & (1 << i) != 0 {
                *z = None;
            }
        }
        let bytes = if raw_len < MIN_TO_COMPRESS {
            data.to_vec()
        } else {
            let z = self.zlib[stream].get_or_insert_with(|| Decompress::new(true));
            inflate(z, data, raw_len)?
        };
        match filter {
            0 => fb.blit(rect, &bytes, 3),
            2 => fb.blit(rect, &ungradient(&bytes, w, h), 3),
            _ => fb.blit(rect, &unpalette(&bytes, palette, w, h), 3),
        }
        Ok(Drawn::Yes)
    }
}

/// A JPEG or PNG tile that fails to decode costs only its own area: its bytes were consumed
/// whole, so the stream stays in sync.
fn draw_or_skip(
    decoded: Result<(Vec<u8>, usize), Stop>,
    rect: Rect,
    fb: &mut Framebuffer,
) -> Drawn {
    match decoded {
        Ok((px, ch)) => {
            fb.blit(rect, &px, ch);
            Drawn::Yes
        }
        Err(Stop::Fail(e)) => Drawn::Skipped(e.to_string()),
        Err(Stop::More) => Drawn::Skipped("truncated image".into()),
    }
}

fn inflate(z: &mut Decompress, data: &[u8], want: usize) -> Result<Vec<u8>, Stop> {
    // An extra output byte distinguishes exact output from an overlong stream while
    // still leaving space to consume the sync flush at the end of a valid rectangle.
    let mut out = vec![0; want + 1];
    let (start_in, start_out) = (z.total_in(), z.total_out());
    let (mut used, mut written) = (0, 0);
    while written < out.len() {
        z.decompress(&data[used..], &mut out[written..], FlushDecompress::Sync)
            .map_err(|e| RfbError::Decode(format!("Tight zlib: {e}")))?;
        let next_used = (z.total_in() - start_in) as usize;
        let next_written = (z.total_out() - start_out) as usize;
        if (next_used, next_written) == (used, written) {
            break;
        }
        (used, written) = (next_used, next_written);
    }
    if written != want || used != data.len() {
        return Err(RfbError::Decode(format!(
            "Tight zlib consumed {used}/{} bytes and produced {written}/{want}",
            data.len()
        ))
        .into());
    }
    out.truncate(want);
    Ok(out)
}

fn unpalette(idx: &[u8], palette: &[u8], w: usize, h: usize) -> Vec<u8> {
    let n = palette.len() / 3;
    let mut out = Vec::with_capacity(w * h * 3);
    let colour = |i: usize| &palette[(i.min(n.saturating_sub(1))) * 3..][..3];
    if n == 2 {
        let stride = w.div_ceil(8);
        for y in 0..h {
            for x in 0..w {
                let bit = (idx[y * stride + x / 8] >> (7 - (x % 8))) & 1;
                out.extend_from_slice(colour(bit as usize));
            }
        }
    } else {
        for &i in &idx[..w * h] {
            out.extend_from_slice(colour(i as usize));
        }
    }
    out
}

/// Tight's gradient filter: each channel is predicted as left + above − above-left, clamped.
fn ungradient(d: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            for c in 0..3 {
                let at = |xx: usize, yy: usize| out[(yy * w + xx) * 3 + c] as i32;
                let left = if x > 0 { at(x - 1, y) } else { 0 };
                let up = if y > 0 { at(x, y - 1) } else { 0 };
                let ul = if x > 0 && y > 0 { at(x - 1, y - 1) } else { 0 };
                let pred = (left + up - ul).clamp(0, 255);
                let i = (y * w + x) * 3 + c;
                out[i] = (d[i] as i32 + pred) as u8;
            }
        }
    }
    out
}

/// Rebuilds a `B` tile's JPEG from the tile and `prev`, the first [`JPEG_PREFIX`] bytes of the
/// last JPEG. The tile is a list of ops. `01 n` copies the next `n` bytes of `prev`, from the
/// same offset, because tiles share most of their headers. `02 n <n bytes>` inserts those bytes,
/// such as a new image size. `03` ends the list, and the rest of the tile is the rest of the JPEG.
/// Layout from VMRC, checked against tiles from ESXi 8.0.3.
fn rebuild_jpeg(prev: &[u8], tile: &[u8]) -> Result<Vec<u8>, RfbError> {
    let bad = |what: &str| RfbError::Decode(format!("VMware JPEG tile: {what}"));
    let mut out = Vec::with_capacity(tile.len() + prev.len());
    let mut at = 0;
    loop {
        match tile.get(at) {
            Some(1) => {
                let n = *tile.get(at + 1).ok_or_else(|| bad("truncated copy"))? as usize;
                let from = prev
                    .get(out.len()..out.len() + n)
                    .ok_or_else(|| bad("copy past the previous JPEG"))?;
                out.extend_from_slice(from);
                at += 2;
            }
            Some(2) => {
                let n = *tile.get(at + 1).ok_or_else(|| bad("truncated insert"))? as usize;
                let bytes = tile
                    .get(at + 2..at + 2 + n)
                    .ok_or_else(|| bad("truncated insert"))?;
                out.extend_from_slice(bytes);
                at += 2 + n;
            }
            Some(3) => {
                out.extend_from_slice(&tile[at + 1..]);
                return Ok(out);
            }
            Some(op) => return Err(bad(&format!("unknown op {op:#04x}"))),
            None => return Err(bad("no end")),
        }
    }
}

/// Decodes a JPEG into packed pixels and its channel count.
pub(crate) fn decode_jpeg(data: &[u8], w: usize, h: usize) -> Result<(Vec<u8>, usize), Stop> {
    use zune_jpeg::JpegDecoder;
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    let limit = rgba_bytes("decoded JPEG tile bytes", w, h, JPEG_TILE_BYTES)?;
    let opts = DecoderOptions::default()
        .set_max_width(w)
        .set_max_height(h)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let err = |e| RfbError::Decode(format!("JPEG: {e:?}"));
    let mut d = JpegDecoder::new_with_options(ZCursor::new(data), opts);
    d.decode_headers().map_err(err)?;
    let (iw, ih) = d.dimensions().unwrap_or((0, 0));
    if iw != w || ih != h {
        return Err(RfbError::Decode(format!("JPEG is {iw}x{ih}, rectangle {w}x{h}")).into());
    }
    let size = d
        .output_buffer_size()
        .ok_or_else(|| RfbError::Decode("invalid JPEG output size".into()))?;
    check_limit("decoded JPEG bytes", size, limit)?;
    let mut px = vec![0; size];
    d.decode_into(&mut px).map_err(err)?;
    let ch = size / (w * h).max(1);
    Ok((px, ch))
}

/// Decodes a PNG into packed 8-bit pixels and its channel count.
pub(crate) fn decode_png(data: &[u8], w: usize, h: usize) -> Result<(Vec<u8>, usize), Stop> {
    let limit = rgba_bytes("decoded PNG tile bytes", w, h, FRAME_BYTES)?;
    let err = |e: png::DecodingError| RfbError::Decode(format!("PNG: {e}"));
    let mut dec = png::Decoder::new(std::io::Cursor::new(data));
    dec.set_limits(png::Limits {
        bytes: PNG_WORK_BYTES,
    });
    dec.set_ignore_text_chunk(true);
    dec.set_ignore_iccp_chunk(true);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let header = dec.read_header_info().map_err(err)?;
    if header.width as usize != w || header.height as usize != h {
        return Err(RfbError::Decode(format!(
            "PNG is {}x{}, rectangle {w}x{h}",
            header.width, header.height
        ))
        .into());
    }
    let mut reader = dec.read_info().map_err(err)?;
    if let Some(frame) = reader.info().frame_control
        && (frame.width as usize != w || frame.height as usize != h)
    {
        return Err(RfbError::Decode(format!(
            "PNG frame is {}x{}, rectangle {w}x{h}",
            frame.width, frame.height
        ))
        .into());
    }
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| RfbError::Decode("invalid PNG output size".into()))?;
    check_limit("decoded PNG bytes", size, limit)?;
    let mut buf = vec![0; size];
    let info = reader.next_frame(&mut buf).map_err(err)?;
    buf.truncate(info.buffer_size());
    Ok((buf, info.color_type.samples()))
}

#[cfg(test)]
#[path = "tight_tests.rs"]
mod tests;
