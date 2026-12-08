use flate2::{Compress, Compression, FlushCompress};

use super::*;

fn compact(n: usize) -> Vec<u8> {
    if n < 0x80 {
        vec![n as u8]
    } else if n < 0x4000 {
        vec![(n & 0x7f) as u8 | 0x80, (n >> 7) as u8]
    } else {
        vec![
            (n & 0x7f) as u8 | 0x80,
            ((n >> 7) & 0x7f) as u8 | 0x80,
            (n >> 14) as u8,
        ]
    }
}

/// One zlib stream shared by consecutive rectangles, sync-flushed per rectangle like a server.
fn deflate(z: &mut Compress, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 64);
    z.compress_vec(data, &mut out, FlushCompress::Sync).unwrap();
    out
}

fn run(t: &mut Tight, bytes: &[u8], rect: Rect, fb: &mut Framebuffer) -> Drawn {
    let mut r = Reader::new(bytes);
    let d = t.rect(&mut r, rect, fb).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(r.pos(), bytes.len(), "consumed the whole rectangle");
    d
}

#[test]
fn png_tile() {
    let (w, h) = (5u32, 3u32);
    let rgb: Vec<u8> = (0..w * h).flat_map(|i| [i as u8 * 10, 100, 200]).collect();
    let mut png_bytes = Vec::new();
    {
        let mut e = png::Encoder::new(&mut png_bytes, w, h);
        e.set_color(png::ColorType::Rgb);
        e.set_depth(png::BitDepth::Eight);
        e.write_header().unwrap().write_image_data(&rgb).unwrap();
    }
    let mut msg = vec![0xA0];
    msg.extend(compact(png_bytes.len()));
    msg.extend(&png_bytes);
    let mut fb = Framebuffer::new(10, 10);
    run(&mut Tight::default(), &msg, Rect::new(1, 1, 5, 3), &mut fb);
    assert_eq!(fb.pixel(1, 1), Some([0, 100, 200, 255]));
    assert_eq!(fb.pixel(5, 3), Some([140, 100, 200, 255]));
    assert_eq!(fb.take_damage(), [Rect::new(1, 1, 5, 3)], "what it drew");
    assert!(matches!(
        decode_png(&png_bytes, 6, 3),
        Err(Stop::Fail(RfbError::Decode(_)))
    ));
}

#[test]
fn jpeg_tile() {
    let jpeg = include_bytes!("../testdata/red16x8.jpg");
    let mut msg = vec![0x90];
    msg.extend(compact(jpeg.len()));
    msg.extend(jpeg);
    let mut fb = Framebuffer::new(16, 8);
    run(&mut Tight::default(), &msg, Rect::new(0, 0, 16, 8), &mut fb);
    let p = fb.pixel(8, 4).unwrap();
    // Solid (200, 30, 40) through JPEG at quality 95.
    assert!(
        p[0].abs_diff(200) <= 3 && p[1].abs_diff(30) <= 3 && p[2].abs_diff(40) <= 3,
        "{p:?}"
    );
    assert!(matches!(
        decode_jpeg(jpeg, 17, 8),
        Err(Stop::Fail(RfbError::Decode(_)))
    ));
}

/// VMware's `B` tile rebuilds a JPEG from the start of the previous one: here the whole
/// fixture, its size re-inserted, at another place. A tile that can't be rebuilt is skipped.
#[test]
fn vmware_b_tile_reuses_the_previous_jpeg() {
    let jpeg = include_bytes!("../testdata/red16x8.jpg");
    let mut t = Tight::default();
    let mut fb = Framebuffer::new(32, 8);
    let mut msg = vec![0x90];
    msg.extend(compact(jpeg.len()));
    msg.extend(jpeg);
    run(&mut t, &msg, Rect::new(0, 0, 16, 8), &mut fb);
    // Up to the frame header's size (offset 163), the size itself, then the rest.
    let program = [&[1, 163, 2, 4, 0, 8, 0, 16, 1, 255][..], &[1, 212, 3]].concat();
    assert_eq!(163 + 4 + 255 + 212, jpeg.len());
    let mut msg = vec![0xB0];
    msg.extend(compact(program.len()));
    msg.extend(&program);
    assert!(matches!(
        run(&mut t, &msg, Rect::new(16, 0, 16, 8), &mut fb),
        Drawn::Yes
    ));
    let p = fb.pixel(24, 4).unwrap();
    assert!(p[0].abs_diff(200) <= 3 && p[1].abs_diff(30) <= 3, "{p:?}");
    let broken = [0xB0, 2, 7, 0];
    assert!(matches!(
        run(&mut t, &broken, Rect::new(16, 0, 16, 8), &mut fb),
        Drawn::Skipped(_)
    ));
}

