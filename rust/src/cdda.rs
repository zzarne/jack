//! Safe Rust wrapper around Xiph's libparanoia (see [`crate::cdda_sys`]).
//!
//! Exposes the complete interface + paranoia API — drive identification and
//! raw sector reads, the paranoia error-correction engine, track queries —
//! plus the **status callback** so callers can observe rip quality (clean /
//! skip / scratch / drift / …) as [`ParanoiaEvent`]s.
//!
//! The handles are owning: [`CddaDrive`] closes its drive and [`CddaParanoia`]
//! frees its engine on `drop` (or explicitly via [`CddaDrive::close`] /
//! [`CddaParanoia::free`]).
//!
//! # Endianness
//!
//! [`CddaParanoia::read`] / [`read_track`](CddaParanoia::read_track) return
//! samples already normalized by libparanoia to the host's endianness (it
//! byte-swaps internally when the drive reports a different order), i.e. the
//! `i16` values are the true PCM samples. Serializing them as little-endian
//! bytes yields standard WAV PCM.
//!
//! # Example
//!
//! ```no_run
//! use jack_rs::cdda::{CddaDrive, CddaParanoia, ParanoiaMode};
//!
//! let mut drive = CddaDrive::identify("/dev/cdrom", false).unwrap();
//! drive.open().unwrap();
//! let mut paranoia = CddaParanoia::init(&drive).unwrap();
//! paranoia.modeset(ParanoiaMode::FULL);
//! // read track 1 (starts at sector 0 after a rebased TOC), 17540 sectors
//! let samples = paranoia
//!     .read_track(0, 17540, &mut |ev| {
//!         // ev is a ParanoiaEvent: Read / Verify / Skip / Scratch / ...
//!     })
//!     .unwrap();
//! ```
#![allow(clippy::needless_doctest_main)]

use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_long};
use std::path::PathBuf;
use std::ptr;

use crate::cdda_sys as sys;

/// Errors surfaced by the libparanoia wrapper.
#[derive(Debug, thiserror::Error)]
pub enum CddaError {
    /// The device path contained an interior NUL byte.
    #[error("device path contains a NUL byte")]
    InvalidDevice(#[from] std::ffi::NulError),
    /// No CD-ROM drive could be identified at the given path.
    #[error("no CD-ROM drive could be identified: {0}")]
    Identify(String),
    /// The drive could not be opened (negative libparanoia error code).
    #[error("failed to open the drive (code {0})")]
    Open(c_int),
    /// A read failed at the interface level.
    #[error("read failed: {0}")]
    Read(String),
    /// The drive became unavailable mid-read (e.g. door open / no disc).
    #[error("drive unavailable during read: {0}")]
    DriveUnavailable(String),
    /// libparanoia hit an unrecoverable error reading a sector.
    #[error("unrecoverable read error from the drive")]
    UnrecoverableRead,
}

/// Verbosity for [`CddaDrive::verbose_set`] and [`CddaDrive::identify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MessageDest {
    /// Discard messages.
    #[default]
    ForgetIt,
    /// Print messages to stderr.
    PrintIt,
    /// Accumulate messages (returned via the identify message buffer).
    LogIt,
}

impl MessageDest {
    fn to_c(self) -> c_int {
        match self {
            MessageDest::ForgetIt => sys::CDDA_MESSAGE_FORGETIT,
            MessageDest::PrintIt => sys::CDDA_MESSAGE_PRINTIT,
            MessageDest::LogIt => sys::CDDA_MESSAGE_LOGIT,
        }
    }
}

/// Cursor-relative modes for [`CddaParanoia::seek`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekMode {
    /// From the start of the disc.
    Set,
    /// From the current cursor.
    Cur,
    /// From the end of the disc.
    End,
}

impl SeekMode {
    fn to_c(self) -> c_int {
        match self {
            SeekMode::Set => libc::SEEK_SET,
            SeekMode::Cur => libc::SEEK_CUR,
            SeekMode::End => libc::SEEK_END,
        }
    }
}

/// Paranoia error-correction mode — a bitmask of [`ParanoiaMode`] constants.
///
/// [`ParanoiaMode::FULL`] enables every correction; combine individual bits
/// with [`BitOr`](std::ops::BitOr) (e.g. `VERIFY | SCRATCH`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParanoiaMode(c_int);

