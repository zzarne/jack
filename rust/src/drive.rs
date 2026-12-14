//! Passive drive monitoring: tray state via kernel uevents + TOC probes.
//!
//! The watcher thread ([`spawn_monitor`]) listens on the kobject-uevent
//! netlink socket — passive, no drive ioctl — and probes on media events:
//! [`crate::toc::read_device_toc`] succeeding means a disc is seated (and
//! refreshes the cached disc id). The probe is **deferred while any tab
//! runs** (the drive serializes ioctls — a queued read would stall the
//! rip) and re-runs on the next idle tick (the socket's receive timeout
//! doubles as the idle ticker). Tray control ([`tray`]) is the only active
//! touch: CDROMEJECT / CDROMCLOSETRAY.
//!
//! `auto_read` turns a media-present probe into the `+` flow
//! ([`SessionManager::add_new_tab`] — dedups by disc id), so a tray close
//! reads the disc without pressing anything.
//!
//! The cached state ([`DriveState`]) lives on the [`SessionManager`];
//! `GET /api/drive` reads it, so UI polling never touches the drive.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::session::SessionManager;
use crate::toc;

/// Cached drive state: refreshed by the watcher's probes, read by
/// `GET /api/drive` (cheap — polling never touches the drive).
#[derive(Clone, Debug, Default)]
pub struct DriveState {
    /// Configured device path.
    pub device: String,
    /// A disc is currently seated (the last probe succeeded).
    pub media: bool,
    /// Disc id of the seated disc (`None` = empty tray / unreadable).
    pub disc_id: Option<String>,
}

/// The sysfs unit path suffix (`/sr0`) for a device node. `/dev/cdrom` is
/// often an alias *node* (not a symlink) for the kernel device, so the
/// node's basename is not the kernel name: resolve through the device
/// number (`/sys/dev/block/MAJOR:MINOR` → the kernel device's sysfs path)
/// and take the last component. Falls back to the node's own basename
/// (regular files / test seams).
pub fn sysfs_unit(device: &str) -> String {
    let path = std::path::Path::new(device);
    if let Ok(meta) = std::fs::metadata(path) {
        use std::os::unix::fs::MetadataExt;
        // st_dev packs (major << 8) | minor in the low 32 bits (the high
        // extension bits stay zero for optical drives)
        let dev = meta.dev();
        let major = (dev >> 8) & 0xfff;
        let minor = dev & 0xff;
        let syspath = std::path::Path::new("/sys/dev/block").join(format!("{major}:{minor}"));
        if let Ok(target) = syspath.canonicalize()
            && let Some(name) = target.file_name()
        {
            return format!("/{}", name.to_string_lossy());
        }
    }
    path.file_name()
        .map(|n| format!("/{}", n.to_string_lossy()))
        .unwrap_or_default()
}