#[test]
fn broken_jpeg_is_skipped_not_fatal() {
    let mut msg = vec![0x90, 4];
    msg.extend([1, 2, 3, 4]);
    let mut fb = Framebuffer::new(4, 4);
    assert!(matches!(
        run(&mut Tight::default(), &msg, Rect::new(0, 0, 4, 4), &mut fb),
        Drawn::Skipped(_)
    ));
}

#[test]
fn basic_copy_filter_across_two_rects_on_one_stream() {
    let mut z = Compress::new(Compression::default(), true);
    let mut t = Tight::default();
    let mut fb = Framebuffer::new(4, 4);
    for (i, colour) in [[1u8, 2, 3], [7, 8, 9]].into_iter().enumerate() {
        let raw: Vec<u8> = std::iter::repeat_n(colour, 8).flatten().collect(); // 4x2
        let data = deflate(&mut z, &raw);
        let mut msg = vec![0x00]; // stream 0, no filter byte => copy
        msg.extend(compact(data.len()));
        msg.extend(&data);
        run(&mut t, &msg, Rect::new(0, (i * 2) as u16, 4, 2), &mut fb);
    }
    assert_eq!(fb.pixel(3, 1), Some([1, 2, 3, 255]));
    assert_eq!(fb.pixel(0, 3), Some([7, 8, 9, 255]));
}

#[test]
fn basic_two_colour_palette() {
    // 9x2: row 0 alternates, row 1 all second colour. 2 bytes per row, 4 bytes total (< 12: raw).
    let msg = [
        0x40,
        0x01,
        1,
        10,
        20,
        30,
        40,
        50,
        60,
        0b0101_0101,
        0b0000_0000,
        0xff,
        0x80,
    ];
    let mut fb = Framebuffer::new(9, 2);
    run(&mut Tight::default(), &msg, Rect::new(0, 0, 9, 2), &mut fb);
    assert_eq!(fb.pixel(0, 0), Some([10, 20, 30, 255]));
    assert_eq!(fb.pixel(1, 0), Some([40, 50, 60, 255]));
    assert_eq!(fb.pixel(8, 0), Some([10, 20, 30, 255]));
    assert_eq!(fb.pixel(8, 1), Some([40, 50, 60, 255]));
}

#[test]
fn basic_gradient_filter() {
    // A 3×2 gradient-filter rectangle on stream 1. The fixed zlib payload includes
    // negative residuals that wrap around a byte and a predictor that clamps to zero.
    let msg = [
        0x50, 0x02, 0x1b, 0x78, 0x9c, 0xe2, 0xe2, 0xe2, 0xfa, 0x2d, 0x22, 0x27, 0x29, 0x67, 0xf4,
        0xed, 0xf7, 0x37, 0x49, 0x86, 0xdf, 0x67, 0x4f, 0x9a, 0x02, 0x00, 0x00, 0x00, 0xff, 0xff,
    ];
    let img = [
        [10, 10, 10, 255],
        [5, 30, 40, 255],
        [30, 60, 90, 255],
        [0, 5, 0, 255],
        [25, 25, 25, 255],
        [255, 0, 128, 255],
    ];
    let mut fb = Framebuffer::new(3, 2);
    run(&mut Tight::default(), &msg, Rect::new(0, 0, 3, 2), &mut fb);
    for (i, pixel) in img.into_iter().enumerate() {
        assert_eq!(fb.pixel((i % 3) as u16, (i / 3) as u16), Some(pixel));
    }
}