impl ParanoiaMode {
    /// All corrections enabled.
    pub const FULL: Self = Self(sys::PARANOIA_MODE_FULL);
    /// No corrections (plain reads).
    pub const DISABLE: Self = Self(sys::PARANOIA_MODE_DISABLE);
    /// Verify reads against a second pass.
    pub const VERIFY: Self = Self(sys::PARANOIA_MODE_VERIFY);
    /// Fix up sub-frame jitter / fragmentation.
    pub const FRAGMENT: Self = Self(sys::PARANOIA_MODE_FRAGMENT);
    /// Overlap-correct sector boundaries.
    pub const OVERLAP: Self = Self(sys::PARANOIA_MODE_OVERLAP);
    /// Reconstruct scratched sectors.
    pub const SCRATCH: Self = Self(sys::PARANOIA_MODE_SCRATCH);
    /// Repair dropped/duplicated samples.
    pub const REPAIR: Self = Self(sys::PARANOIA_MODE_REPAIR);
    /// Never silently skip a bad sector.
    pub const NEVERSKIP: Self = Self(sys::PARANOIA_MODE_NEVERSKIP);

    /// The empty mode (no corrections).
    pub const fn empty() -> Self {
        Self(0)
    }
    /// The raw bitmask.
    pub const fn bits(self) -> c_int {
        self.0
    }
    /// Build a mode from a raw bitmask (truncating unknown bits).
    pub const fn from_bits_truncate(bits: c_int) -> Self {
        Self(bits)
    }
    /// Whether no correction bits are set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    /// Set union of two modes.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    /// Whether any bit is shared.
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
    /// Whether all of `other`'s bits are set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
    /// `self` minus `other`'s bits.
    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

impl std::ops::BitOr for ParanoiaMode {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}
impl std::ops::BitOrAssign for ParanoiaMode {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}
impl std::ops::Sub for ParanoiaMode {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self {
        self.difference(rhs)
    }
}

/// A status event reported by libparanoia during a read — the "clean /
/// skips / …" signal. A clean rip emits mostly [`ParanoiaEvent::Read`] and
/// [`ParanoiaEvent::Verify`]; problem sectors surface as [`Skip`],
/// [`Scratch`], [`Drift`], etc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParanoiaEvent {
    /// A sector was read.
    Read,
    /// A sector was re-read for verification.
    Verify,
    /// Sub-frame jitter corrected (libparanoia `FIXUP_EDGE`).
    Jitter,
    /// Atomic (sample-level) correction applied (`FIXUP_ATOM`).
    Correction,
    /// A scratched sector was reconstructed.
    Scratch,
    /// Scratch repair retry.
    ScratchRepair,
    /// A sector was skipped after retries.
    Skip,
    /// Read drift detected.
    Drift,
    /// Backoff retry.
    Backoff,
    /// Overlap correction applied at a boundary.
    Overlap,
    /// A dropped sample was fixed up.
    Dropped,
    /// A duplicated sample was fixed up.
    Duped,
    /// A transport-level read error.
    TransportError,
    /// The drive appears to be seeking impossibly quickly (cache error).
    CacheError,
    /// An unmapped callback code.
    Unknown(c_int),
}

impl ParanoiaEvent {
    /// Map a raw libparanoia callback code to an event.
    pub fn from_code(code: c_int) -> Self {
        match code {
            sys::PARANOIA_CB_READ => Self::Read,
            sys::PARANOIA_CB_VERIFY => Self::Verify,
            sys::PARANOIA_CB_FIXUP_EDGE => Self::Jitter,
            sys::PARANOIA_CB_FIXUP_ATOM => Self::Correction,
            sys::PARANOIA_CB_SCRATCH => Self::Scratch,
            sys::PARANOIA_CB_REPAIR => Self::ScratchRepair,
            sys::PARANOIA_CB_SKIP => Self::Skip,
            sys::PARANOIA_CB_DRIFT => Self::Drift,
            sys::PARANOIA_CB_BACKOFF => Self::Backoff,
            sys::PARANOIA_CB_OVERLAP => Self::Overlap,
            sys::PARANOIA_CB_FIXUP_DROPPED => Self::Dropped,
            sys::PARANOIA_CB_FIXUP_DUPED => Self::Duped,
            sys::PARANOIA_CB_READERR => Self::TransportError,
            sys::PARANOIA_CB_CACHEERR => Self::CacheError,
            other => Self::Unknown(other),
        }
    }

