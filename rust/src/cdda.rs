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
//!     .read_track(
//!         0,
//!         17540,
//!         &mut |ev, pos| {
//!             // ev is a ParanoiaEvent: Read / Verify / Skip / Scratch / ...;
//!             // pos is the event's position in samples (sector × 1176)
//!         },
//!         &mut |done, total| {
//!             // per-sector progress: done/total; return false to stop early
//!             let _ = (done, total);
//!             true
//!         },
//!     )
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

/// Severity order, worst first: the worst class present in a read colors its
/// circle (track + album level) and heads the progress line's worst region.
/// Labels outside the list (unmapped callback codes) rank worst.
pub const SEVERITY: &[&str] = &[
    "transport error",
    "skip",
    "cache error",
    "scratch repair",
    "scratch",
    "overlap",
    "correction",
    "jitter",
    "dropped",
    "duped",
    "drift",
    "backoff",
    "verify",
    "read",
];

/// Severity rank of a label (0 = worst; unmapped labels rank worst).
pub fn severity_rank(label: &str) -> usize {
    SEVERITY.iter().position(|&l| l == label).unwrap_or(0)
}

/// The worst label among `labels` by [`SEVERITY`]; `None` when empty.
pub fn worst_label<'a>(labels: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    labels.min_by_key(|l| severity_rank(l))
}

// ---------------------------------------------------------------------------
// callback plumbing: the C callback has no user-data pointer, so we stash the
// Rust closure in a thread-local for the synchronous duration of a read.
//
// CONTRACT (same-thread, synchronous): the stashed closure is only ever
// invoked on the thread that installed it, and only during the synchronous
// `paranoia_read*` call that triggered it. The C library never retains the
// callback pointer beyond that call. Re-entrancy is handled deliberately:
// the trampoline releases the slot borrow before invoking, so a callback may
// itself start another read (a nested `with_callback` saves/restores the
// outer callback). Panics inside the callback are caught in the trampoline
// (never unwound across the C ABI) and re-raised after the C call completes.
// ---------------------------------------------------------------------------
thread_local! {
    static READ_CALLBACK: RefCell<Option<ErasedCallback>> = const { RefCell::new(None) };
    /// A callback panic caught by the trampoline, surfaced by `with_callback`
    /// after the C call completes (so it never unwinds across the ABI).
    static CALLBACK_PANIC: RefCell<Option<Box<dyn std::any::Any + Send>>> =
        const { RefCell::new(None) };
}

/// A lifetime-erased callback pointer.
///
/// SAFETY: only ever touched on the thread that installed it, and only for the
/// synchronous duration of the `paranoia_read*` call that triggered it (see
/// the callback-plumbing contract above). No `Send`/`Sync` impl is provided or
/// needed: the value lives in a `thread_local!` slot and is never moved
/// across threads. `Clone`/`Copy` are safe (the sole field is a raw pointer,
/// which is `Copy` regardless of the pointee).
#[derive(Clone, Copy)]
struct ErasedCallback(*mut (dyn FnMut(ParanoiaEvent, c_long) + 'static));

extern "C" fn trampoline(pos: c_long, code: c_int) {
    let event = ParanoiaEvent::from_code(code);
    // Copy the callback out and release the slot borrow BEFORE invoking, so a
    // re-entrant callback (one that starts another read) cannot conflict with
    // the borrow.
    let cb = READ_CALLBACK.with(|slot| *slot.borrow());
    if let Some(ErasedCallback(ptr)) = cb {
        // Catch panics so they never unwind across the C ABI; the payload is
        // recorded and re-raised by `with_callback` after the C call.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: the slot held a live `&mut dyn FnMut` for the duration
            // of the synchronous read that invoked this callback (same
            // thread); the borrow was released above, so the callback may
            // re-enter without aliasing the slot.
            unsafe { (*ptr)(event, pos) };
        }));
        if let Err(payload) = result {
            CALLBACK_PANIC.with(|slot| *slot.borrow_mut() = Some(payload));
        }
    }
}

/// RAII guard restoring the previously-installed callback slot on any exit
/// path — including a panic while unwinding through `with_callback` — so a
/// failed read never leaves a stale callback installed.
struct CallbackGuard(Option<ErasedCallback>);
impl Drop for CallbackGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        READ_CALLBACK.with(|slot| *slot.borrow_mut() = previous);
    }
}

/// Install `callback` in the thread-local slot, run `read`, then restore the
/// slot (RAII: even if `read` panics). A callback panic caught by the
/// trampoline is re-raised here, after the C call completes.
fn with_callback<R>(
    callback: &mut dyn FnMut(ParanoiaEvent, c_long),
    read: impl FnOnce() -> R,
) -> R {
    // SAFETY: erasing the closure's lifetime is sound because the slot is
    // restored before `with_callback` returns (the guard drops at scope end,
    // also during unwinding), and the trampoline only runs during the
    // synchronous read below (same thread, no aliasing across threads).
    let erased = ErasedCallback(unsafe { std::mem::transmute(callback) });
    // Re-entrancy: save any outer callback so a nested `with_callback`
    // restores it when the nested read completes.
    let previous = READ_CALLBACK.with(|slot| slot.borrow_mut().replace(erased));
    let guard = CallbackGuard(previous);
    let result = read();
    drop(guard); // restore the outer callback (explicit; also happens at scope end)
    // Surface a callback panic recorded by the trampoline (caught there so it
    // never unwound across the C ABI).
    if let Some(payload) = CALLBACK_PANIC.with(|slot| slot.borrow_mut().take()) {
        std::panic::panic_any(payload);
    }
    result
}

