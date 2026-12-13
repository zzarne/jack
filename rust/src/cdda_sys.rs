//! Raw FFI bindings to Xiph's libparanoia — the `libcdda_interface` +
//! `libcdda_paranoia` libraries behind the `cdparanoia` binary (cdparanoia
//! III 10.2). These are hand-written (no bindgen) mirrors of the public
//! headers `cdda_interface.h` and `cdda_paranoia.h`; the system libraries are
//! auto-detected and linked by `build.rs` under the `system-paranoia`
//! feature. The file-backed test drive (`cdda_identify_test`) is supplied by
//! `native/cdda_test_shim.c`, since the system libs are built without
//! `CDDA_TEST` and do not export it.
//!
//! This module is the *unsafe* layer: opaque drive/paranoia handles, raw
//! pointers, and C calling conventions. Prefer the safe wrappers in
//! [`crate::cdda`]. C's `long` maps to [`std::os::raw::c_long`] (64-bit on
//! the LP64 targets this port supports).
#![allow(non_camel_case_types)]

use std::os::raw::{c_char, c_int, c_long, c_void};

/// Opaque CD-ROM drive handle (C `typedef struct cdrom_drive`).
pub enum cdrom_drive {}
/// Opaque paranoia engine handle (C `typedef cdrom_paranoia`).
pub enum cdrom_paranoia {}

/// libparanoia progress/status callback: `void (*)(long inpos, int code)`.
///
/// `inpos` is a position in CDDA *words* (samples); `code` is one of the
/// [`PARANOIA_CB_*`] constants (or, in the cdparanoia front-end, the private
/// `-1`/`-2` progress markers — the library itself only emits `0..=13`).
pub type ParanoiaCallback = Option<extern "C" fn(c_long, c_int)>;

