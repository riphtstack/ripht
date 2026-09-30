//! The process resident set size behind `ripht_process_memory`.
//!
//! PHP's own counters (`memory_get_usage()` and its siblings) cover only the Zend
//! heap. The resident set size covers the whole process: the Zend heap, the Rust
//! host, loaded libraries, and every thread stack. It is read from the kernel:
//!
//! ```text
//! Linux    rss   /proc/self/statm field 2 (resident pages) × sysconf(_SC_PAGESIZE)
//!          peak  getrusage(RUSAGE_SELF).ru_maxrss, in KiB
//! macOS    rss   proc_pidinfo(PROC_PIDTASKINFO).pti_resident_size
//!          peak  getrusage(RUSAGE_SELF).ru_maxrss, in bytes
//! Windows  rss   K32GetProcessMemoryInfo(GetCurrentProcess()).WorkingSetSize
//!          peak  the same call's PeakWorkingSetSize
//! ```
//!
//! The kernel samples the two figures separately, so the peak is reported as at
//! least the current size. A failed read is the refusal reason
//! `rss_unavailable: <os error>`.
//!
//! A host binary that installs [`crate::alloc::CountingAllocator`] also gets the Rust
//! heap counters: `rust_used` (live bytes), `rust_allocations` (live allocations), and
//! `rust_allocated_total` (bytes handed out since start). Without the wrapper the three
//! keys are absent, never zero.

use std::io;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::mem::MaybeUninit;

use ripht_php_sapi::native::PhpValue;

use super::protocol;
use crate::alloc::AllocCounters;

/// The process resident set size now and at its peak, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Resident {
    pub(super) rss: u64,
    pub(super) peak_rss: u64,
}

/// Reads the resident set size and its peak, or the refusal reason.
pub(super) fn read() -> Result<Resident, String> {
    let rss = resident_size().map_err(refusal)?;
    let peak_rss = peak_resident_size().map_err(refusal)?;

    Ok(Resident {
        rss,
        peak_rss: peak_rss.max(rss),
    })
}

/// The value `ripht_process_memory` answers with: `{ok, rss, peak_rss}` or the
/// refusal. When the host binary installs [`CountingAllocator`], `rust` is its reading
/// ([`crate::alloc::counters`]) and the ok shape also carries `rust_used`,
/// `rust_allocations`, and `rust_allocated_total`; without it those keys are absent.
///
/// [`CountingAllocator`]: crate::alloc::CountingAllocator
pub(super) fn value(read: Result<Resident, String>, rust: Option<AllocCounters>) -> PhpValue {
    let resident = match read {
        Ok(resident) => resident,
        Err(reason) => return protocol::refused_value(&reason),
    };

    let mut fields = vec![
        ("rss", PhpValue::from(saturating_int(resident.rss))),
        (
            "peak_rss",
            PhpValue::from(saturating_int(resident.peak_rss)),
        ),
    ];
    if let Some(rust) = rust {
        fields.extend([
            (
                "rust_used",
                PhpValue::from(saturating_int(rust.live_bytes as u64)),
            ),
            (
                "rust_allocations",
                PhpValue::from(saturating_int(rust.live_allocations as u64)),
            ),
            (
                "rust_allocated_total",
                PhpValue::from(saturating_int(rust.total_allocated)),
            ),
        ]);
    }

    protocol::ok_value(fields)
}

fn refusal(error: io::Error) -> String {
    format!("rss_unavailable: {error}")
}

fn saturating_int(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

#[cfg(target_os = "linux")]
fn resident_size() -> io::Result<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm")?;
    let pages = statm
        .split_whitespace()
        .nth(1)
        .and_then(|field| field.parse::<u64>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed /proc/self/statm"))?;

    // SAFETY: `sysconf` takes a plain integer name and touches no caller memory.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = u64::try_from(page_size).map_err(|_| io::Error::last_os_error())?;

    Ok(pages.saturating_mul(page_size))
}

#[cfg(target_os = "macos")]
fn resident_size() -> io::Result<u64> {
    const INFO_SIZE: libc::c_int = size_of::<libc::proc_taskinfo>() as libc::c_int;

    let pid = libc::c_int::try_from(std::process::id())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "pid out of range"))?;
    let mut info = MaybeUninit::<libc::proc_taskinfo>::uninit();
    // SAFETY: `info` is `INFO_SIZE` writable bytes, exactly one `proc_taskinfo`,
    // the buffer `PROC_PIDTASKINFO` fills; `pid` is this process. The kernel
    // writes at most `INFO_SIZE` bytes and returns how many it wrote.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            INFO_SIZE,
        )
    };
    if written <= 0 {
        return Err(io::Error::last_os_error());
    }
    if written != INFO_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "short proc_taskinfo",
        ));
    }

    // SAFETY: `proc_pidinfo` reported writing all `INFO_SIZE` bytes, so every
    // field of the plain-integer struct is initialized.
    let info = unsafe { info.assume_init() };

    Ok(info.pti_resident_size)
}

