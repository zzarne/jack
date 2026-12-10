# jack-rs

A clean reimplementation of [Jack](https://github.com/jack-cli-cd-ripper/jack), the
command-line CD ripper, in Rust.

Jack extracts audio from a CD (or a disc image), encodes it with 3rd-party
encoders, and augments it with metadata from MusicBrainz / freedb. This port
keeps the familiar CLI but rebuilds the internals around a clean separation of
domain logic, pipeline, and user interfaces. Correctness and Rust best
practices take precedence over compatibility with the Python original; features
that make no sense today are dropped.

**Status:** early implementation. See `PROGRESS.md` (gitignored) for the
current state.

## Architecture

Three layers, dependencies point downwards only:

```
ui/          TUI (dumb + ratatui)   web (axum + SSE)     cli (clap)
   │
pipeline/    workdir discovery · todo generation · progress log ·
   │         rip/encode orchestration (tokio subprocess pipeline)
   │
domain/      TOC model · cdrdao TOC parser · CDTime · disc IDs ·
             metadata (MusicBrainz/freedb clients, cache) ·
             config/rc/XDG · naming/tagging/album-art rules
```

### Domain (no I/O policy, pure logic + typed models)

- `cdtime` — `mm:ss:ff` ↔ blocks (75 blocks/s CDDA). Replaces `cdtime.py`
  (which has a buggy setattr-driven state machine) with a plain value type.
- `toc` — `TocEntry` / `Toc` and the **cdrdao TOC parser** (the file format
  used by `--from-tocfile`; note: cdrdao syntax, *not* cuesheet). Models the
  original's "virtual track 0" pregap handling explicitly: a track's `START`
  value becomes its `pregap`, shifted off `start`/`length` and added to the
  previous track.
- `discid` — MusicBrainz and freedb disc-ID computation in pure Rust
  (SHA-1 + custom base64 for MB; sector-sum for freedb). No libdiscid FFI
  needed for image/file mode; device mode can add the `discid` crate later.
- `metadata` — MusicBrainz web-service-2 client (disc-id + TOC query, release
  selection, JSON cache) and gnudb/freedb cddb.cgi client. Replaces
  `exec()`/`eval()`-driven form files with typed records + serde JSON cache.
- `config` — option definitions (clap), rc-file read/write/merge, XDG paths.
  Precedence: defaults < global rc < user rc < CLI (same as original).
  First run imports `~/.jack4rc`/`~/.jack3rc` (and legacy `~/.jackrc`), then
  stores everything per XDG rules.
- `naming` — rename/dir templates (`%a - %l - %n - %t` style), char filters
  (typed, not `exec`'d Python), m3u generation.
- `tagging` — post-encode tagging via `lofty` (ID3v2.4, Vorbis comments, MP4
  atoms, FLAC) incl. MusicBrainz extended tags; album-art fetch (CAA/iTunes/
  Discogs) and embed.

### Pipeline

- `workdir` — find/create the `jack-<discid>` working directory (scan dirs,
  `--workdir`, `--scan-dirs`), write/read `jack.toc` + metadata form files.
- `todo` — track filtering (data tracks), `--tracks "1,3,5-9,12-"` ranges,
  transcode candidates.
- `progress` — append-only progress log (`jack.progress`) with the original's
  `/|\` separator states; re-parsed on start to resume.
- `rip` — ripper abstraction: `cdparanoia` subprocess for device mode, and a
  pure-Rust **image reader** (`.wav`/`.bin`/`.cdr`/`.raw`, 44.1 kHz/16-bit/
  stereo big-endian CDDA, byte-swap option, pregap extraction) for file mode.
- `encode` — pluggable encoder trait with command templates per format
  (oggenc, lame, flac, fdkaac), CBR/VBR options, pretag placeholders,
  on-the-fly piping, transcode chain (decoder → encoder).
- Orchestration: tokio tasks with bounded concurrency (`--encoders`,
  `--read-ahead`, `--max-load`), status-line parsing from child processes,
  keyboard control (quit/pause/resume), periodic status updates. Replaces the
  original's single-threaded `select()` + global state with channels and
  owned state; the UI layer subscribes to a status event stream, which also
  feeds the web UI.

### User interfaces

- **TUI** — same overall look as the original. Two backends behind one trait:
  `dumb` (line-based output per update interval; the good early step) and
  `curses` (ratatui; the final reference — per-track status lines, options
  line, help window, bottom line with space/queue/ETA/errors).
- **Web UI** — `--serve [ip:]port` (e.g. `--serve localhost:2424`): modern
  reactive UI via axum + server-sent events. Minimal features: live view of
  ripping activity and settings editing. Metadata is queried first; artist,
  album, track names and main cover art are shown early.

## CLI

Mirrors the original option names (`--from-tocfile/-f`, `--from-image/-F`,
`--encoder-name/-E`, `--server`, `--workdir/-w`, …) parsed with clap; boolean
options are negatable (`--no-vbr` etc.). One-shot operation modes (`--todo`,
`--check-toc`, `--repair-toc`, `--save`, `--get`, …) behave as in the
original. Dropped/renamed where the Python original's semantics were unclear
(see `DECISIONS.md`).

## Building & running

Toolchain lives in the workspace (no system installs):

```sh
source ~/workspace/.cargo/env        # rustup 1.100, RUSTUP_HOME/CARGO_HOME in workspace
cd ~/workspace/jack/rust
cargo test && cargo run -- --help
```

Testbed for the original Python implementation (for TUI comparison):
`~/workspace/testbed-orig/` (venv + deps/local with libdiscid, cdparanoia,
flac). Disc image: `~/workspace/rip/` (`data.toc` cdrdao-style + `data.bin`).

## Testing

Unit tests per module (TDD where sensible): CDTime conversions, cdrdao TOC
parsing (incl. pregap/SILENCE/START), disc-ID computation against known
vectors, todo-range parsing, naming templates, config precedence, image
reader sector math. Integration tests run the binary against the `rip/`
image with `--non-interactive`.

## Process docs (gitignored)

`PLAN.md` (the assignment), `PROGRESS.md`, `DECISIONS.md`, `POSTPONED.md`.