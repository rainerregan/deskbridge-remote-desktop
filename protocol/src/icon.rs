//! DeskBridge's icon, drawn by the program instead of shipped as a file:
//! two screens side by side, joined by a bridge.

/// How the icon is coloured.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Look {
    /// Blue screens on a rounded tile, for windows and app icons.
    Colour,
    /// Black shapes on nothing, for the Mac's menu bar, which tints them
    /// to suit a light or dark bar.
    Template,
}

/// The icon as `size` x `size` RGBA pixels, alpha not premultiplied.
pub fn rgba(size: u32, look: Look) -> Vec<u8> {
    const SAMPLES: u32 = 4; // per pixel, each way
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let u = (x as f32 + (sx as f32 + 0.5) / SAMPLES as f32) / size as f32;
                    let v = (y as f32 + (sy as f32 + 0.5) / SAMPLES as f32) / size as f32;
                    let [cr, cg, cb, ca] = colour_at(u, v, look);
                    r += cr * ca;
                    g += cg * ca;
                    b += cb * ca;
                    a += ca;
                }
            }
            let n = (SAMPLES * SAMPLES) as f32;
            let (r, g, b) = if a > 0.0 { (r / a, g / a, b / a) } else { (0.0, 0.0, 0.0) };
            pixels.extend([r, g, b, a / n].map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8));
        }
    }
    pixels
}

/// The icon as a PNG file, for the places that want a file (an app's icon
/// on a Mac). Not compressed: the tools that take it pack it themselves.
pub fn png(size: u32, look: Look) -> Vec<u8> {
    png_of(size, size, &rgba(size, look))
}

/// Any `width` x `height` RGBA picture as a PNG file.
pub fn png_of(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
    assert_eq!(pixels.len(), (width * height * 4) as usize, "four bytes for every pixel");
    // Every row starts with the number of its filter: 0, none.
    let mut rows = Vec::with_capacity(pixels.len() + height as usize);
    for row in pixels.chunks((width * 4) as usize) {
        rows.push(0);
        rows.extend_from_slice(row);
    }
    // A zlib stream of stored blocks, which hold at most 65535 bytes each.
    let mut data = vec![0x78, 0x01];
    let mut blocks = rows.chunks(0xffff).peekable();
    while let Some(block) = blocks.next() {
        data.push(u8::from(blocks.peek().is_none()));
        data.extend((block.len() as u16).to_le_bytes());
        data.extend((!(block.len() as u16)).to_le_bytes());
        data.extend_from_slice(block);
    }
    let (a, b) = rows.iter().fold((1u32, 0u32), |(a, b), byte| {
        let a = (a + u32::from(*byte)) % 65521;
        (a, (b + a) % 65521)
    });
    data.extend(((b << 16) | a).to_be_bytes());

    let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, 6, 0, 0, 0]); // 8 bits a channel, RGBA
    for (kind, body) in [(b"IHDR", &header[..]), (b"IDAT", &data[..]), (b"IEND", &[][..])] {
        file.extend((body.len() as u32).to_be_bytes());
        file.extend_from_slice(kind);
        file.extend_from_slice(body);
        file.extend(crc32(kind, body).to_be_bytes());
    }
    file
}

