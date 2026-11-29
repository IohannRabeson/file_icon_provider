# File Icon Provider

[![version](https://img.shields.io/crates/v/file_icon_provider.svg)](https://crates.io/crates/file_icon_provider)
[![Documentation](https://docs.rs/file_icon_provider/badge.svg)](https://docs.rs/file_icon_provider)

**File Icon Provider** is a cross-platform Rust library designed to simplify the retrieval of file icons on Windows, MacOS and Linux (Gnome).

Use the `get_file_icon` function to retrieve the icon for a specific file path.

## Examples
```rust
//! Extract and save the system icon associated with any file.
//!
//! Usage: cargo run --example save_icon <source_file> <output_name>
//! Example: cargo run --example save_icon document.pdf icon.png

use file_icon_provider::get_file_icon;
use clap::Parser;
use image::{DynamicImage, RgbaImage};
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Retrieve and save the icon associated with any file.", long_about = None)]
struct Cli {
    /// The file we want to extract the icon.
    file_path: PathBuf,
    /// The file path of the extracted image.
    output_path: PathBuf,
}

fn main() {
    let cli = Cli::parse();
    let icon = get_file_icon(cli.file_path, 32).expect("Failed to get icon");
    let image = RgbaImage::from_raw(icon.width, icon.height, icon.pixels)
        .map(DynamicImage::ImageRgba8)
        .expect("Failed to convert Icon to Image");

    match image.save_with_format(&cli.output_path, image::ImageFormat::Png) {
        Err(error) => {
            println!("Failed to save the image: {}", error);
        }
        _ => println!("Saved image: '{}'", cli.output_path.display()),
    }
}
```

Examples are available in the `examples` directory.

## Linux Support

The icon theme is read from `org.gnome.desktop.interface`, `gtk-3.0/settings.ini`, `gtk-4.0/settings.ini` or `kdeglobals`, with `Adwaita` as default and `hicolor` as fallback.  
SVG icons require the librsvg GdkPixbuf loader (`librsvg2-common` on Debian and Ubuntu).

## Installation

On Linux you need to install theses packages:
```
sudo apt install libegl-mesa0 libglib2.0-dev libgdk-pixbuf-2.0-dev librsvg2-common
```
