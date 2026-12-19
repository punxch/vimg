use resvg::{tiny_skia, usvg};
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=assets/gridthumb.svg");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let tree = usvg::Tree::from_data(
        include_bytes!("assets/gridthumb.svg"),
        &usvg::Options::default(),
    )
    .unwrap();
    let sizes = [16u32, 24, 32, 48, 64, 128, 256];
    let mut ico = vec![0, 0, 1, 0, sizes.len() as u8, 0];
    let mut images = Vec::new();
    for side in sizes {
        let mut canvas = tiny_skia::Pixmap::new(side, side).unwrap();
        let scale = side as f32 / tree.size().width();
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut canvas.as_mut(),
        );
        let png = canvas.encode_png().unwrap();
        if side == 128 {
            fs::write(out.join("gridthumb.png"), &png).unwrap();
        }
        let offset = 6 + 16 * sizes.len() + images.len();
        ico.extend([side as u8, side as u8, 0, 0, 1, 0, 32, 0]);
        ico.extend((png.len() as u32).to_le_bytes());
        ico.extend((offset as u32).to_le_bytes());
        images.extend(png);
    }
    ico.extend(images);
    let path = out.join("gridthumb.ico");
    fs::write(&path, ico).unwrap();
    if env::var("CARGO_CFG_TARGET_OS").unwrap() == "windows" {
        winresource::WindowsResource::new()
            .set_icon(path.to_str().unwrap())
            .set("ProductName", "Gridthumb")
            .set("FileDescription", "Gridthumb Desktop")
            .compile()
            .unwrap();
    }
}
