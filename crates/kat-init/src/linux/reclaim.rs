//! Give the Mac as much memory as possible before the host pauses the VM
//! (`kat pause`), on `Msg::Reclaim`.
//!
//! The memory controller in [`super::memory`] trims the page cache to a
//! budget and compacts only when it is worthwhile, because a running guest
//! reads its cache again. A guest about to be frozen will not, so this goes
//! further: write back dirty pages, drop the whole page cache and reclaimable
//! slab, compact, then wait for free page reporting (a couple of seconds after
//! blocks free up) to hand the freed 64 KiB blocks back to macOS before the
//! host freezes the vCPUs.

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use kat_proto::Msg;

use super::service::Notifier;

/// Serializes reclaims; a second request while one runs is answered at once.
static RECLAIMING: AtomicBool = AtomicBool::new(false);

/// How long free page reporting needs to return freed blocks: the kernel
/// reports free blocks a couple of seconds after they appear.
const REPORT_WAIT: Duration = Duration::from_secs(3);

struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        RECLAIMING.store(false, Ordering::Release);
    }
}

fn mem_free_kib() -> u64 {
    fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| super::stats::meminfo_kib(&m, "MemFree:"))
        .unwrap_or(0)
}

/// Write back, drop caches and compact. Returns how much `MemFree` grew.
fn reclaim() -> Result<u64, String> {
    let before = mem_free_kib();
    // SAFETY: sync(2) takes no arguments and cannot fail.
    unsafe { libc::sync() };
    fs::write("/proc/sys/vm/drop_caches", "3").map_err(|e| format!("drop_caches: {e}"))?;
    fs::write("/proc/sys/vm/compact_memory", "1").map_err(|e| format!("compact_memory: {e}"))?;
    thread::sleep(REPORT_WAIT);
    Ok(mem_free_kib().saturating_sub(before) << 10)
}

/// Run one reclaim on a thread of its own and report it with `Msg::ReclaimDone`.
pub fn start_once(notifier: Notifier) {
    if RECLAIMING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        notifier.send(&Msg::ReclaimDone {
            bytes: 0,
            error: "reclaim already in progress".into(),
        });
        return;
    }
    let n = notifier.clone();
    let r = thread::Builder::new()
        .name("reclaim".into())
        .spawn(move || {
            let _guard = Guard;
            let t = Instant::now();
            let msg = match reclaim() {
                Ok(bytes) => {
                    super::log(&format!(
                        "reclaimed {} MiB in {} ms",
                        bytes >> 20,
                        t.elapsed().as_millis()
                    ));
                    Msg::ReclaimDone {
                        bytes,
                        error: String::new(),
                    }
                }
                Err(error) => Msg::ReclaimDone { bytes: 0, error },
            };
            n.send(&msg);
        });
    if let Err(e) = r {
        RECLAIMING.store(false, Ordering::Release);
        notifier.send(&Msg::ReclaimDone {
            bytes: 0,
            error: format!("start reclaim: {e}"),
        });
    }
}