    /// Human-readable label (mirrors cdparanoia's `callback_strings`).
    pub fn label(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Verify => "verify",
            Self::Jitter => "jitter",
            Self::Correction => "correction",
            Self::Scratch => "scratch",
            Self::ScratchRepair => "scratch repair",
            Self::Skip => "skip",
            Self::Drift => "drift",
            Self::Backoff => "backoff",
            Self::Overlap => "overlap",
            Self::Dropped => "dropped",
            Self::Duped => "duped",
            Self::TransportError => "transport error",
            Self::CacheError => "cache error",
            Self::Unknown(_) => "unknown",
        }
    }
}

// ---------------------------------------------------------------------------
// callback plumbing: the C callback has no user-data pointer, so we stash the
// Rust closure in a thread-local for the synchronous duration of a read.
// ---------------------------------------------------------------------------
thread_local! {
    static READ_CALLBACK: RefCell<Option<ErasedCallback>> = const { RefCell::new(None) };
}

/// A lifetime-erased callback pointer.
///
/// SAFETY: only ever touched on the thread that installed it, and only for the
/// synchronous duration of the `paranoia_read*` call that triggered it.
struct ErasedCallback(*mut (dyn FnMut(ParanoiaEvent) + 'static));
unsafe impl Send for ErasedCallback {}

extern "C" fn trampoline(_pos: c_long, code: c_int) {
    let event = ParanoiaEvent::from_code(code);
    READ_CALLBACK.with(|slot| {
        if let Some(ErasedCallback(ptr)) = *slot.borrow() {
            // SAFETY: the slot holds a live `&mut dyn FnMut` for the duration
            // of the synchronous read that invoked this callback (same thread).
            unsafe { (*ptr)(event) };
        }
    });
}

/// Install `callback` in the thread-local slot, run `read`, then clear it.
fn with_callback<R>(
    callback: &mut dyn FnMut(ParanoiaEvent),
    read: impl FnOnce() -> R,
) -> R {
    // SAFETY: erasing the closure's lifetime is sound because the slot is
    // cleared before `with_callback` returns, and the trampoline only runs
    // during the synchronous read below (no aliasing across threads).
    let erased = ErasedCallback(unsafe { std::mem::transmute(callback) });
    READ_CALLBACK.with(|slot| *slot.borrow_mut() = Some(erased));
    let result = read();
    READ_CALLBACK.with(|slot| *slot.borrow_mut() = None);
    result
}

/// Classify the `errno` set by a null return from `paranoia_read*`, mirroring
/// cdparanoia's front-end (EBADF/ENOMEDIUM ⇒ drive unavailable).
fn classify_errno() -> CddaError {
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(e) if e == libc::EBADF || e == libc::ENOMEDIUM => {
            CddaError::DriveUnavailable(err.to_string())
        }
        _ => CddaError::UnrecoverableRead,
    }
}

/// Take ownership of a libparanoia-allocated message string (frees it).
fn take_message(message: *mut c_char) -> Option<String> {
    if message.is_null() {
        None
    } else {
        // SAFETY: libparanoia allocated this with malloc; CString::from_raw
        // takes ownership and frees it on drop.
        let c = unsafe { CString::from_raw(message) };
        Some(c.to_string_lossy().into_owned())
    }
}

/// Borrow a libparanoia-returned static string (does NOT free).
fn static_string(p: *mut c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        // SAFETY: the pointer is a valid NUL-terminated static string.
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

// ---------------------------------------------------------------------------
// CddaDrive — the interface layer
// ---------------------------------------------------------------------------

/// An identified (and optionally opened) CD-ROM drive. Owns the libparanoia
/// `cdrom_drive` handle; it is closed on `drop` or via [`CddaDrive::close`].
pub struct CddaDrive {
    inner: *mut sys::cdrom_drive,
    device: PathBuf,
}

impl CddaDrive {
    /// Identify a drive at `device` (e.g. `/dev/cdrom`). With `verbose`,
    /// libparanoia prints progress to stderr; otherwise messages are captured
    /// and used to describe an identification failure.
    pub fn identify(device: &str, verbose: bool) -> Result<Self, CddaError> {
        let cdevice = CString::new(device)?;
        let mut message: *mut c_char = ptr::null_mut();
        let messagedest = if verbose {
            sys::CDDA_MESSAGE_PRINTIT
        } else {
            sys::CDDA_MESSAGE_LOGIT
        };
        // SAFETY: cdevice is a valid NUL-terminated string; message is a valid
        // out-param that libparanoia may allocate (LOGIT) — ownership is taken below.
        let d = unsafe { sys::cdda_identify(cdevice.as_ptr(), messagedest, &mut message) };
        let msg = take_message(message);
        if d.is_null() {
            let reason = msg
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown reason".to_string());
            return Err(CddaError::Identify(reason));
        }
        Ok(Self {
            inner: d,
            device: PathBuf::from(device),
        })
    }

    /// Identify a file-backed drive at `device` (a CD image) using
    /// libparanoia's test interface — handy for testing without hardware.
    pub fn identify_test(device: &str) -> Result<Self, CddaError> {
        let cdevice = CString::new(device)?;
        let mut message: *mut c_char = ptr::null_mut();
        // SAFETY: cdevice is a valid NUL-terminated string; message is a valid
        // out-param that libparanoia may allocate (it takes ownership below).
        let d = unsafe {
            sys::cdda_identify_test(cdevice.as_ptr(), sys::CDDA_MESSAGE_LOGIT, &mut message)
        };
        let msg = take_message(message);
        if d.is_null() {
            let reason = msg
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown reason".to_string());
            return Err(CddaError::Identify(reason));
        }
        Ok(Self {
            inner: d,
            device: PathBuf::from(device),
        })
    }

    /// The device path this drive was identified from.
    pub fn device(&self) -> &std::path::Path {
        &self.device
    }

    /// Open the drive: read the TOC, enable CDDA, and detect data endianness.
    pub fn open(&mut self) -> Result<(), CddaError> {
        // SAFETY: inner is a valid drive handle from identify.
        let ret = unsafe { sys::cdda_open(self.inner) };
        if ret != 0 {
            return Err(CddaError::Open(ret));
        }
        Ok(())
    }

    /// Close the drive and free the handle. Idempotent; also called on `drop`.
    pub fn close(&mut self) {
        if !self.inner.is_null() {
            // SAFETY: inner is a valid, non-null handle; cdda_close frees it.
            unsafe { sys::cdda_close(self.inner) };
            self.inner = ptr::null_mut();
        }
    }

    /// Raw interface read of `nsectors` CDDA sectors starting at `begin` into
    /// `buf` (no paranoia error correction). `buf` must hold at least
    /// `nsectors * 1176` `i16` samples. Returns the number of sectors read.
    pub fn read_sectors(
        &mut self,
        buf: &mut [i16],
        begin: i64,
        nsectors: i64,
    ) -> Result<i64, CddaError> {
        debug_assert!(buf.len() >= (nsectors * sys::CD_FRAMEWORDS as i64) as usize);
        // SAFETY: inner is valid; buf is large enough for nsectors frames.
        let ret = unsafe {
            sys::cdda_read(
                self.inner,
                buf.as_mut_ptr() as *mut _,
                begin as c_long,
                nsectors as c_long,
            )
        };
        if ret < 0 {
            return Err(CddaError::Read(format!(
                "cdda_read returned {ret}"
            )));
        }
        Ok(ret as i64)
    }

    /// Set error/message verbosity.
    pub fn verbose_set(&mut self, errors: MessageDest, messages: MessageDest) {
        // SAFETY: inner is valid.
        unsafe { sys::cdda_verbose_set(self.inner, errors.to_c(), messages.to_c()) };
    }

    /// Try to set the read speed (0 = drive default). Returns false if the
    /// drive rejects the request (ripping continues anyway).
    pub fn speed_set(&mut self, speed: i32) -> bool {
        // SAFETY: inner is valid.
        unsafe { sys::cdda_speed_set(self.inner, speed) == 0 }
    }

    /// Number of audio tracks on the disc.
    pub fn tracks(&self) -> i32 {
        // SAFETY: inner is valid.
        unsafe { sys::cdda_tracks(self.inner) as i32 }
    }
    /// First sector of `track` (1-based).
    pub fn track_firstsector(&self, track: i32) -> i64 {
        // SAFETY: inner is valid.
        unsafe { sys::cdda_track_firstsector(self.inner, track) as i64 }
    }
    /// Last sector of `track` (1-based).
    pub fn track_lastsector(&self, track: i32) -> i64 {
        // SAFETY: inner is valid.
        unsafe { sys::cdda_track_lastsector(self.inner, track) as i64 }
    }
    /// Which track contains `sector`.
    pub fn sector_gettrack(&self, sector: i64) -> i32 {
        // SAFETY: inner is valid.
        unsafe { sys::cdda_sector_gettrack(self.inner, sector) as i32 }
    }
    /// Channel count of `track` (2 = stereo).
    pub fn track_channels(&self, track: i32) -> i32 {
        // SAFETY: inner is valid.
        unsafe { sys::cdda_track_channels(self.inner, track) as i32 }
    }
    /// Whether `track` is audio (vs data).
    pub fn track_audiop(&self, track: i32) -> bool {
        // SAFETY: inner is valid.
        unsafe { sys::cdda_track_audiop(self.inner, track) == 1 }
    }
    /// Whether `track` is a copy (emphasis) track.
    pub fn track_copyp(&self, track: i32) -> bool {
        // SAFETY: inner is valid.
        unsafe { sys::cdda_track_copyp(self.inner, track) == 1 }
    }
    /// Whether `track` is pre-emphasized.
    pub fn track_preemp(&self, track: i32) -> bool {
        // SAFETY: inner is valid.
        unsafe { sys::cdda_track_preemp(self.inner, track) == 1 }
    }
    /// First sector of the disc.
    pub fn disc_firstsector(&self) -> i64 {
        // SAFETY: inner is valid.
        unsafe { sys::cdda_disc_firstsector(self.inner) as i64 }
    }
    /// Last sector of the disc.
    pub fn disc_lastsector(&self) -> i64 {
        // SAFETY: inner is valid.
        unsafe { sys::cdda_disc_lastsector(self.inner) as i64 }
    }

    /// Raw handle (for advanced use / interop).
    pub fn as_ptr(&self) -> *mut sys::cdrom_drive {
        self.inner
    }
}

impl Drop for CddaDrive {
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------------------
// CddaParanoia — the error-correction layer
// ---------------------------------------------------------------------------

/// The paranoia error-correction engine, bound to a [`CddaDrive`]. Owns the
/// libparanoia `cdrom_paranoia` handle; it is freed on `drop` or via
/// [`CddaParanoia::free`].
pub struct CddaParanoia {
    inner: *mut sys::cdrom_paranoia,
}

impl CddaParanoia {
    /// Create a paranoia engine for `drive` (default mode is full).
    pub fn init(drive: &CddaDrive) -> Result<Self, CddaError> {
        // SAFETY: drive.inner is a valid drive handle.
        let p = unsafe { sys::paranoia_init(drive.inner) };
        if p.is_null() {
            return Err(CddaError::Read(
                "paranoia_init returned a null handle".into(),
            ));
        }
        Ok(Self { inner: p })
    }

    /// Set the error-correction mode (see [`ParanoiaMode`]).
    pub fn modeset(&mut self, mode: ParanoiaMode) {
        // SAFETY: inner is valid.
        unsafe { sys::paranoia_modeset(self.inner, mode.bits()) };
    }

    /// Move the read cursor to `pos` (per `mode`); returns the new position.
    pub fn seek(&mut self, pos: i64, mode: SeekMode) -> i64 {
        // SAFETY: inner is valid.
        unsafe { sys::paranoia_seek(self.inner, pos as c_long, mode.to_c()) as i64 }
    }

    /// Read a single CDDA sector with error correction; returns 1176 `i16`
    /// samples (one 2352-byte frame). `callback` receives each status event.
    pub fn read(&mut self, callback: &mut dyn FnMut(ParanoiaEvent)) -> Result<Vec<i16>, CddaError> {
        with_callback(callback, || {
            // SAFETY: inner is valid; the callback is stashed in the
            // thread-local for the synchronous duration of this call.
            let buf = unsafe { sys::paranoia_read(self.inner, Some(trampoline)) };
            Self::copy_sector(buf)
        })
    }

    /// Like [`read`](Self::read), but caps skip retries at `max_retries`.
    pub fn read_limited(
        &mut self,
        callback: &mut dyn FnMut(ParanoiaEvent),
        max_retries: i32,
    ) -> Result<Vec<i16>, CddaError> {
        with_callback(callback, || {
            // SAFETY: inner is valid; the callback is stashed for the call.
            let buf = unsafe {
                sys::paranoia_read_limited(self.inner, Some(trampoline), max_retries)
            };
            Self::copy_sector(buf)
        })
    }

    /// Read `nsectors` consecutive sectors starting at `start_sector` (it
    /// seeks first), with error correction. Returns `nsectors * 1176` `i16`
    /// samples. `callback` receives each status event across the whole read.
    pub fn read_track(
        &mut self,
        start_sector: i64,
        nsectors: i64,
        callback: &mut dyn FnMut(ParanoiaEvent),
    ) -> Result<Vec<i16>, CddaError> {
        self.seek(start_sector, SeekMode::Set);
        let mut out = Vec::with_capacity((nsectors * sys::CD_FRAMEWORDS as i64) as usize);
        for _ in 0..nsectors {
            let sector = self.read_limited(callback, sys::MAX_RETRIES)?;
            out.extend_from_slice(&sector);
        }
        Ok(out)
    }

    /// Set the overlap size used by overlap mode.
    pub fn overlapset(&mut self, overlap: i64) {
        // SAFETY: inner is valid.
        unsafe { sys::paranoia_overlapset(self.inner, overlap as c_long) };
    }

    /// Cache-model size (in sectors) for `sectors`.
    pub fn cachemodel_size(&self, sectors: i32) -> i32 {
        // SAFETY: inner is valid.
        unsafe { sys::paranoia_cachemodel_size(self.inner, sectors) as i32 }
    }

    /// Free the engine. Idempotent; also called on `drop`.
    pub fn free(&mut self) {
        if !self.inner.is_null() {
            // SAFETY: inner is a valid, non-null handle; paranoia_free frees it.
            unsafe { sys::paranoia_free(self.inner) };
            self.inner = ptr::null_mut();
        }
    }

    /// Raw handle (for advanced use / interop).
    pub fn as_ptr(&self) -> *mut sys::cdrom_paranoia {
        self.inner
    }

    /// Copy one sector out of libparanoia's internal buffer (which the next
    /// read overwrites), or classify a null return as an error.
    ///
    /// SAFETY: `buf` is either null (error) or points to `CD_FRAMEWORDS`
    /// valid `i16` samples owned by libparanoia for the duration of this call.
    fn copy_sector(buf: *mut i16) -> Result<Vec<i16>, CddaError> {
        if buf.is_null() {
            Err(classify_errno())
        } else {
            Ok(unsafe { std::slice::from_raw_parts(buf, sys::CD_FRAMEWORDS) }.to_vec())
        }
    }
}

impl Drop for CddaParanoia {
    fn drop(&mut self) {
        self.free();
    }
}

/// libparanoia version strings: `(interface, paranoia)`, e.g.
/// `("cdparanoia III release 10.2 ...", "cdparanoia III release 10.2 ...")`.
pub fn versions() -> (String, String) {
    // SAFETY: these return static NUL-terminated strings.
    let iface = unsafe { static_string(sys::cdda_version()) };
    let para = unsafe { static_string(sys::paranoia_version()) };
    (iface, para)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_code_mapping() {
        assert_eq!(ParanoiaEvent::from_code(0), ParanoiaEvent::Read);
        assert_eq!(ParanoiaEvent::from_code(6), ParanoiaEvent::Skip);
        assert_eq!(ParanoiaEvent::from_code(4), ParanoiaEvent::Scratch);
        assert_eq!(ParanoiaEvent::from_code(13), ParanoiaEvent::CacheError);
        assert_eq!(ParanoiaEvent::from_code(99), ParanoiaEvent::Unknown(99));
        assert_eq!(ParanoiaEvent::Skip.label(), "skip");
    }

    #[test]
    fn paranoia_mode_bitops() {
        let m = ParanoiaMode::VERIFY | ParanoiaMode::SCRATCH;
        assert!(m.contains(ParanoiaMode::VERIFY));
        assert!(m.contains(ParanoiaMode::SCRATCH));
        assert!(!m.contains(ParanoiaMode::REPAIR));
        assert_eq!(ParanoiaMode::FULL.bits(), 0xff);
        assert!(ParanoiaMode::empty().is_empty());
        assert_eq!(
            ParanoiaMode::from_bits_truncate(ParanoiaMode::FULL.bits()),
            ParanoiaMode::FULL
        );
    }

    #[test]
    fn versions_are_populated() {
        let (iface, para) = versions();
        assert!(iface.contains("10.2"), "interface version: {iface}");
        assert!(para.contains("10.2"), "paranoia version: {para}");
    }
}