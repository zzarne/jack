//! jack-rs binary entry point.
//!
//! Parse the CLI and rc layers, resolve the TOC, find/create the workdir,
//! then run the rip/encode pipeline with a live UI (dumb/curses TUI and/or
//! the web UI via --serve) and print a summary.

use anyhow::Result;
use clap::Parser;

use jack_rs::{
    albumart,
    cdtime::CDTime,
    config::{self, Options},
    discid,
    metadata,
    pipeline,
    toc,
    ui::{self, Ui},
    web, workdir,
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

    // resolve the TOC: from a cdrdao file, or (device mode) by querying the drive
    let toc = match &opts.from_tocfile {
        Some(path) => toc::parse_cdrdao_toc(path)?,
        None => toc::read_device_toc(&opts.device)?,
    };
    let ids = discid::from_toc(&toc);

    // report the TOC (device mode shows the device; image mode the shared
    // image file, or "mixed" when tracks span several images)
    let image = match &opts.from_image {
        None => opts.device.clone(),
        Some(_) => toc
            .image_file()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "mixed".to_string()),
    };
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

    // query metadata (best-effort) before finalizing the layout: the album
    // dir name comes from the release via `dir_template`. The top match
    // feeds the encoder pretags, the tags, and the web UI's cover.
    let cache = metadata::Cache::xdg();
    let mut query_result = None;
    let mut art_files = Vec::new();
    if let Ok(result) =
        metadata::query(opts.server.clone(), &ids, &toc, &cache, opts.refresh_metadata).await
        && let Some(release) = result.releases.first()
    {
        if opts.fetch_albumart {
            art_files = albumart::fetch_cover_art_files(release, &opts.discogs_token)
                .await
                .unwrap_or_default();
        }
        query_result = Some((release.clone(), result));
    }

    // finalize the output dir: with `artifacts_with_tracks` (the original's
    // layout), a freshly created scratch dir is renamed to the album dir
    // (`<workdir>/<dir_template>`) and the metadata form file + fetched art
    // are saved alongside the tracks; otherwise the artifacts stay at the
    // workdir root and metadata/art are cache-only.
    let out_dir = if wd.created && opts.artifacts_with_tracks {
        match &query_result {
            Some((release, _)) => workdir::rename_to_template(
                &opts.workdir,
                &wd.path,
                &opts,
                release,
            )
            .unwrap_or_else(|e| {
                eprintln!(" *warning* output dir: {e}");
                wd.path.clone()
            }),
            None => wd.path.clone(),
        }
    } else {
        wd.path.clone()
    };

    // state where the output goes and which settings influence it
    println!(
        "workdir: {}{}",
        out_dir.display(),
        if wd.created { " (created)" } else { "" }
    );
    println!(
        "output:  {} root; album dir via dir_template \"{}\"; artifacts_with_tracks={} — {}",
        opts.workdir.display(),
        opts.dir_template,
        opts.artifacts_with_tracks,
        if opts.artifacts_with_tracks {
            "progress/toc/metadata + art jpgs alongside the tracks"
        } else {
            "progress/toc at the root, tracks in dir_template subdirs; metadata + art cache-only"
        }
    );
    println!(
        "cache:   {} — metadata + album art (no re-download after restart)",
        cache.dir().display()
    );

    // shared cover-art state: the pipeline embeds it into tracks and the web
    // UI serves it at GET /cover; a runtime art refresh updates it in place
    let art_shared = std::sync::Arc::new(std::sync::Mutex::new(None));
    let mut pipe = pipeline::Pipeline::new(&toc, &opts, &out_dir)
        .with_shared_art(art_shared.clone());
    if let Some((release, result)) = &query_result {
        pipe = pipe.with_release(release.clone());
        // embed the first fetched file (CAA preferred, as the original does)
        if let Some(first) = art_files.first() {
            pipe = pipe.with_album_art(first.art.clone());
        }
        // alongside-the-tracks artifacts (the original's layout)
        if opts.artifacts_with_tracks {
            let stem = match opts.server {
                config::MetadataServer::Musicbrainz => "jack.musicbrainz",
                _ => "jack.freedb",
            };
            if let Err(e) = metadata::write_form_file(&out_dir, stem, &ids.musicbrainz, result) {
                eprintln!(" *warning* metadata form file: {e}");
            }
            if !art_files.is_empty()
                && let Err(e) = albumart::save_art_files(&out_dir, &art_files)
            {
                eprintln!(" *warning* album art files: {e}");
            }
        }
    }
    // control channel for pipeline control (curses keys + web UI controls):
    // the UIs send pause/resume/refresh, the pipeline receives them
    let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel::<pipeline::Control>();
    pipe = pipe.with_control(control_rx);

    // web UI (if --serve given): runs alongside the terminal UI; settings
    // edits are persisted to the user rc; the cloned control sender lets the
    // web page pause/resume the pipeline too
    if let Some(spec) = &opts.serve {
        let addr = web::parse_serve_addr(spec)?;
        web::spawn(
            addr,
            pipe.status_sender(),
            paths.user.clone(),
            opts.clone(),
            art_shared.clone(),
            control_tx.clone(),
        )?;
    }

    // run the pipeline with a UI rendering live status (backend chosen by the
    // `terminal` option: auto/curses/dumb)
    let status_rx = pipe.subscribe();
    let (rep_tx, rep_rx) = tokio::sync::oneshot::channel();
    let mut backend = ui::pick_backend(opts.terminal.clone(), control_tx);
    let ui_task = tokio::spawn(async move {
        if let Err(e) = backend.run(status_rx, rep_rx).await {
            eprintln!(" *warning* UI: {e}");
        }
    });
    let report = pipe.run().await?;
    let _ = rep_tx.send(report);
    ui_task.await.ok();

    // With --serve, keep the web UI alive after the rip so it can be browsed
    // at leisure (the track table and settings stay usable); Ctrl-C exits.
    if opts.serve.is_some() {
        println!("web UI still serving — press Ctrl-C to exit");
        let _ = tokio::signal::ctrl_c().await;
    }
    Ok(())
}