// ---------------------------------------------------------------------------
// interface layer (cdda_interface.h)
// ---------------------------------------------------------------------------
// SAFETY: these bindings are `unsafe` because the C preconditions are not
// encoded in the types. The safe wrappers in [`crate::cdda`] uphold them:
// drive handles come from `cdda_identify*` and are closed exactly once via
// `cdda_close` (no double-close, no use-after-close); `message` out-params
// are valid `*mut *mut c_char` that libparanoia may write (the caller takes
// ownership of any allocated string — catstring calloc/realloc, verified vs
// upstream 3.10.2); `buffer` points at readable/writable memory of at least
// `sectors * CD_FRAMESIZE_RAW` bytes; `c_long` matches C `long` on the LP64
// targets this port supports.
unsafe extern "C" {
    /// Probe `device` and return a drive handle, or null (on failure the
    /// reason is appended to `*message`, which the caller must free).
    pub fn cdda_identify(
        device: *const c_char,
        messagedest: c_int,
        message: *mut *mut c_char,
    ) -> *mut cdrom_drive;
    /// Like [`cdda_identify`] but forces the Linux cooked-ioctl interface.
    pub fn cdda_identify_cooked(
        device: *const c_char,
        messagedest: c_int,
        message: *mut *mut c_char,
    ) -> *mut cdrom_drive;
    /// Like [`cdda_identify`] but forces the SCSI generic (SG_IO) interface.
    pub fn cdda_identify_scsi(
        generic_device: *const c_char,
        cdrom_device: *const c_char,
        messagedest: c_int,
        message: *mut *mut c_char,
    ) -> *mut cdrom_drive;
    /// Auto-detect any CD-ROM drive.
    pub fn cdda_find_a_cdrom(messagedest: c_int, message: *mut *mut c_char) -> *mut cdrom_drive;
    /// File-backed drive: treats `filename` as a CD image so the stack can be
    /// exercised without real hardware. Provided by `native/cdda_test_shim.c`
    /// (the system libs are built without `CDDA_TEST`, so they do not export
    /// it).
    pub fn cdda_identify_test(
        filename: *const c_char,
        messagedest: c_int,
        message: *mut *mut c_char,
    ) -> *mut cdrom_drive;

    pub fn cdda_open(d: *mut cdrom_drive) -> c_int;
    pub fn cdda_close(d: *mut cdrom_drive) -> c_int;
    /// Read `sectors` CDDA sectors starting at `beginsector` into `buffer`
    /// (2352 bytes/sector). Returns the number of sectors read, or a negative
    /// transport error.
    pub fn cdda_read(
        d: *mut cdrom_drive,
        buffer: *mut c_void,
        beginsector: c_long,
        sectors: c_long,
    ) -> c_long;
    /// Like [`cdda_read`], but also reports the per-read latency in
    /// `*milliseconds` (out-param; may be null). Declared for public-API
    /// completeness — the safe wrapper uses [`cdda_read`], whose read_audio
    /// hook records timing internally (the test shim stores it in
    /// `private_data->last_milliseconds`).
    pub fn cdda_read_timed(
        d: *mut cdrom_drive,
        buffer: *mut c_void,
        beginsector: c_long,
        sectors: c_long,
        milliseconds: *mut c_int,
    ) -> c_long;
    pub fn cdda_verbose_set(d: *mut cdrom_drive, err_action: c_int, mes_action: c_int);
    pub fn cdda_speed_set(d: *mut cdrom_drive, speed: c_int) -> c_int;
    pub fn cdda_version() -> *mut c_char;
    /// Allocated string of accumulated errors (caller frees), or null.
    /// Detach semantics: the drive's internal buffer is returned and NULLed
    /// (interface.c:153-157), so ownership transfers to the caller — free it
    /// (e.g. `CString::from_raw`) or leak it.
    pub fn cdda_errors(d: *mut cdrom_drive) -> *mut c_char;
    /// Allocated string of accumulated messages (caller frees), or null.
    /// Detach semantics as [`cdda_errors`] (interface.c:147-151).
    pub fn cdda_messages(d: *mut cdrom_drive) -> *mut c_char;

    pub fn cdda_tracks(d: *mut cdrom_drive) -> c_long;
    pub fn cdda_track_firstsector(d: *mut cdrom_drive, track: c_int) -> c_long;
    pub fn cdda_track_lastsector(d: *mut cdrom_drive, track: c_int) -> c_long;
    pub fn cdda_sector_gettrack(d: *mut cdrom_drive, sector: c_long) -> c_int;
    pub fn cdda_track_channels(d: *mut cdrom_drive, track: c_int) -> c_int;
    pub fn cdda_track_audiop(d: *mut cdrom_drive, track: c_int) -> c_int;
    pub fn cdda_track_copyp(d: *mut cdrom_drive, track: c_int) -> c_int;
    pub fn cdda_track_preemp(d: *mut cdrom_drive, track: c_int) -> c_int;
    pub fn cdda_disc_firstsector(d: *mut cdrom_drive) -> c_long;
    pub fn cdda_disc_lastsector(d: *mut cdrom_drive) -> c_long;
}

// ---------------------------------------------------------------------------
// paranoia layer (cdda_paranoia.h)
// ---------------------------------------------------------------------------
// SAFETY: paranoia handles come from `paranoia_init` and are freed exactly
// once via `paranoia_free` (no double-free, no use-after-free).
// `paranoia_read*` return a pointer to libparanoia's *internal* sector
// buffer — it must NOT be freed by the caller, and it is overwritten by the
// next read (copy before continuing); the safe wrapper copies it. The
// `callback` is invoked synchronously on the calling thread during the read
// (the same-thread contract documented in [`crate::cdda`]); it may be null.
unsafe extern "C" {
    pub fn paranoia_init(d: *mut cdrom_drive) -> *mut cdrom_paranoia;
    pub fn paranoia_modeset(p: *mut cdrom_paranoia, mode: c_int);
    /// Move the read cursor to `seek` (interpreted per `mode`). Returns the
    /// new cursor position.
    pub fn paranoia_seek(p: *mut cdrom_paranoia, seek: c_long, mode: c_int) -> c_long;
    /// Read a single CDDA sector (with error correction) and return a pointer
    /// to libparanoia's *internal* buffer of [`CD_FRAMEWORDS`] `i16` samples.
    /// The buffer is overwritten by the next read — copy it before continuing.
    /// Null on an unrecoverable error (check `errno`).
    pub fn paranoia_read(p: *mut cdrom_paranoia, callback: ParanoiaCallback) -> *mut i16;
    /// Like [`paranoia_read`], but caps skip retries at `maxretries`.
    pub fn paranoia_read_limited(
        p: *mut cdrom_paranoia,
        callback: ParanoiaCallback,
        maxretries: c_int,
    ) -> *mut i16;
    pub fn paranoia_free(p: *mut cdrom_paranoia);
    pub fn paranoia_overlapset(p: *mut cdrom_paranoia, overlap: c_long);
    /// Number of sectors the cache model can hold for `sectors`.
    pub fn paranoia_cachemodel_size(p: *mut cdrom_paranoia, sectors: c_int) -> c_int;
    pub fn paranoia_version() -> *mut c_char;
}

