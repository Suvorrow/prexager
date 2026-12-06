// SPDX-FileCopyrightText: 2025 Mikhail Suvorau (Suvorrow) <suvoraum@gmail.com>
// SPDX-License-Identifier: GPL-3.0-only

use rsass::{
    compile_scss_path,
    output::{Format, Style},
};
use std::{
    env,
    path::{Path, PathBuf},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src"); // Cargo scans directories recursively:
    // catches edits AND added/removed partials
    let css = compile_scss_path(
        Path::new("src/style.scss"),
        Format {
            style: Style::Compressed,
            ..Default::default()
        },
    )?;
    std::fs::write(
        PathBuf::from(env::var("OUT_DIR")?).join("compiled_styles.css"),
        css,
    )?;
    Ok(())
}