#[cfg(windows)]
fn resident_size() -> io::Result<u64> {
    Ok(process_memory_counters()?.WorkingSetSize as u64)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn resident_size() -> io::Result<u64> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn peak_resident_size() -> io::Result<u64> {
    let mut usage = MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: `usage` is one writable `rusage`, which `getrusage` fills for
    // `RUSAGE_SELF` on success.
    let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `getrusage` returned 0, so it filled `usage`.
    let usage = unsafe { usage.assume_init() };
    let max_rss = u64::try_from(usage.ru_maxrss).unwrap_or(0);

    Ok(if cfg!(target_os = "linux") {
        max_rss.saturating_mul(1024)
    } else {
        max_rss
    })
}

#[cfg(windows)]
fn peak_resident_size() -> io::Result<u64> {
    Ok(process_memory_counters()?.PeakWorkingSetSize as u64)
}

/// This process's memory counters, whose working set is its resident set.
#[cfg(windows)]
fn process_memory_counters()
-> io::Result<windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    const COUNTERS_SIZE: u32 = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;

    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: COUNTERS_SIZE,
        ..PROCESS_MEMORY_COUNTERS::default()
    };
    // SAFETY: `counters` is one writable `PROCESS_MEMORY_COUNTERS` of exactly
    // `COUNTERS_SIZE` bytes, the size passed as `cb`. `GetCurrentProcess` returns a
    // pseudo-handle that needs no closing and is always valid for this process.
    let status =
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut counters, COUNTERS_SIZE) };
    if status == 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(counters)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn peak_resident_size() -> io::Result<u64> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;
    use std::io;

    use ripht_php_sapi::native::PhpValue;

    use super::{Resident, read, refusal, value};
    use crate::alloc::{self, AllocCounters};
    use crate::extension::floor::protocol;

    const MIB: u64 = 1 << 20;

    #[test]
    fn resident_size_is_positive_and_peak_covers_it() {
        let resident = read().expect("resident size");

        assert!(resident.rss > 0, "{resident:?}");
        assert!(resident.peak_rss >= resident.rss, "{resident:?}");
    }

    #[test]
    fn touching_64_mib_raises_the_resident_size_by_at_least_32_mib() {
        let before = read().expect("resident size before").rss;
        let mut block = vec![0_u8; 64 * MIB as usize];
        for page in block.iter_mut().step_by(4096) {
            *page = 1;
        }
        black_box(&block);
        let after = read().expect("resident size after").rss;
        drop(block);

        assert!(
            after.saturating_sub(before) >= 32 * MIB,
            "before {before}, after {after}"
        );
    }

    #[test]
    fn the_answer_is_the_ok_shape_or_the_refusal() {
        let resident = Resident {
            rss: 4096,
            peak_rss: 8192,
        };

        assert_eq!(
            value(Ok(resident), None),
            protocol::ok_value([
                ("rss", PhpValue::from(4096_i64)),
                ("peak_rss", PhpValue::from(8192_i64)),
            ])
        );
        assert_eq!(
            value(Err("rss_unavailable: denied".to_string()), None),
            protocol::refused_value("rss_unavailable: denied")
        );
    }

    #[test]
    fn installed_rust_counters_add_three_keys_after_the_resident_figures() {
        let resident = Resident {
            rss: 4096,
            peak_rss: 8192,
        };
        let rust = AllocCounters {
            live_bytes: 640,
            live_allocations: 3,
            total_allocated: 1024,
        };

        assert_eq!(
            value(Ok(resident), Some(rust)),
            protocol::ok_value([
                ("rss", PhpValue::from(4096_i64)),
                ("peak_rss", PhpValue::from(8192_i64)),
                ("rust_used", PhpValue::from(640_i64)),
                ("rust_allocations", PhpValue::from(3_i64)),
                ("rust_allocated_total", PhpValue::from(1024_i64)),
            ])
        );
        assert_eq!(
            value(Err("rss_unavailable: denied".to_string()), Some(rust)),
            protocol::refused_value("rss_unavailable: denied")
        );
    }

    #[test]
    fn a_process_without_the_counting_allocator_answers_without_the_rust_keys() {
        let resident = Resident {
            rss: 4096,
            peak_rss: 8192,
        };

        assert_eq!(
            value(Ok(resident), alloc::counters()),
            value(Ok(resident), None)
        );
    }

    #[test]
    fn a_failed_read_names_the_os_error() {
        let reason = refusal(io::Error::from_raw_os_error(1));

        assert!(reason.starts_with("rss_unavailable: "), "{reason}");
        assert!(reason.contains("os error 1"), "{reason}");
    }
}
