//! jack-rs binary entry point.
//!
//! Parse the CLI and rc layers, then run either:
//! - **serve mode** (`--serve`): a multi-rip web session (tabs), or
//! - **terminal mode**: a single rip with a live terminal UI (dumb/curses TUI).
//!
//! Both resolve settings the same way (defaults < global rc < user rc < CLI)
//! and print the workdir/output/cache announcement; serve mode hands the rip
//! lifecycle to a [`SessionManager`] driven by the web UI, while terminal mode
//! runs one rip directly.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::Parser;

use jack_rs::{
    albumart,
    cdtime::CDTime,
    config::{self, Options},
    db, discid, metadata, pipeline,
    session::SessionManager,
    toc,
    ui::{self, Ui},
    web, workdir,
};

#[tokio::main]
async fn main() -> Result<()> {
    let cli = config::Cli::parse();

    // --version: the full verbose build info (build provenance + rustc +
    // copyright), then exit — an explicit query, independent of --quiet.
    if cli.version {
        print_version_info();
        return Ok(());
    }

    // startup banner: build provenance at a glance (which revision/build is
    // running — no guessing). Printed first; `--quiet` suppresses it.
    if !cli.quiet {
        print_banner();
    }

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

    // --serve: a multi-rip web session; otherwise a single rip with a TUI
    if opts.serve.is_some() {
        serve_mode(opts, paths.user, cli.quiet).await
    } else {
        terminal_mode(opts, cli.quiet).await
    }
}

/// Identifying details mirrored from the Python implementation's
/// `jack/version.py` — the Rust port shares jack's authorship, license and
/// home; only the version number is the port's own. The copyright *year* is
/// the year of the last commit (captured by build.rs), falling back to 2026.
const AUTHORS: &str = "Arne Zellentin, Pim Zandbergen";
const LICENSE: &str = "GPLv2";
const URL: &str = "https://github.com/jack-cli-cd-ripper/jack";

/// Print the startup banner: one short line of build provenance so it is
/// obvious at a glance which build is running — version-revision, dirty
/// flag, build type and build timestamp. The values are captured at compile
/// time by `build.rs`; each degrades to a placeholder rather than failing,
/// so the banner never breaks a run. Suppressed by `--quiet`.
///
/// e.g. `jack-rs v0.1.0-839aefeb[+dirty] debug, built 2026-12-13T18:24:40Z`
fn print_banner() {
    let rev = option_env!("JACK_GIT_REVISION").unwrap_or("unknown");
    let dirty = option_env!("JACK_GIT_DIRTY").unwrap_or("unknown");
    let ts = option_env!("JACK_BUILD_TIMESTAMP").unwrap_or("unknown");
    let profile = option_env!("JACK_BUILD_PROFILE").unwrap_or("unknown");
    let dirty_suffix = if dirty == "dirty" { "[+dirty]" } else { "" };
    println!(
        "jack-rs v{}-{}{} {}, built {}",
        env!("CARGO_PKG_VERSION"),
        rev,
        dirty_suffix,
        profile,
        ts
    );
}

/// `--version`: the full verbose build banner (everything the one-line
/// startup banner omits — branch, target, features) plus the rustc version
/// and jack's copyright / license / url, mirroring the Python
/// implementation's version details.
fn print_version_info() {
    let rev = option_env!("JACK_GIT_REVISION").unwrap_or("unknown");
    let dirty = option_env!("JACK_GIT_DIRTY").unwrap_or("unknown");
    let branch = option_env!("JACK_GIT_BRANCH").unwrap_or("unknown");
    let ts = option_env!("JACK_BUILD_TIMESTAMP").unwrap_or("unknown");
    let profile = option_env!("JACK_BUILD_PROFILE").unwrap_or("unknown");
    let target = option_env!("JACK_BUILD_TARGET").unwrap_or("unknown");
    let features = option_env!("JACK_FEATURES").unwrap_or("none");
    let rustc = option_env!("JACK_RUSTC_VERSION").unwrap_or("unknown");
    let year = option_env!("JACK_COPYRIGHT_YEAR").unwrap_or("2026");
    let dirty_suffix = if dirty == "dirty" { "[+dirty]" } else { "" };
    println!("jack-rs v{} ({profile} build)", env!("CARGO_PKG_VERSION"));
    println!("  revision   {rev}{dirty_suffix} on {branch}");
    println!("  built      {ts}");
    println!("  target     {target}");
    println!("  features   {features}");
    println!("  rustc      {rustc}");
    println!("  copyright  (C){year} {AUTHORS}");
    println!("  license    {LICENSE} · {URL}");
}

