//! Gives the Windows program its icon: the one the protocol crate draws,
//! in the sizes Explorer and the taskbar ask for.

#[cfg(windows)]
#[allow(dead_code)]
#[path = "../protocol/src/icon.rs"]
mod icon;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../protocol/src/icon.rs");
    #[cfg(windows)]
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let path = std::path::Path::new(&std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR")).join("deskbridge.ico");
        std::fs::write(&path, ico(&[16, 24, 32, 48, 64, 256])).expect("the icon can be written");
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon(&path.to_string_lossy()).set("ProductName", "DeskBridge").set("FileDescription", "DeskBridge");
        // The program works without its icon: a PC that cannot compile
        // resources still builds it.
        if let Err(e) = resource.compile() {
            println!("cargo:warning=DeskBridge.exe gets no icon: {e}");
        }
    }
}

/// An .ico file holding the icon at each of `sizes` pixels.
#[cfg(windows)]
fn ico(sizes: &[u32]) -> Vec<u8> {
    let pictures: Vec<(u32, Vec<u8>)> = sizes.iter().map(|&size| (size, picture(size))).collect();
    let mut file = vec![0, 0, 1, 0];
    file.extend((pictures.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * pictures.len();
    for (size, data) in &pictures {
        // One byte each for width and height, where 0 stands for 256.
        file.extend([*size as u8, *size as u8, 0, 0]);
        file.extend(1u16.to_le_bytes()); // colour planes
        file.extend(32u16.to_le_bytes()); // bits per pixel
        file.extend((data.len() as u32).to_le_bytes());
        file.extend((offset as u32).to_le_bytes());
        offset += data.len();
    }
    for (_, data) in pictures {
        file.extend(data);
    }
    file
}

/// One size of the icon as .ico stores it: a bitmap whose rows run from
/// the bottom up, blue first, followed by a mask that says nothing (the
/// alpha channel does that job).
#[cfg(windows)]
fn picture(size: u32) -> Vec<u8> {
    let pixels = icon::rgba(size, icon::Look::Colour);
    let mut data = Vec::new();
    data.extend(40u32.to_le_bytes()); // size of this header
    data.extend(size.to_le_bytes());
    data.extend((size * 2).to_le_bytes()); // picture and mask together
    data.extend(1u16.to_le_bytes());
    data.extend(32u16.to_le_bytes());
    data.extend([0; 24]); // not compressed; the rest is unused
    for row in pixels.chunks((size * 4) as usize).rev() {
        for pixel in row.chunks(4) {
            data.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    let mask_row = size.div_ceil(32) * 4;
    data.resize(data.len() + (mask_row * size) as usize, 0);
    data
}
