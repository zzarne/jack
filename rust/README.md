# jack-rs

A clean reimplementation of [Jack](https://github.com/jack-cli-cd-ripper/jack), the
command-line CD ripper, in Rust.

Jack extracts audio from a CD (or a disc image), encodes it with 3rd-party
encoders, and augments it with metadata from MusicBrainz / freedb. This port
keeps the familiar CLI but rebuilds the internals around a clean separation of
domain logic, pipeline, and user interfaces. Correctness and Rust best
practices take precedence over compatibility with the Python original; features
that make no sense today are dropped.

**Status:** feature-complete for the core scope (rip → metadata → name/tag →
album art, with TUI + web UIs). See `PROGRESS.md` (gitignored) for the current
state.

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
  stores everything per XDG rules. Implementation: concrete typed `Options`
  fields + an all-`Option<T>` clap `Cli` surface so "not given" can be told
  from "given with the default value" during the merge; rc files keep the
  original's `key: value` format with underscore internal key names (bare
  key = bool true), lists are whitespace/comma separated (Python-literal
  `[a, b]` style also accepted on read), bad rc values warn instead of error.
  User rc lives at `$XDG_CONFIG_HOME/jack/jack4rc` (default
  `~/.config/jack/jack4rc`), global rc stays `/etc/jackrc`; legacy files are
  ignored after the first-run migration. Bools use positive long names with
  `--name=false` negation (no `--no-X` aliases).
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
  `curses` (ratatui; the final reference).

  TUI reference (captured from the original against `~/workspace/jack/rip/`,
  80×24):

  - **Top line** (reverse video): options string —
    `Options: vbr read-ahead=1 id=p1.FR9J… len=23:05 | press Q to quit`
    (id = disc ID, truncated; len = total disc time).
  - **Optional disc-name line** when metadata is available.
  - **Optional special line**: `...waiting for load (13.11) to drop below
    11.00...` (max-load gating), `...I feel blocked - quit with 'q' if you
    get bored...`.
  - **Scrollable pad**, one line per track:
    `<printable_name>: <dae_status> <enc_status>`
    - `printable_name` without metadata: `01 07:15:` (number + length);
      with metadata: `01 03:45 Song Title…:`
    - DAE status (image mode): `:fAE: waiting for status report...` while
      reading, then `[99x] [      - read from image -     ]` (speed capped
      at 99×; cdr images: `[cdr-WARNING, check byteorder !]`)
    - DAE status (cdparanoia): substrings of its `PROGRESS` line
    - ENC status: `waiting for encoder.`, `[coding @ 820x done, 960kbit`,
      `%2i%% done, ETA:%6s, %sx`
    - NOTE: the original uses these display strings as data (e.g. tag.py
      tests `"read from image" not in dae_status`); the port uses typed
      status enums instead.
  - **Bottom line** (reverse video):
    `(/) space:74.0GB waiting_WAVs:01 DAE:1+0 ENC:1+0 errors: 0 :-)`,
    spinner cycles `/-\|`, sad `:-[` on error.
  - **Help window** (`?`, curses): title `* * * jack <ver> (C)2022 …`,
    hjkl/cursor scrolling, P/E/R key hints.
  - **Exit**: curses leaves the alt screen, then prints
    `The final status was:` + per-track final lines +
    `All done. Avg. bitrate: 855kbit`.
  - **Keys**: q/Q quit, p/P pause/resume ripping, c/C resume, e/E
    pause/resume encoders, r/R pause/resume rippers, U force metadata
    refresh; hjkl scroll (curses).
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
source ~/workspace/jack/.cargo/env   # rustup 1.100, RUSTUP_HOME/CARGO_HOME in the jack container
cd ~/workspace/jack/jack/rust
cargo test && cargo run -- --help
```

Testbed for the original Python implementation (for TUI comparison):
`~/workspace/jack/testbed-orig/` (venv + deps/local with libdiscid, cdparanoia,
flac). Disc image: `~/workspace/jack/rip/` (`data.toc` cdrdao-style + `data.bin`).

## Testing

Unit tests per module (TDD where sensible): CDTime conversions, cdrdao TOC
parsing (incl. pregap/SILENCE/START), disc-ID computation against known
vectors, todo-range parsing, naming templates, config precedence, image
reader sector math. Integration tests run the binary against the `rip/`
image with `--non-interactive`.

## Process docs (gitignored)

`PLAN.md` (the assignment), `PROGRESS.md`, `DECISIONS.md`, `POSTPONED.md`.