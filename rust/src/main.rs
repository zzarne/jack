//! jack-rs binary entry point.
//!
//! Parse the CLI and rc layers, resolve the TOC, find/create the workdir,
//! then run the rip/encode pipeline and print a summary. (The TUI/web UIs
//! come in later slices; for now a plain summary is printed.)

use anyhow::Result;
use clap::Parser;

use jack_rs::{
    cdtime::CDTime,
    config::{self, Options},
    discid,
    metadata,
    pipeline,
    todo::{DaeStatus, EncStatus},
    toc, workdir,
};

#[tokio::main]
async fn main() -> Result<()> {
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

    // resolve the TOC (device TOC reading is postponed — see POSTPONED.md)
    let toc = match &opts.from_tocfile {
        Some(path) => toc::parse_cdrdao_toc(path)?,
        None => anyhow::bail!(
            "no --from-tocfile given; reading the TOC from a device is postponed (no cdrom drive)"
        ),
    };
    let ids = discid::from_toc(&toc);

    // report the TOC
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
            "  track {:2}  {}  {}  {} ch  pregap {}",
            t.number,
            kind,
            CDTime::from_blocks(t.length),
            t.channels,
            CDTime::from_blocks(t.pregap),
        );
    }

    // find/create the workdir
    let wd = workdir::find_or_create(&toc, &opts)?;
    println!(
        "workdir: {}{}",
        wd.path.display(),
        if wd.created { " (created)" } else { "" }
    );

    // query metadata (best-effort); the top match feeds the encoder pretags
    let cache = metadata::Cache::xdg();
    let mut pipe = pipeline::Pipeline::new(&toc, &opts, &wd.path);
    match metadata::query(opts.server.clone(), &ids, &toc, &cache).await {
        Ok(result) => {
            if let Some(release) = result.releases.first() {
                println!(
                    "metadata: {} - {} ({})",
                    release.artist,
                    release.album,
                    release.year.as_deref().unwrap_or("?")
                );
                pipe = pipe.with_release(release.clone());
            }
        }
        Err(e) => eprintln!(" *warning* metadata query failed: {e}"),
    }
    let report = pipe.run().await?;

    println!("The final status was:");
    for t in &report.tracks {
        println!(
            "  {:>2} {:<20} dae={:<8} enc={}",
            t.number,
            t.name,
            fmt_dae(t.dae),
            fmt_enc(t.enc),
        );
    }
    println!(
        "All done. {} track(s), {} error(s)",
        report.tracks.len(),
        report.errors
    );
    Ok(())
}

fn fmt_dae(s: DaeStatus) -> &'static str {
    match s {
        DaeStatus::Pending => "pending",
        DaeStatus::Reading => "reading",
        DaeStatus::Done => "done",
        DaeStatus::Failed => "FAILED",
    }
}

fn fmt_enc(s: EncStatus) -> &'static str {
    match s {
        EncStatus::Pending => "pending",
        EncStatus::Queued => "queued",
        EncStatus::Encoding => "encoding",
        EncStatus::Done => "done",
        EncStatus::Failed => "FAILED",
    }
}