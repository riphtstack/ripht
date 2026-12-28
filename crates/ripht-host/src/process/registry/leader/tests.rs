use std::process::Stdio;

use super::super::cleanup;
use super::*;

fn retire(mut child: Leader) {
    child
        .retire(cleanup::deadline(), cleanup::retire_group)
        .unwrap();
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
