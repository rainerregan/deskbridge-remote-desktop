//! A synthetic desktop for tests, benchmarks and the host's test pattern.

/// A `width` x `height` RGBA page that looks like a desktop document: a
/// sidebar, rows of anti-aliased "text", and grainy photos. `scale` is 2 for
/// a Retina-sized page, 1 otherwise. The same arguments give the same page.
pub fn desktop_page(width: u32, height: u32, scale: u32) -> Vec<u8> {
    let (w, h, s) = (width, height, scale.max(1));
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut rnd = move |n: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % u64::from(n.max(1))) as u32
    };
    let mut px = [250u8, 250, 250, 255].repeat((w * h) as usize);
    let put = |px: &mut Vec<u8>, x: u32, y: u32, c: [u8; 3]| {
        if x < w && y < h {
            let i = ((y * w + x) * 4) as usize;
            px[i..i + 3].copy_from_slice(&c);
        }
    };
    for y in 0..h {
        for x in 0..(220 * s).min(w) {
            put(&mut px, x, y, [236, 239, 244]);
        }
    }
    // Photos: smooth colour with grain.
    let mut top = 120 * s;
    while top + 300 * s < h {
        for y in 0..300 * s {
            for x in 0..480 * s {
                let (fx, fy) = (x as f32 / (60.0 * s as f32), y as f32 / (45.0 * s as f32));
                let base = [
                    120.0 + 80.0 * fx.sin(),
                    110.0 + 70.0 * (fy + fx * 0.3).cos(),
                    90.0 + 60.0 * (fx * fy * 0.2).sin(),
                ];
                let grain = rnd(25) as f32 - 12.0;
                put(&mut px, 300 * s + x, top + y, base.map(|v| (v + grain).clamp(0.0, 255.0) as u8));
            }
        }
        top += 900 * s;
    }
    // Text: lines of words made of stroke "glyphs" with soft edges.
    let mut y = 8 * s;
    while y + 14 * s < h {
        for (left, right) in [(16 * s, 200 * s), (240 * s, w.saturating_sub(40 * s))] {
            if right <= left {
                continue;
            }
            let mut x = left;
            let end = left + rnd(right - left);
            while x + 60 * s < end {
                for _ in 0..2 + rnd(8) {
                    for _ in 0..2 + rnd(3) {
                        let vertical = rnd(2) == 0;
                        let (sx, sy) = (x + rnd(6 * s), y + rnd(10 * s));
                        let len = 3 * s + rnd(7 * s);
                        for t in 0..len {
                            let (gx, gy) = if vertical { (sx, sy + t) } else { (sx + t, sy) };
                            put(&mut px, gx, gy, [35, 35, 40]);
                            put(&mut px, gx + 1, gy, [140, 140, 145]);
                        }
                    }
                    x += 8 * s;
                }
                x += 5 * s;
            }
        }
        y += 20 * s;
    }
    px
}