// ---------------------------------------------------------------------------
// constants (cdda_interface.h / cdda_paranoia.h)
// ---------------------------------------------------------------------------

/// CDDA logical block size (bytes) — what the drive reports per sector.
pub const CD_FRAMESIZE: c_long = 2048;
/// CDDA raw frame size (bytes) — 2352 = 44.1kHz/16-bit/stereo for 1/75s.
pub const CD_FRAMESIZE_RAW: c_long = 2352;
/// Samples (i16) per raw frame: `CD_FRAMESIZE_RAW / 2` = 1176.
pub const CD_FRAMEWORDS: usize = (CD_FRAMESIZE_RAW / 2) as usize;
/// 16-bit sample pairs per raw frame: `CD_FRAMESIZE_RAW / 4` = 588.
pub const CD_FRAMESAMPLES: c_long = CD_FRAMESIZE_RAW / 4;

/// `cdda_verbose_set` error/message destinations.
pub const CDDA_MESSAGE_FORGETIT: c_int = 0;
pub const CDDA_MESSAGE_PRINTIT: c_int = 1;
pub const CDDA_MESSAGE_LOGIT: c_int = 2;

/// `paranoia_modeset` modes (combinable bit flags).
pub const PARANOIA_MODE_FULL: c_int = 0xff;
pub const PARANOIA_MODE_DISABLE: c_int = 0;
pub const PARANOIA_MODE_VERIFY: c_int = 1;
pub const PARANOIA_MODE_FRAGMENT: c_int = 2;
pub const PARANOIA_MODE_OVERLAP: c_int = 4;
pub const PARANOIA_MODE_SCRATCH: c_int = 8;
pub const PARANOIA_MODE_REPAIR: c_int = 16;
pub const PARANOIA_MODE_NEVERSKIP: c_int = 32;

/// `paranoia_read` callback status codes (the "clean / skips / ..." events).
pub const PARANOIA_CB_READ: c_int = 0;
pub const PARANOIA_CB_VERIFY: c_int = 1;
pub const PARANOIA_CB_FIXUP_EDGE: c_int = 2;
pub const PARANOIA_CB_FIXUP_ATOM: c_int = 3;
pub const PARANOIA_CB_SCRATCH: c_int = 4;
pub const PARANOIA_CB_REPAIR: c_int = 5;
pub const PARANOIA_CB_SKIP: c_int = 6;
pub const PARANOIA_CB_DRIFT: c_int = 7;
pub const PARANOIA_CB_BACKOFF: c_int = 8;
pub const PARANOIA_CB_OVERLAP: c_int = 9;
pub const PARANOIA_CB_FIXUP_DROPPED: c_int = 10;
pub const PARANOIA_CB_FIXUP_DUPED: c_int = 11;
pub const PARANOIA_CB_READERR: c_int = 12;
pub const PARANOIA_CB_CACHEERR: c_int = 13;

/// Transport / library error codes returned by `cdda_open` / `cdda_read`.
pub const TR_OK: c_int = 0;
pub const TR_EWRITE: c_int = 1;
pub const TR_EREAD: c_int = 2;
pub const TR_UNDERRUN: c_int = 3;
pub const TR_OVERRUN: c_int = 4;
pub const TR_ILLEGAL: c_int = 5;
pub const TR_MEDIUM: c_int = 6;
pub const TR_BUSY: c_int = 7;
pub const TR_NOTREADY: c_int = 8;
pub const TR_FAULT: c_int = 9;
pub const TR_UNKNOWN: c_int = 10;
pub const TR_STREAMING: c_int = 11;

/// Default retry cap used by the cdparanoia front-end (`low_interface.h`).
pub const MAX_RETRIES: c_int = 8;
