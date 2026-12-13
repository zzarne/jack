# Audio Validation (AV-1)

Format-aware validation of ripped/encoded audio artifacts. Replaces the earlier
magic-byte-only / size-only completion checks with structural checks that verify
the container, the stream header, **and** the sample/duration count against the
*expected* track length taken from the **preserved TOC** (the DAE region:
`pregap + length`, in CDDA blocks).

A magic byte proves a file *looks* like a format; these checks prove it actually
*holds* the expected audio. A truncated, header-only, or wrong-length artifact
now fails validation and is surfaced (never silently published or kept).

Design constraint honored: **hand-rolled, no new audio dependencies** (per the
remediation decision). The validators are deliberately lenient where a format
legitimately varies (lossy duration) and strict where jack controls the output
(WAV/FLAC sample count), so a correct rip never fails validation while a broken
one always does.

## Where validation is wired in (`src/pipeline.rs`)

| Stage | Gate | On failure |
|-------|------|------------|
| **DAE** (`do_dae`) | extracted temp WAV validated (`wav`, expected blocks) **before** publish | temp removed, `ValidationFailed` surfaced |
| **ENC** (`do_enc` / `do_otf` → `publish_encoded`) | temp encoded output validated (format + expected blocks) **before** publish | temp removed, `ValidationFailed` surfaced |
| **Cleanup** (`cleanup_wav`) | encoded artifact re-validated **before** the source WAV is deleted | WAV (the only known-good copy) kept, `ValidationFailed` surfaced |
| **Resume** (run setup) | a previous run's leftover (working **or** templated name) counts as complete only if it validates | invalid leftover is re-ripped / re-encoded |

Durability is paired with validation: the temp's data is `fdatasync`'d before
the publish rename, and the containing directory is `fsync`'d after it (and
after a cleanup unlink), so a crash cannot leave a zero-length or half-committed
artifact.

## Per-format coverage (`src/audio.rs`)

### WAV (`validate_wav`)
- RIFF/WAVE container magic.
- A `fmt ` chunk present with `audio_format == 1` (PCM).
- A `data` chunk whose PCM byte count **equals** `expected_blocks × 2352`.
- Chunk chain walked structurally (sizes never run past EOF); trailing bytes
  that don't form a well-formed chunk are tolerated (real WAVs carry trailing
  metadata).
- **Catches:** truncation, header-only files, wrong sample count, bad magic.

### FLAC (`validate_flac`)
- `fLaC` magic.
- Well-formed metadata-block chain (`[is_last|type][len:3 BE][data]`) with
  `STREAMINFO` (type 0) present and first, `length ≥ 18`.
- Sane stream parameters (sample rate in a plausible range; channels/bps parsed
  for sanity, not gating — encoders legitimately vary).
- Audio-frames section present after the metadata chain (not header-only).
- When the encoder wrote `total_samples` (nonzero), it must **equal**
  `expected_blocks × 588`; zero means "unknown at encode time" and the
  structural + audio-present checks carry the guarantee.
- **Catches:** truncation, bad magic, missing/short STREAMINFO, duplicate
  STREAMINFO, implausible sample rate, header-only, wrong sample count (when
  known).

### Lossy — ogg / mp3 / mp4 / m4a / aac
- **ogg:** `OggS` capture pattern, page version 0, a well-formed first page
  (segment table + lacing) with a non-zero payload (audio present); rough
  duration sanity from the first page's granule position **when nonzero**
  (many encoders leave it 0), within a generous tolerance.
- **mp3:** `ID3` tag or a frame-sync header (`0xFFE*`), plus an audio-section
  size floor (`expected_secs × LOSSY_MIN_BYTES_PER_SEC`) proportional to the
  track length — rejects header-only/truncated files without depending on a
  precise bitrate.
- **mp4 / m4a / aac:** `ftyp` box at bytes 4..8 plus a media section meeting the
  same size floor.
- **Catches:** bad magic, header-only/truncated (no audio section), grossly
  wrong duration. **Not claimed:** an exact sample count (lossy containers are
  validated structurally; a decoder dependency would be required for that).

### Unknown extension (`validate_unknown`)
- Minimal "readable and non-empty" check (nothing stronger can be claimed
  without a format spec).

## Limitations (recorded for review)

1. **No full frame decode / per-frame MD5 for FLAC.** The FLAC checks are
   structural + sample-count. Verifying every audio frame's MD5 (the strongest
   FLAC guarantee) needs a decoder and is out of scope without a dependency.
2. **Lossy duration is approximate.** ogg/mp3/mp4 are validated structurally
   with a size floor / granule tolerance, not an exact sample count. A lossy
   encode with the right shape but subtly wrong content can pass; this is the
   deliberate trade-off for staying dependency-free.
3. **Whole-file read.** Each validator reads the entire artifact into memory
   (the DAE/encode stages already hold the audio in memory, so this is not the
   bottleneck). Very large lossy files are still fine; this is a per-track
   artifact, not a library scan.
4. **Sample-rate leniency.** FLAC stream parameters are sanity-checked, not
   pinned to 44.1 kHz/16-bit/stereo — an encoder may legitimately differ, so
   only an implausible sample rate is rejected.

## Test coverage

- `src/audio.rs` (10 unit tests): WAV valid / truncated / wrong-count /
  bad-magic; FLAC valid / wrong-count / header-only / bad-magic; lossy
  structural (ogg + mp3 + mp4, including header-only rejections); unknown-ext.
- `src/pipeline.rs`: `publish_encoded` (valid publishes / disk-full leaves final
  untouched / invalid temp rejected), `cleanup_wav` (removes on success /
  disk-full leaves WAV / keep_wavs skips / **invalid encoded keeps WAV**),
  **resume-gate rejects invalid leftover**, `do_dae` publishes validated temp.
