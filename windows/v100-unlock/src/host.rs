//! What the program needs from the host: privilege, a lock, cancellation, and
//! the cards' BARs. Linux reaches BAR0 through sysfs; Windows through the
//! `v100bar0.sys` helper.

use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(unix)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::bar0::{Access, Bar0, Regs};
use crate::card::{Bdf, Card};
#[cfg(unix)]
use crate::card::{discover, SYSFS_PCI};
#[cfg(unix)]
use crate::mmap::MmapBar0;
use crate::outcome::{Kind, Outcome};
use crate::run::Unit;

/// A card behind dynamic dispatch, so real and simulated cards share one path.
pub type AnyUnit<'a> = Unit<Box<dyn Bar0 + 'a>>;

/// In /run, which only root can write to, so no other user can pre-create
/// the lock or hold it to block a run.
#[cfg(unix)]
const LOCK_PATH: &str = "/run/v100-unlock.lock";
/// Under %ProgramData%, which every user of the machine shares.
#[cfg(windows)]
const LOCK_PATH: &str = r"C:\ProgramData\v100-unlock.lock";

static CANCELLED: AtomicBool = AtomicBool::new(false);

pub fn cancelled() -> bool {
    CANCELLED.load(Ordering::SeqCst)
}

#[cfg(unix)]
extern "C" fn on_signal(_: libc::c_int) {
    CANCELLED.store(true, Ordering::SeqCst);
}

#[cfg(windows)]
unsafe extern "system" fn on_console_event(kind: u32) -> i32 {
    use windows_sys::Win32::System::Console::{CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT};
    CANCELLED.store(true, Ordering::SeqCst);
    if matches!(kind, CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT) {
        // Windows ends the process as soon as this handler returns for these
        // events. Give the run time to see the flag and put every card back
        // (a run takes about a second; Windows allows about five).
        std::thread::sleep(std::time::Duration::from_secs(4));
    }
    1
}

/// Cancel on SIGINT, SIGTERM or SIGHUP (a dropped ssh session) on Linux, or on
/// Ctrl-C, Ctrl-Break, a closed console, logoff or shutdown on Windows, and,
/// when a front end drives the run, when it closes our stdin.
pub fn watch_for_cancel(watch_stdin: bool) {
    #[cfg(unix)]
    {
        let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
            unsafe { libc::signal(signal, handler) };
        }
    }
    #[cfg(windows)]
    {
        // SAFETY: registers a handler that only stores to an atomic and sleeps.
        unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console_event), 1) };
    }
    if watch_stdin {
        std::thread::spawn(|| {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            CANCELLED.store(true, Ordering::SeqCst);
        });
    }
}

#[cfg(unix)]
pub fn require_root() -> Result<(), Outcome> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        Ok(())
    } else {
        Err(refused(
            "needs root to reach the GPU registers: run it with sudo",
        ))
    }
}

/// On Windows the helper's device object admits only Administrators and
/// SYSTEM, so opening it is the privilege check; see [`open_cards`].
#[cfg(windows)]
pub fn require_root() -> Result<(), Outcome> {
    Ok(())
}

/// One v100-unlock at a time. The lock is held until the file is dropped.
pub fn lock() -> Result<File, Outcome> {
    lock_at(&[LOCK_PATH])
}

/// [`lock`] on the first of `paths` that can be opened.
#[cfg(unix)]
fn lock_at(paths: &[&str]) -> Result<File, Outcome> {
    let file = paths
        .iter()
        .find_map(|path| {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .mode(0o644)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
                .ok()
        })
        .ok_or_else(|| {
            refused(format!(
                "cannot create the lock file {}",
                paths.join(" or ")
            ))
        })?;
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(refused("another v100-unlock is already running"));
    }
    Ok(file)
}

/// [`lock`] on the first of `paths` that can be opened. Opening with no
/// sharing is the lock: a second open fails with a sharing violation until
/// the first handle is closed. A reparse point (symlink) is never followed.
#[cfg(windows)]
fn lock_at(paths: &[&str]) -> Result<File, Outcome> {
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let mut busy = false;
    for path in paths {
        match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(file) => {
                let symlink = file.metadata().map(|m| m.file_type().is_symlink()).unwrap_or(true);
                if symlink {
                    continue;
                }
                return Ok(file);
            }
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => busy = true,
            Err(_) => {}
        }
    }
    if busy {
        Err(refused("another v100-unlock is already running"))
    } else {
        Err(refused(format!(
            "cannot create the lock file {}",
            paths.join(" or ")
        )))
    }
}

/// The cards the user named, in PCI order; every card if none was named.
pub fn select(cards: Vec<Card>, wanted: &[Bdf]) -> Result<Vec<Card>, Outcome> {
    if let Some(missing) = wanted.iter().find(|w| !cards.iter().any(|c| &c.bdf == *w)) {
        return Err(refused(format!("no Tesla V100 at {missing}")));
    }
    Ok(cards
        .into_iter()
        .filter(|card| wanted.is_empty() || wanted.contains(&card.bdf))
        .collect())
}