/// Serve mode: a multi-rip web session. The session owns the global config
/// plus a list of rip tabs; the web UI drives it (`+` adds a tab, Start runs a
/// rip, `x` closes it). With `--start-now`, the first rip is started
/// immediately instead of booting idle.
async fn serve_mode(opts: Options, rc_path: PathBuf, quiet: bool) -> Result<()> {
    // startup announcement: where the work goes and which settings influence it
    // (--quiet suppresses the informational announcements for clean scripted
    // output; the work itself is unaffected)
    if !quiet {
        let cache = metadata::Cache::xdg();
        println!(
            "workdir: {} root — each rip gets its own album dir via dir_template \"{}\"",
            opts.workdir.display(),
            opts.dir_template
        );
        println!(
            "output:  artifacts_with_tracks={} — {}",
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
    }

    // provenance database: where each disc/track's artifacts are recorded
    let db_path = db::Db::default_path();
    let database = Arc::new(
        db::Db::open(&db_path)
            .map_err(|e| anyhow::anyhow!("provenance db {}: {e}", db_path.display()))?,
    );
    if !quiet {
        println!(
            "db:      {} — artifact provenance (per disc/track)",
            db_path.display()
        );
    }

    let session = Arc::new(SessionManager::new(opts.clone(), rc_path, database));
    let addr = web::parse_serve_addr(opts.serve.as_deref().unwrap())?;
    web::spawn(addr, session.clone())?;

    // --start-now: read the TOC source and auto-start the first rip (skip idle)
    if opts.start_now {
        match session.add_new_tab(None).await {
            Ok(tab) => {
                let disc = tab.disc_id.clone();
                // wait for the fill stage (metadata + art), then start
                session.wait_filled(&disc).await.ok();
                if let Err(e) = session.start(&disc) {
                    eprintln!(" *warning* --start-now: {e}");
                }
            }
            Err(e) => eprintln!(" *warning* --start-now: {e}"),
        }
    }

    println!("web UI serving — press Ctrl-C to exit");
    let _ = tokio::signal::ctrl_c().await;
    Ok(())
}

/// Terminal mode: a single rip with a live terminal UI (backend chosen by the
/// `terminal` option: auto/curses/dumb). Resolves the TOC, queries metadata,
/// finalizes the workdir, then runs the rip pipeline.
async fn terminal_mode(opts: Options, quiet: bool) -> Result<()> {
    // resolve the TOC: from a cdrdao file, or (device mode) by querying the drive
    let toc = match &opts.from_tocfile {
        Some(path) => toc::parse_cdrdao_toc(path)?,
        None => toc::read_device_toc(&opts.device, opts.toc_effort.clone())?,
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
    if let Ok(result) = metadata::query(
        opts.server.clone(),
        &ids,
        &toc,
        &cache,
        opts.refresh_metadata,
    )
    .await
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
    // layout), the scratch dir is renamed to the album dir (`<workdir>/<dir_template>`)
    // and the metadata form file + fetched art are saved alongside the tracks;
    // otherwise the artifacts stay at the workdir root and metadata/art are
    // cache-only. The rename applies both to a freshly created workdir and to a
    // *found* one still carrying the generic `jack-<discid>` scratch name, so a
    // re-rip normalises the dir name (a user-chosen dir name is left alone).
    let scratch_named = wd
        .path
        .file_name()
        .map(|n| n.to_string_lossy().starts_with("jack-"))
        .unwrap_or(false);
    let out_dir = if opts.artifacts_with_tracks && (wd.created || scratch_named) {
        match &query_result {
            Some((release, _)) => {
                workdir::rename_to_template(&opts.workdir, &wd.path, &opts, release).unwrap_or_else(
                    |e| {
                        eprintln!(" *warning* output dir: {e}");
                        wd.path.clone()
                    },
                )
            }
            None => wd.path.clone(),
        }
    } else {
        wd.path.clone()
    };

    // state where the output goes and which settings influence it
    // (--quiet suppresses the informational announcements; the work is unaffected)
    if !quiet {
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
    }

    // shared cover-art state: the pipeline embeds it into tracks and the web
    // UI serves it at GET /cover; a runtime art refresh updates it in place
    let art_shared = Arc::new(std::sync::Mutex::new(None));
    // provenance database: where each disc/track's artifacts are recorded
    let db_path = db::Db::default_path();
    let database = Arc::new(
        db::Db::open(&db_path)
            .map_err(|e| anyhow::anyhow!("provenance db {}: {e}", db_path.display()))?,
    );
    if !quiet {
        println!(
            "db:      {} — artifact provenance (per disc/track)",
            db_path.display()
        );
    }
    // provenance: record the release (a library entry) — mirrors the serve
    // mode's run_rip; `dir` is the album dir relative to the workdir root (so
    // the library is movable), the metadata fields NULL until resolved.
    {
        let release = query_result.as_ref().map(|(r, _)| r);
        let dir_rel = out_dir.strip_prefix(&opts.workdir).unwrap_or(&out_dir);
        let dir = if dir_rel.as_os_str().is_empty() {
            ".".to_string()
        } else {
            dir_rel.to_string_lossy().into_owned()
        };
        let rec = db::ReleaseRecord {
            disc_id: ids.musicbrainz.clone(),
            artist: release.map(|r| r.artist.clone()),
            album: release.map(|r| r.album.clone()),
            year: release.and_then(|r| r.year.clone()),
            genre: release.and_then(|r| r.genre.clone()),
            dir,
            art_path: None,
        };
        if let Err(e) = database.upsert_release(&rec) {
            eprintln!(" *warning* provenance db: {e}");
        }
    }
    let mut pipe = pipeline::Pipeline::new(&toc, &opts, &out_dir)
        .with_shared_art(art_shared.clone())
        .with_db(database);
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
    // control channel for pipeline control (curses keys): the UI sends
    // abort/refresh, the pipeline receives them
    let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel::<pipeline::Control>();
    pipe = pipe.with_control(control_rx);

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

    Ok(())
}
