//! Bounded process-group retirement used by [`super::OwnedProcessRegistry`] to
//! verify that every member of a child's Unix process group exits before the
//! session leader is reaped.

use std::collections::HashSet;
use std::io;
use std::time::{Duration, Instant};

use crate::process::ProcessIdentity;
use crate::process::events::{ProcessEvent, ProcessEventWait, wake_channel};

const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn deadline() -> Instant {
    Instant::now() + CLEANUP_TIMEOUT
}

pub(super) fn retire_group(leader: u32, deadline: Instant) -> io::Result<()> {
    require_budget(deadline)?;

    let (_wake, receiver) = wake_channel().map_err(io::Error::other)?;
    let mut observer = ProcessEventWait::observer(receiver).map_err(io::Error::other)?;
    let mut terminal = HashSet::new();

    loop {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "owned cleanup budget expired",
            ));
        }

        let mut pending = HashSet::new();

        for process in members(leader, deadline)? {
            require_budget(deadline)?;

            if terminal.contains(&process) {
                continue;
            }

            if let Err(error) = observer.watch(process) {
                if !process.is_current().map_err(io::Error::other)? {
                    continue;
                }

                return Err(io::Error::other(error));
            }

            pending.insert(process);
        }

        // SAFETY: the caller retains an unreaped Child created with setsid.
        // Its reserved PID therefore still names only the owned process group.
        let signaled = unsafe { libc::kill(-(leader as libc::pid_t), libc::SIGKILL) };

        if signaled == -1 {
            let error = io::Error::last_os_error();

            if error.raw_os_error() != Some(libc::ESRCH)
                && error.raw_os_error() != Some(libc::EPERM)
            {
                return Err(error);
            }
        }

        if pending.is_empty() {
            return Ok(());
        }

        while !pending.is_empty() {
            let events = observer
                .wait_until(Some(deadline))
                .map_err(io::Error::other)?;

            for event in events.into_events() {
                match event {
                    ProcessEvent::ProcessExited { process, .. } => {
                        pending.remove(&process);
                        terminal.insert(process);
                    }
                    ProcessEvent::DeadlineReached => {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "owned producers did not exit",
                        ));
                    }
                    _ => return Err(io::Error::other("owned cleanup observation source failed")),
                }
            }
        }

        // Recheck after every observed exit set: a producer could have forked
        // between the initial census and SIGKILL. Exited identities are kept
        // until the leader is reaped, without collecting descendant statuses.
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "owned cleanup census exceeded its deadline",
            ));
        }
    }
}

fn require_budget(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "owned cleanup census exceeded its deadline",
        ));
    }

    Ok(())
}

fn members(leader: u32, deadline: Instant) -> io::Result<Vec<ProcessIdentity>> {
    let pids = group_pids(leader, deadline)?;

    if !pids.contains(&leader) {
        return Err(io::Error::other(
            "owned unreaped leader is absent from the process-group census",
        ));
    }

    let mut members = Vec::new();

    for pid in pids {
        require_budget(deadline)?;

        let Some(identity) = ProcessIdentity::read(pid).map_err(io::Error::other)? else {
            continue;
        };

        // SAFETY: this metadata read checks group membership without granting
        // signal authority. The caller retains the unreaped owned leader.
        let group = unsafe { libc::getpgid(pid as libc::pid_t) };

        if group == -1 {
            let error = io::Error::last_os_error();

            if error.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }

            return Err(error);
        }

        if group == leader as libc::pid_t && identity.is_current().map_err(io::Error::other)? {
            members.push(identity);
        }
    }

    Ok(members)
}

#[cfg(target_os = "macos")]
fn group_pids(leader: u32, deadline: Instant) -> io::Result<Vec<u32>> {
    // sys/proc_info.h defines this selector for proc_listpids. Group-specific
    // enumeration avoids consulting unrelated processes or accepting sysinfo's
    // best-effort snapshots as a complete ownership census.
    const PROC_PGRP_ONLY: u32 = 2;

    require_budget(deadline)?;

    // SAFETY: a null buffer requests the kernel's required census size.
    let required = unsafe { libc::proc_listpids(PROC_PGRP_ONLY, leader, std::ptr::null_mut(), 0) };

    if required <= 0 {
        return Err(io::Error::other(
            "owned process-group census size is unavailable",
        ));
    }

    let mut pids = vec![0u32; required as usize / size_of::<u32>() + 64];
    let bytes = i32::try_from(pids.len() * size_of::<u32>()).map_err(io::Error::other)?;

    require_budget(deadline)?;

    // SAFETY: pids owns writable storage for exactly the advertised byte count.
    let written =
        unsafe { libc::proc_listpids(PROC_PGRP_ONLY, leader, pids.as_mut_ptr().cast(), bytes) };

    if written <= 0 || written >= bytes || !(written as usize).is_multiple_of(size_of::<u32>()) {
        return Err(io::Error::other(
            "owned process-group census is unavailable or truncated",
        ));
    }

    pids.truncate(written as usize / size_of::<u32>());
    pids.retain(|pid| *pid != 0);

    Ok(pids)
}

#[cfg(target_os = "linux")]
fn group_pids(leader: u32, deadline: Instant) -> io::Result<Vec<u32>> {
    let mut members = Vec::new();

    for entry in std::fs::read_dir("/proc")? {
        require_budget(deadline)?;

        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };

        // SAFETY: getpgid reads numeric PID metadata and grants no authority.
        let group = unsafe { libc::getpgid(pid as libc::pid_t) };

        if group == -1 {
            let error = io::Error::last_os_error();

            if error.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }

            return Err(error);
        }

        if group == leader as libc::pid_t {
            members.push(pid);
        }
    }

    Ok(members)
}