/// Parse a kobject uevent message body (NUL-separated `KEY=VALUE` pairs;
/// the first entry is `<action>@<syspath>` and carries no `=`).
pub fn parse_uevent(payload: &[u8]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for part in payload.split(|b| *b == 0) {
        if let Ok(s) = std::str::from_utf8(part)
            && let Some((k, v)) = s.split_once('=')
        {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

/// Whether a uevent is a media event for the watched drive: its DEVPATH is
/// the drive's device node in sysfs (ends with the [`sysfs_unit`] suffix).
pub fn uevent_wanted(fields: &HashMap<String, String>, unit: &str) -> bool {
    fields
        .get("DEVPATH")
        .map(|p| p.ends_with(unit))
        .unwrap_or(false)
}

/// Tray control: `eject` opens the tray (CDROMEJECT), otherwise it closes
/// (CDROMCLOSETRAY). Regular-file devices (test seams) have no tray: a
/// no-op success. The ioctl may queue behind a running read (the drive
/// serializes) — the caller keeps it off the async runtime.
pub fn tray(device: &str, eject: bool) -> std::io::Result<()> {
    let path = std::path::Path::new(device);
    if path.is_file() {
        return Ok(());
    }
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new().read(true).open(path)?;
    // the uapi `linux/cdrom.h` values (libc does not export these; note
    // 0x5311 is CDROM_GET_MCN, not CLOSETRAY)
    const CDROMEJECT: libc::c_ulong = 0x5309;
    const CDROMCLOSETRAY: libc::c_ulong = 0x5319;
    let req = if eject { CDROMEJECT } else { CDROMCLOSETRAY };
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), req) };
    // ioctl convention: negative = error (errno set); a positive result can
    // carry the command status (the sr eject path does) — not a failure
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Spawn the drive watcher thread: an initial probe (a disc may already be
/// seated), then a probe per media uevent for the configured device. The
/// probe defers while any tab runs and re-runs on the next idle tick.
/// `auto_read` turns a media-present probe into the `+` flow.
pub fn spawn_monitor(session: Arc<SessionManager>) {
    // auto_read needs a runtime to drive `add_new_tab`; capture it here
    // (the watcher runs on its own std thread)
    let handle = tokio::runtime::Handle::try_current().ok();
    std::thread::Builder::new()
        .name("drive-monitor".to_string())
        .spawn(move || monitor(session, handle))
        .ok();
}

/// The watcher loop (see [`spawn_monitor`]).
fn monitor(session: Arc<SessionManager>, handle: Option<tokio::runtime::Handle>) {
    let unit = sysfs_unit(&session.drive_source().0);
    let mut pending = probe(&session, handle.as_ref());
    let socket = match netlink_socket() {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!(" *warning* drive monitor: uevent netlink: {e}");
            None
        }
    };
    loop {
        // re-probe a deferred probe once the drive is idle again
        if pending && !session.any_running() {
            pending = probe(&session, handle.as_ref());
        }
        match &socket {
            Some(sock) => match recv(sock) {
                Ok(payload) => {
                    let fields = parse_uevent(&payload);
                    if uevent_wanted(&fields, &unit) && probe(&session, handle.as_ref()) {
                        pending = true;
                    }
                }
                // the receive timeout: no event (the idle re-probe above
                // already ran); keep listening
                Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => {}
                Err(_) => break,
            },
            // no socket: nothing wakes the loop — keep the idle re-probe
            // going while one is pending, then retire
            None => {
                if !pending {
                    break;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

/// One probe: read the drive TOC (ok = disc seated) and refresh the cached
/// state; on success also run the `+` flow when `auto_read` is set.
/// Returns true when the probe was deferred (a tab runs — the drive
/// serializes ioctls), so the caller re-runs it on the next idle tick.
fn probe(session: &Arc<SessionManager>, handle: Option<&tokio::runtime::Handle>) -> bool {
    if session.any_running() {
        return true;
    }
    let (device, effort, auto_read) = session.drive_source();
    let state = match toc::read_device_toc(&device, effort) {
        Ok(t) => DriveState {
            device,
            media: true,
            disc_id: Some(crate::discid::from_toc(&t).musicbrainz),
        },
        Err(_) => DriveState {
            device,
            media: false,
            disc_id: None,
        },
    };
    session.set_drive(state.clone());
    if state.media
        && auto_read
        && let Some(h) = handle
    {
        // the `+` flow: add (or select, dedup by disc id) a tab for the disc
        match h.block_on(session.add_new_tab(None)) {
            Ok(tab) => {
                eprintln!(
                    "auto-read: disc seated — tab {}",
                    crate::discid::from_toc(&tab.toc).musicbrainz
                );
            }
            Err(e) => eprintln!(" *warning* auto-read: {e}"),
        }
    }
    false
}

/// Open the kobject-uevent netlink socket: bound to the uevent multicast
/// group, pid 0 (kernel-assigned), with a 2 s receive timeout (the idle
/// ticker for deferred re-probes).
fn netlink_socket() -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            libc::NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // the uapi sockaddr_nl has a private padding field: zero-init, then set
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    addr.nl_pid = 0; // kernel-assigned
    addr.nl_groups = 1; // the uevent group
    let rc = unsafe {
        libc::bind(
            fd,
            &addr as *const libc::sockaddr_nl as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(e);
    }
    // a receive timeout wakes `recv` every 2 s even with no events
    let tv = libc::timeval {
        tv_sec: 2,
        tv_usec: 0,
    };
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &tv as *const libc::timeval as *const libc::c_void,
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// Receive one uevent message body.
fn recv(sock: &std::os::fd::OwnedFd) -> std::io::Result<Vec<u8>> {
    use std::os::fd::AsRawFd;
    let mut buf = vec![0u8; 8192];
    let n = unsafe {
        libc::recv(
            sock.as_raw_fd(),
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
            0,
        )
    };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Options, TocEffort};
    use crate::db::Db;

    /// A synthetic image device with a readable TOC (the watcher's probe
    /// seam: regular files stand in for the drive).
    fn image_device(dir: &std::path::Path, name: &str, blocks: u64) -> std::path::PathBuf {
        let path = dir.join(name);
        let raw: Vec<u8> = (0..blocks * 2352).map(|i| ((i * 37) % 256) as u8).collect();
        std::fs::write(&path, raw).unwrap();
        path
    }

    fn session_for(device: &std::path::Path, auto_read: bool) -> Arc<SessionManager> {
        let dir = device.parent().unwrap().to_path_buf();
        let mut opts = Options::default();
        opts.device = device.to_string_lossy().into_owned();
        opts.auto_read = auto_read;
        opts.workdir = dir.clone();
        opts.search = vec![dir.display().to_string()];
        let db = Arc::new(Db::open(&dir.join("jack.db")).unwrap());
        Arc::new(SessionManager::new(opts, dir.join("jack4rc"), db))
    }

    #[test]
    fn parse_uevent_extracts_action_and_devpath() {
        let payload = b"change@/devices/virtual/block/sr0\0ACTION=change\0SUBSYSTEM=block\0DEVPATH=/devices/virtual/block/sr0\0SEQNUM=42\0";
        let f = parse_uevent(payload);
        assert_eq!(f.get("ACTION").map(String::as_str), Some("change"));
        assert_eq!(
            f.get("DEVPATH").map(String::as_str),
            Some("/devices/virtual/block/sr0")
        );
        // the watched drive's unit matches; another disk does not
        assert!(uevent_wanted(&f, "/sr0"));
        assert!(!uevent_wanted(&f, "/sda"));
        // a payload without DEVPATH never matches
        assert!(!uevent_wanted(&parse_uevent(b"ACTION=change\0"), "/sr0"));
    }

    #[test]
    fn sysfs_unit_falls_back_to_the_node_basename() {
        // a regular file (test seam): no /sys/dev/block entry → the node's
        // own basename is the unit (uevents never match it — fine)
        let dir = std::env::temp_dir().join(format!("jackrs-unit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("img.bin");
        std::fs::write(&f, [0u8; 4]).unwrap();
        assert_eq!(sysfs_unit(f.to_str().unwrap()), "/img.bin");
    }

    #[test]
    fn tray_on_a_regular_file_is_a_noop() {
        // file devices (test seams) have no tray: both roles succeed
        let dir = std::env::temp_dir().join(format!("jackrs-drive-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = image_device(&dir, "tray.bin", 1);
        tray(img.to_str().unwrap(), true).unwrap();
        tray(img.to_str().unwrap(), false).unwrap();
    }

    #[tokio::test]
    async fn boot_probe_and_auto_read() {
        let dir = std::env::temp_dir().join(format!("jackrs-drive-boot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = image_device(&dir, "boot.bin", 500);
        let expected = crate::discid::from_toc(
            &toc::read_device_toc(img.to_str().unwrap(), TocEffort::default()).unwrap(),
        )
        .musicbrainz;
        let session = session_for(&img, true);
        // before the watcher: nothing cached
        assert!(!session.drive().media);
        spawn_monitor(session.clone());
        // the boot probe refreshes the cache and auto_read opens the tab
        let mut opened = false;
        for _ in 0..50 {
            if session.drive().media && session.list_tabs().iter().any(|t| t.disc_id == expected) {
                opened = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let d = session.drive();
        assert!(d.media, "the boot probe should seat the media");
        assert_eq!(d.disc_id.as_deref(), Some(expected.as_str()));
        assert!(opened, "auto_read should open a tab for the disc");
    }

    #[tokio::test]
    async fn running_disc_defers_probes() {
        let dir = std::env::temp_dir().join(format!("jackrs-drive-defer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = image_device(&dir, "defer.bin", 500);
        let session = session_for(&img, false);
        assert!(!session.any_running());
        assert_eq!(session.running_disc(), None);
        // a running tab defers the probe: the cache stays untouched
        let tab = session
            .add_tab(toc::read_device_toc(img.to_str().unwrap(), TocEffort::default()).unwrap())
            .unwrap();
        *tab.state.lock().unwrap() = crate::session::RipState::Running;
        assert!(session.any_running());
        assert_eq!(
            session.running_disc().as_deref(),
            Some(tab.disc_id.as_str())
        );
        assert!(probe(&session, None), "a running tab defers the probe");
        assert!(!session.drive().media);
    }
}
