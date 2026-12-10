//! jack-rs binary entry point.
//!
//! Slice 1 (domain core): parse the CLI and report a cdrdao TOC when one
//! is given. Pipeline and UI come in later slices.

use std::path::PathBuf;

use clap::Parser;

use jack_rs::cdtime::CDTime;
use jack_rs::toc;

/// Extract audio from a CD and encode it using 3rd-party software.
#[derive(Parser, Debug)]
#[command(name = "jack", version, about)]
struct Cli {
    /// Read another toc file which may point to an image file
    #[arg(short = 'f', long)]
    from_tocfile: Option<PathBuf>,

    /// Read audio from an image file
    #[arg(short = 'F', long)]
    from_image: bool,

    /// Use which encoder
    #[arg(short = 'E', long, default_value = "oggenc")]
    encoder_name: String,

    /// Where to create directories and put the files
    #[arg(short = 'w', long, default_value = ".")]
    workdir: PathBuf,

    /// Never ask questions; only use metadata from a single exact match
    #[arg(long)]
    non_interactive: bool,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if let Some(path) = cli.from_tocfile.as_deref() {
        let toc = toc::parse_cdrdao_toc(path)?;
        let ids = jack_rs::discid::from_toc(&toc);
        let image = toc
            .image_file()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "mixed".to_string());
        println!(
            "{} tracks, {} blocks total, image: {}",
            toc.entries.len(),
            toc.end_pos,
            image
        );
        println!(
            "disc ids: musicbrainz={} freedb={}",
            ids.musicbrainz, ids.freedb
        );
        for t in &toc.entries {
            let kind = if t.is_ripped() { "audio" } else { "data" };
            println!(
                "  track {:2}  {}  {}  {} ch  pregap {}  {}",
                t.number,
                kind,
                CDTime::from_blocks(t.length),
                t.channels,
                CDTime::from_blocks(t.pregap),
                t.image_name
                    .as_deref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            );
        }
        println!(
            "encoder: {}, workdir: {}, from-image: {}, non-interactive: {}",
            cli.encoder_name,
            cli.workdir.display(),
            cli.from_image,
            cli.non_interactive,
        );
    }

    Ok(())
}