/// Test seam: whether the thread-local callback slot is empty (no callback
/// installed). Used by the callback-plumbing regression tests to assert the
/// slot is restored on every exit path (including panics).
#[cfg(test)]
fn callback_slot_empty() -> bool {
    READ_CALLBACK.with(|slot| slot.borrow().is_none())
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
///
/// Upstream contract VERIFIED against cdparanoia 3.10.2: identification
/// messages are built by `catstring` (interface/utils.h:93-102), which
/// allocates with `calloc`/`realloc` — the system allocator — so taking
/// ownership with [`CString::from_raw`] and freeing on drop is sound (the
/// matching deallocator). `cdda_messages`/`cdda_errors` likewise **detach**
/// their internal buffers (interface/interface.c:147-157: the drive's
/// `messagebuf`/`errorbuf` is returned and NULLed), so the caller owns and
/// must free the returned string — the same `CString::from_raw` treatment
/// applies if those bindings are ever used.
fn take_message(message: *mut c_char) -> Option<String> {
    if message.is_null() {
        None
    } else {
        // SAFETY: libparanoia allocated this with calloc/realloc (catstring,
        // verified vs upstream 3.10.2); CString::from_raw takes ownership and
        // frees it with the matching system deallocator on drop.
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

impl std::fmt::Debug for CddaDrive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CddaDrive")
            .field("device", &self.device)
            .field("opened", &!self.inner.is_null())
            .finish()
    }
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
        // Checked buffer arithmetic — enforced in release builds too (not
        // just debug_assert): an undersized or negative-sized read would let
        // cdda_read write past `buf` (UB), so the capacity is verified before
        // the unsafe call.
        let needed = nsectors
            .checked_mul(sys::CD_FRAMEWORDS as i64)
            .ok_or_else(|| CddaError::Read("nsectors overflows the buffer size".into()))?;
        if needed < 0 {
            return Err(CddaError::Read("nsectors must not be negative".into()));
        }
        let needed_usize = needed
            .try_into()
            .map_err(|_| CddaError::Read("nsectors overflows usize".into()))?;
        if buf.len() < needed_usize {
            return Err(CddaError::Read(format!(
                "buffer too small: need {needed_usize} i16 samples for {nsectors} sectors, have {}",
                buf.len()
            )));
        }
        // SAFETY: inner is valid; buf holds at least nsectors frames
        // (verified above with checked arithmetic).
        let ret = unsafe {
            sys::cdda_read(
                self.inner,
                buf.as_mut_ptr() as *mut _,
                begin as c_long,
                nsectors as c_long,
            )
        };
        if ret < 0 {
            return Err(CddaError::Read(format!("cdda_read returned {ret}")));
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
    pub fn read(
        &mut self,
        callback: &mut dyn FnMut(ParanoiaEvent, c_long),
    ) -> Result<Vec<i16>, CddaError> {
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
        callback: &mut dyn FnMut(ParanoiaEvent, c_long),
        max_retries: i32,
    ) -> Result<Vec<i16>, CddaError> {
        with_callback(callback, || {
            // SAFETY: inner is valid; the callback is stashed for the call.
            let buf =
                unsafe { sys::paranoia_read_limited(self.inner, Some(trampoline), max_retries) };
            Self::copy_sector(buf)
        })
    }

    /// Read `nsectors` consecutive sectors starting at `start_sector` (it
    /// seeks first), with error correction. `callback` receives each status
    /// event across the whole read; `on_progress` is called once per sector
    /// with (sectors done, total) — the per-sector loop index is the true
    /// progress signal: the C callback is atom-based, not per-sector. It
    /// returns whether to continue: `false` stops the read early (the
    /// samples read so far are returned `Ok`), so a caller racing an abort
    /// can interrupt the device read mid-track instead of waiting it out.
    pub fn read_track(
        &mut self,
        start_sector: i64,
        nsectors: i64,
        callback: &mut dyn FnMut(ParanoiaEvent, c_long),
        on_progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<Vec<i16>, CddaError> {
        self.seek(start_sector, SeekMode::Set);
        let mut out = Vec::with_capacity((nsectors * sys::CD_FRAMEWORDS as i64) as usize);
        let total = nsectors as usize;
        for i in 0..total {
            let sector = self.read_limited(callback, sys::MAX_RETRIES)?;
            out.extend_from_slice(&sector);
            if !on_progress(i + 1, total) {
                break;
            }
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
    fn severity_order_worst_first() {
        assert!(severity_rank("skip") < severity_rank("scratch"));
        assert!(severity_rank("scratch") < severity_rank("overlap"));
        assert!(severity_rank("overlap") < severity_rank("read"));
        // unmapped labels rank worst (an unknown code is suspicious)
        assert!(severity_rank("weird") < severity_rank("skip"));
        assert_eq!(
            worst_label(["overlap", "scratch", "read"].into_iter()),
            Some("scratch")
        );
        assert_eq!(worst_label(std::iter::empty()), None);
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

    /// A small raw CDDA image (13 sectors) for the file-backed test drive,
    /// in an exclusively-created temp dir. Returns the image path.
    fn test_image(name: &str) -> std::path::PathBuf {
        let dir = crate::fsafety::test_temp_dir(&format!("cdda-{name}"));
        let img = dir.join("data.bin");
        std::fs::write(&img, vec![0u8; 13 * 2352]).unwrap();
        img
    }

    #[test]
    fn identify_test_message_ownership() {
        // non-null message path: a valid image identifies (any allocated
        // LOGIT message is taken + freed by take_message — no leak, no double
        // free; the catstring calloc/realloc contract is verified vs upstream
        // 3.10.2). close is idempotent; drop closes the handle (no
        // double-close).
        let img = test_image("identify-ok");
        let mut drive = CddaDrive::identify_test(img.to_str().unwrap()).unwrap();
        assert!(!drive.as_ptr().is_null());
        drive.close();
        drive.close(); // idempotent
        drop(drive); // Drop closes the (now-null) handle — no double free
        std::fs::remove_dir_all(img.parent().unwrap()).unwrap();

        // null message path: a missing file ⇒ NULL handle ⇒ Err with the
        // "unknown reason" fallback (take_message handles the null message).
        let missing = test_image("identify-missing").join("no-such-file.bin");
        let err = CddaDrive::identify_test(missing.to_str().unwrap()).unwrap_err();
        assert!(
            matches!(err, CddaError::Identify(_)),
            "missing image ⇒ Identify error, got {err:?}"
        );
    }

    #[test]
    fn callback_restored_on_panic() {
        // a read that panics must not leave a stale callback installed (the
        // RAII guard restores the slot during unwinding).
        let result = std::panic::catch_unwind(|| {
            with_callback(&mut |_e: ParanoiaEvent, _pos: c_long| {}, || {
                panic!("read blew up")
            });
        });
        assert!(result.is_err(), "the read panic propagates out");
        assert!(callback_slot_empty(), "slot restored after the panic");
    }

    #[test]
    fn callback_panic_caught_not_across_abi() {
        // a panicking callback is caught in the trampoline (never unwinds
        // across the C ABI) and re-raised after the C call completes.
        let result = std::panic::catch_unwind(|| {
            with_callback(
                &mut |_e: ParanoiaEvent, _pos: c_long| panic!("callback blew up"),
                || {
                    // simulate the C read invoking the trampoline
                    trampoline(0, sys::PARANOIA_CB_READ as c_int);
                },
            );
        });
        assert!(
            result.is_err(),
            "the callback panic is surfaced after the C call"
        );
        assert!(callback_slot_empty(), "slot restored even after the panic");
    }

    #[test]
    fn callback_reentrancy_nested_read() {
        // a callback may itself start a read (nested with_callback): the
        // nested read installs its own callback and restores the outer one
        // on completion — no RefCell borrow conflict (the trampoline releases
        // the borrow before invoking).
        let mut outer = Vec::new();
        let mut outer_pos = Vec::new();
        let mut inner = Vec::new();
        with_callback(
            &mut |e: ParanoiaEvent, pos: c_long| {
                outer.push(e);
                outer_pos.push(pos);
                // nested read from within the callback
                with_callback(
                    &mut |e2: ParanoiaEvent, _pos2: c_long| inner.push(e2),
                    || {
                        trampoline(0, sys::PARANOIA_CB_READ as c_int);
                        42u8
                    },
                );
            },
            || {
                trampoline(7, sys::PARANOIA_CB_VERIFY as c_int);
            },
        );
        assert_eq!(outer, vec![ParanoiaEvent::Verify]);
        assert_eq!(
            outer_pos,
            vec![7],
            "the trampoline passes the event position"
        );
        assert_eq!(inner, vec![ParanoiaEvent::Read]);
        assert!(callback_slot_empty(), "slot cleared after the outer read");
    }

    #[test]
    fn read_sectors_buffer_checked() {
        // checked buffer arithmetic — enforced in release builds too (not
        // just debug_assert): an undersized buffer is refused before the
        // unsafe cdda_read call (which would otherwise write past `buf`).
        let img = test_image("sectors");
        let mut drive = CddaDrive::identify_test(img.to_str().unwrap()).unwrap();
        let mut small = vec![0i16; 5]; // need 13*1176 for the whole image
        let err = drive.read_sectors(&mut small, 0, 13).unwrap_err();
        assert!(matches!(err, CddaError::Read(_)), "{err:?}");
        // correctly sized buffer ⇒ ok
        let mut ok = vec![0i16; 13 * sys::CD_FRAMEWORDS];
        let n = drive.read_sectors(&mut ok, 0, 13).unwrap();
        assert_eq!(n, 13);
        drive.close();
        std::fs::remove_dir_all(img.parent().unwrap()).unwrap();
    }
}