/// The checksum PNG puts after each chunk, over its name and contents.
fn crc32(kind: &[u8], body: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in kind.iter().chain(body) {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

/// Whether (u, v) is inside the rounded rectangle from (x0, y0) to (x1, y1).
fn in_box(u: f32, v: f32, [x0, y0, x1, y1]: [f32; 4], radius: f32) -> bool {
    let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let (hx, hy) = ((x1 - x0) / 2.0 - radius, (y1 - y0) / 2.0 - radius);
    let (dx, dy) = (((u - cx).abs() - hx).max(0.0), ((v - cy).abs() - hy).max(0.0));
    dx * dx + dy * dy <= radius * radius
}

/// The colour of the point (u, v), both from 0 to 1, as RGBA from 0 to 1.
fn colour_at(u: f32, v: f32, look: Look) -> [f32; 4] {
    // A template fills its square; the coloured icon sits on a tile.
    let (u, v) = match look {
        Look::Template => (u, v),
        Look::Colour => ((u - 0.5) * 1.42 + 0.5, (v - 0.5) * 1.42 + 0.5),
    };
    let screen = |u: f32, v: f32, x0: f32| {
        let outer = in_box(u, v, [x0, 0.20, x0 + 0.44, 0.62], 0.07);
        let glass = in_box(u, v, [x0 + 0.07, 0.27, x0 + 0.37, 0.55], 0.03);
        let stand = in_box(u, v, [x0 + 0.19, 0.62, x0 + 0.25, 0.74], 0.01)
            || in_box(u, v, [x0 + 0.10, 0.72, x0 + 0.34, 0.80], 0.035);
        (outer && !glass) || stand
    };
    // The bridge: an arch from one screen's glass to the other's.
    let (dx, dy) = (u - 0.5, (v - 0.47) * 1.5);
    let distance = (dx * dx + dy * dy).sqrt();
    let bridge = v < 0.47 && (0.105..0.165).contains(&distance);
    let shape = screen(u, v, 0.03) || screen(u, v, 0.53) || bridge;
    match look {
        Look::Template => [0.0, 0.0, 0.0, if shape { 1.0 } else { 0.0 }],
        Look::Colour => {
            let (u0, v0) = ((u - 0.5) / 1.42 + 0.5, (v - 0.5) / 1.42 + 0.5);
            if !in_box(u0, v0, [0.02, 0.02, 0.98, 0.98], 0.22) {
                [0.0, 0.0, 0.0, 0.0]
            } else if shape {
                [1.0, 1.0, 1.0, 1.0]
            } else {
                // A blue that deepens towards the bottom.
                [0.13 - 0.05 * v0, 0.47 - 0.14 * v0, 0.96 - 0.16 * v0, 1.0]
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_has_the_size_asked_for_and_something_in_it() {
        for look in [Look::Colour, Look::Template] {
            let pixels = rgba(32, look);
            assert_eq!(pixels.len(), 32 * 32 * 4);
            let opaque = pixels.as_chunks::<4>().0.iter().filter(|p| p[3] > 200).count();
            assert!((100..1024).contains(&opaque), "{look:?}: {opaque} solid pixels");
        }
        // A template is black on nothing: its corners are empty.
        let template = rgba(36, Look::Template);
        assert_eq!(template[3], 0);
        assert!(template.as_chunks::<4>().0.iter().all(|p| p[..3] == [0, 0, 0]));
        // The coloured icon's corners are cut off round.
        assert_eq!(rgba(64, Look::Colour)[3], 0);
    }

    #[test]
    fn the_png_is_one_a_reader_accepts() {
        // The checksum of an empty IEND chunk is the same in every PNG.
        assert_eq!(crc32(b"IEND", &[]), 0xae42_6082);
        let file = png(200, Look::Colour);
        assert_eq!(file[..8], *b"\x89PNG\r\n\x1a\n");
        assert_eq!(file[12..16], *b"IHDR");
        assert_eq!(file[16..24], [0, 0, 0, 200, 0, 0, 0, 200]);
        assert_eq!(file[file.len() - 8..file.len() - 4], *b"IEND");
        // 200 rows of 801 bytes need three stored blocks; only the last is marked final.
        let idat = &file[8 + 25 + 8..];
        assert_eq!(idat[..3], [0x78, 0x01, 0]);
        if let Some(folder) = std::env::var_os("DESKBRIDGE_ICON_PREVIEW") {
            let folder = std::path::PathBuf::from(folder);
            std::fs::write(folder.join("icon-colour.png"), png(256, Look::Colour)).unwrap();
            std::fs::write(folder.join("icon-small.png"), png(32, Look::Colour)).unwrap();
            std::fs::write(folder.join("icon-template.png"), png(44, Look::Template)).unwrap();
        }
    }
}