/// Every selected Tesla V100 in this machine, with its BAR0 mapped.
#[cfg(unix)]
pub fn open_cards(wanted: &[Bdf], access: Access) -> Result<Vec<AnyUnit<'static>>, Outcome> {
    let sysfs = Path::new(SYSFS_PCI);
    let found = discover(sysfs).map_err(|e| refused(e.to_string()))?;
    select(found, wanted)?
        .into_iter()
        .map(|card| {
            let bar = MmapBar0::open(&card.resource0(sysfs), access)
                .map_err(|e| refused(format!("{}: {e}", card.bdf.short())))?;
            let regs = Regs::new(Box::new(bar) as Box<dyn Bar0>, access);
            Ok(Unit { card, regs })
        })
        .collect()
}

/// Every selected Tesla V100 in this machine, reached through the helper.
///
/// Windows' Configuration Manager says where each card's BAR0 is; the helper
/// verifies that against the card itself before mapping it, and its own
/// reading of the device ID is the one used to pick the model.
#[cfg(windows)]
pub fn open_cards(wanted: &[Bdf], access: Access) -> Result<Vec<AnyUnit<'static>>, Outcome> {
    use crate::card::model_for;
    use crate::winbar0::{discover, Device, WinBar0};

    let device = Device::open().map_err(|e| refused(e.to_string()))?;
    for card in discover().map_err(|e| refused(e.to_string()))? {
        device.add(&card).map_err(|e| refused(e.to_string()))?;
    }
    let mut found = Vec::new();
    for (index, entry) in device
        .list()
        .map_err(|e| refused(e.to_string()))?
        .iter()
        .enumerate()
    {
        let bdf: Bdf = format!(
            "0000:{:02x}:{:02x}.{:x}",
            entry.bus, entry.device, entry.function
        )
        .parse()
        .map_err(|_| refused(format!("helper reported a bad PCI address {entry:?}")))?;
        let Some(model) = u16::try_from(entry.device_id).ok().and_then(model_for) else {
            continue;
        };
        found.push((index as u32, Card { bdf, model }));
    }
    found.sort_by(|a, b| a.1.bdf.cmp(&b.1.bdf));
    let cards: Vec<Card> = found.iter().map(|(_, c)| c.clone()).collect();
    let chosen = select(cards, wanted)?;
    Ok(chosen
        .into_iter()
        .map(|card| {
            let index = found
                .iter()
                .find(|(_, c)| c.bdf == card.bdf)
                .map(|(i, _)| *i)
                .expect("selected from this list");
            let bar = WinBar0::new(device.clone(), index, access);
            let regs = Regs::new(Box::new(bar) as Box<dyn Bar0>, access);
            Unit { card, regs }
        })
        .collect())
}

pub fn refused(reason: impl Into<String>) -> Outcome {
    Outcome::new(Kind::Refused, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_lock(tag: &str) -> String {
        let path =
            std::env::temp_dir().join(format!("v100-unlock-{tag}-{}.lock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn only_one_run_holds_the_lock() {
        let path = temp_lock("lock");
        let first = lock_at(&[&path]).expect("first lock");
        let second = lock_at(&[&path]).expect_err("second lock while the first is held");
        assert_eq!(second.summary, "another v100-unlock is already running");
        drop(first);
        assert!(
            lock_at(&[&path]).is_ok(),
            "free again once the holder is gone"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn the_lock_never_follows_a_symlink() {
        let path = temp_lock("symlink");
        let target = format!("{path}.target");
        std::fs::write(&target, "do not touch").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(lock_at(&[&path]).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "do not touch");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&target);
    }

    #[test]
    fn the_lock_falls_back_to_the_next_path() {
        let path = temp_lock("fallback");
        let missing = std::env::temp_dir().join("nonexistent-dir").join("v100-unlock.lock");
        assert!(lock_at(&[missing.to_str().unwrap(), &path]).is_ok());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn selecting_cards_keeps_pci_order_and_refuses_strangers() {
        let model = crate::card::model_for(0x1db1).unwrap();
        let card = |bdf: &str| Card {
            bdf: bdf.parse().unwrap(),
            model,
        };
        let all = vec![
            card("0000:04:00.0"),
            card("0000:06:00.0"),
            card("0000:08:00.0"),
        ];
        let pick = |wanted: &[&str]| {
            let wanted: Vec<Bdf> = wanted.iter().map(|w| w.parse().unwrap()).collect();
            select(all.clone(), &wanted).map(|cards| {
                cards
                    .iter()
                    .map(|c| c.bdf.short().to_string())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(pick(&[]).unwrap(), ["04:00.0", "06:00.0", "08:00.0"]);
        assert_eq!(
            pick(&["0000:08:00.0", "0000:04:00.0"]).unwrap(),
            ["04:00.0", "08:00.0"]
        );
        assert_eq!(
            pick(&["0000:05:00.0"]).unwrap_err().summary,
            "no Tesla V100 at 0000:05:00.0"
        );
    }
}
