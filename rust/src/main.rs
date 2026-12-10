//! jack-rs binary entry point.
//!
//! Slice 1 (domain core): parse the CLI and report a cdrdao TOC when one
//! is given. Pipeline and UI come in later slices.

use anyhow::Result;
use clap::Parser;

use jack_rs::{
    cdtime::CDTime,
    config::{self, Options},
    discid, toc,
};

fn main() -> Result<()> {
    let cli = config::Cli::parse();

    // config layers: defaults < global rc < user rc < CLI (see config.rs)
    let paths = config::rc_paths_from_env();
    let (global, user, mut warnings) = config::load_rc_layers(&paths);
    let (opts, mut opt_warnings) = Options::from_parts(&cli, &global, &user);
    warnings.append(&mut opt_warnings);
    for w in &warnings {
        eprintln!(" *warning* {w}");
    }

    // config verbs act and exit, as in the original
    if !cli.get.is_empty() {
        for key in &cli.get {
            match opts.get(key) {
                Some(value) => println!("{key}: {value}"),
                None => anyhow::bail!("unknown config option: {key}"),
            }
        }
        return Ok(());
    }
    if cli.save {
        config::write_rc(&paths.user, &opts.rc_entries())?;
        println!("saved options to {}", paths.user.display());
        return Ok(());
    }

    // slice behaviour: report the TOC when one is given
    if let Some(path) = opts.from_tocfile.as_deref() {
        let toc = toc::parse_cdrdao_toc(path)?;
        let ids = discid::from_toc(&toc);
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
        let image_mode = match &opts.from_image {
            None => "device".to_string(),
            Some(None) => "image (inferred)".to_string(),
            Some(Some(p)) => format!("image ({})", p.display()),
        };
        println!(
            "encoder: {}, workdir: {}, source: {}, non-interactive: {}",
            opts.encoder_name,
            opts.workdir.display(),
            image_mode,
            opts.non_interactive,
        );
    }

    Ok(())
}