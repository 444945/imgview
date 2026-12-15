//! Generates `imgview.desktop` next to the binary (target/<profile>/), listing
//! exactly the MIME types this build can open. Installing it is optional:
//!   install -Dm644 target/release/imgview.desktop ~/.local/share/applications/imgview.desktop

use std::{env, fs, path::PathBuf};

const MIME: &[&str] = &[
    "image/png", "image/apng", "image/jpeg", "image/pjpeg", "image/gif", "image/webp",
    "image/avif", "image/jxl", "image/bmp", "image/x-bmp", "image/x-ms-bmp", "image/x-icon",
    "image/vnd.microsoft.icon", "image/tiff", "image/x-tga", "image/x-targa",
    "image/x-portable-anymap", "image/x-portable-bitmap", "image/x-portable-graymap",
    "image/x-portable-pixmap", "image/x-portable-arbitrarymap", "image/vnd.radiance",
    "image/x-hdr", "image/x-exr", "image/x-dds", "image/qoi", "image/x-qoi",
];
const SVG_MIME: &[&str] = &["image/svg+xml", "image/svg+xml-compressed"];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let mut mime: Vec<&str> = MIME.to_vec();
    if env::var_os("CARGO_FEATURE_SVG").is_some() {
        mime.extend(SVG_MIME);
    }
    let desktop = format!(
        "[Desktop Entry]
Type=Application
Name=imgview
GenericName=Image Viewer
Comment={comment}
Exec=imgview %F
TryExec=imgview
Icon=image-x-generic
Terminal=false
Categories=Graphics;Viewer;2DGraphics;RasterGraphics;
Keywords=image;picture;photo;viewer;gif;avif;webp;jxl;
MimeType={mime};
StartupWMClass=imgview
StartupNotify=true
",
        comment = env::var("CARGO_PKG_DESCRIPTION").unwrap_or_default(),
        mime = mime.join(";"),
    );
    // OUT_DIR is target/<profile>/build/imgview-<hash>/out.
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    if let Some(profile_dir) = out.ancestors().nth(3) {
        let path = profile_dir.join("imgview.desktop");
        let _ = fs::write(&path, desktop);
        // Builds with other features share this file; rerun if one rewrote it.
        println!("cargo:rerun-if-changed={}", path.display());
    }
}
