use std::process::Stdio;

use super::super::cleanup;
use super::super::retirement_tests::sleeping;
use super::*;

fn retire(mut child: Leader) {
    child
        .retire(cleanup::deadline(), cleanup::retire_group)
        .unwrap();
}

#[test]
fn a_newer_child_with_the_pid_is_neither_signaled_nor_reaped() {
    let mut child = sleeping();
    let newer = child.identity;

    child.identity =
        ProcessIdentity::from_start_token(child.id(), newer.start_token() - 1).unwrap();

    let signaled = child.signal(Recipient::Group, ProcessSignal::Kill).unwrap();
    let retired = child.retire(cleanup::deadline(), cleanup::retire_group);

    assert_eq!(signaled, ProcessSignalOutcome::Gone);

    assert_eq!(retired.unwrap_err().raw_os_error(), Some(libc::ECHILD));

    child.identity = newer;

    assert!(!child.has_exited().unwrap());

    retire(child);
}

#[test]
fn a_dropped_child_that_other_code_reaped_is_forgotten() {
    let child = sleeping();
    let identity = child.identity;
    let pid = child.id() as libc::pid_t;

    // SAFETY: `pid` is this fixture's unreaped child.
    unsafe {
        assert_eq!(libc::kill(pid, libc::SIGKILL), 0);
        assert_eq!(libc::waitpid(pid, std::ptr::null_mut(), 0), pid);
    }

    drop(child);

    let owned = OwnedGroups::current().unwrap();

    assert!(!owned.lock().leaders.contains(&identity));
}

/// macOS refuses the signal for a moment while the last member exits.
#[test]
fn a_signal_to_a_group_that_is_ending_succeeds() {
    for _ in 0..50 {
        let mut command = Command::new("cat");

        command.stdin(Stdio::piped());

        let mut child = Leader::spawn(command).unwrap();

        drop(child.child.stdin.take());

        // The program ignores this signal, so it ends by itself.
        while child
            .signal(Recipient::Group, ProcessSignal::Urgent)
            .unwrap()
            == ProcessSignalOutcome::Signaled
            && !child.has_exited().unwrap()
        {}

        retire(child);
    }
}

#[test]
fn a_launch_that_panics_is_over() {
    let unwound = std::panic::catch_unwind(|| {
        let _launch = Launch::begin().unwrap();

        panic!("interrupt the launch");
    });

    assert!(unwound.is_err());

    assert_eq!(OwnedGroups::current().unwrap().lock().launching, 0);
}

#[test]
fn a_forked_copy_launches_while_its_parent_holds_the_groups() {
    let child = sleeping();
    let mut groups = OwnedGroups::current().unwrap().lock();

    groups.launching += 1;

    // SAFETY: the copy launches one child, stops it and ends.
    let copy = unsafe { libc::fork() };

    if copy == 0 {
        let is_separate = std::panic::catch_unwind(|| {
            retire(sleeping());

            let groups = OwnedGroups::current().unwrap().lock();

            groups.leaders.is_empty() && groups.launching == 0
        });

        // SAFETY: ends the copy without running this program's exit handlers.
        unsafe { libc::_exit(i32::from(!is_separate.unwrap_or(false))) };
    }

    groups.launching -= 1;

    drop(groups);

    let status = ended_copy(copy);

    retire(child);

    assert_eq!(status, Some(0));
}

/// The host can end after it forked its child, and before the child has asked
/// for the parent-death signal.
#[cfg(target_os = "linux")]
#[test]
fn a_child_whose_host_ended_first_never_runs() {
    use std::io::Read;

    let (mut output, stdout) = io::pipe().unwrap();
    let mut command = Command::new("echo");

    command.arg("ran").stdout(stdout).stderr(Stdio::null());

    // SAFETY: the child only makes system calls before it runs the program.
    unsafe {
        command.pre_exec(|| {
            let host = libc::getppid();

            libc::kill(host, libc::SIGKILL);

            while libc::getppid() == host {
                libc::sched_yield();
            }

            Ok(())
        });
    }

    // SAFETY: the copy only launches the child that kills it.
    let host = unsafe { libc::fork() };

    if host == 0 {
        let _ = Leader::spawn(command);

        // SAFETY: ends the copy without running this program's exit handlers.
        unsafe { libc::_exit(1) };
    }

    drop(command);

    assert_eq!(ended_copy(host), None);

    let mut written = String::new();

    output.read_to_string(&mut written).unwrap();

    assert_eq!(written, "");
}

/// The exit code of `copy`, or `None` when it hangs or a signal ends it.
fn ended_copy(copy: libc::pid_t) -> Option<i32> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut status = 0;

    // SAFETY: `copy` is this fixture's unreaped child.
    while unsafe { libc::waitpid(copy, &raw mut status, libc::WNOHANG) } == 0 {
        if Instant::now() > deadline {
            // SAFETY: as above.
            unsafe {
                libc::kill(copy, libc::SIGKILL);
                libc::waitpid(copy, &raw mut status, 0);
            }
        }

        thread::sleep(Duration::from_millis(1));
    }

    libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status))
}
