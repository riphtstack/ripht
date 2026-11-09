use std::os::fd::AsRawFd;

use super::*;

fn generation() -> NonZeroU64 {
    NonZeroU64::new(7).unwrap()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn next(receiver: &FailureReceiver) -> FailureNotice {
    tokio::time::timeout(std::time::Duration::from_secs(1), receiver.receive())
        .await
        .expect("bounded receive")
        .expect("receive datagram")
}

#[test]
fn credentials_remain_private_and_socket_descriptors_do_not_survive_exec() {
    let listener = FailureListener::bind(generation()).unwrap();
    let sender = FailureSender::connect(listener.credentials()).unwrap();

    assert_eq!(
        listener
            .directory
            .path()
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    assert!(!format!("{:?}", listener.credentials()).contains(&listener.credentials().token_hex()));

    for fd in [listener.socket.as_raw_fd(), sender.socket.as_raw_fd()] {
        // SAFETY: both owned sockets keep these descriptors alive for fcntl.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };

        assert!(flags >= 0);

        assert_ne!(flags & libc::FD_CLOEXEC, 0);
    }
}

#[test]
fn authenticated_codes_and_saturated_reports_enable_shutdown() {
    let listener = FailureListener::bind(generation()).unwrap();
    let sender = FailureSender::connect(listener.credentials()).unwrap();
    let mut pending = false;

    for _ in 0..65_536 {
        match sender.report(3) {
            Ok(FailureDelivery::Delivered) => {}
            Ok(FailureDelivery::AlreadyPending) => {
                pending = true;

                break;
            }
            Err(error) if error.raw_os_error() == Some(libc::ENOBUFS) => {
                // macOS can refuse allocation rather than returning EAGAIN.
                // The error stays explicit; the earlier queued report, not
                // this rejected send, is the shutdown-enabling observation.
                pending = true;

                break;
            }
            Err(error) => panic!("fill failure queue: {error}"),
        }
    }

    assert!(pending, "fixed-size queue must reach its bounded capacity");

    runtime().block_on(async {
        let receiver = listener.into_async().unwrap();

        assert_eq!(next(&receiver).await, FailureNotice::Reported(3));
    });
}

#[test]
fn saturated_unauthenticated_packets_are_integrity_failures_not_silent_drops() {
    let listener = FailureListener::bind(generation()).unwrap();
    let invalid = UnixDatagram::unbound().unwrap();

    invalid.set_nonblocking(true).unwrap();
    invalid.connect(listener.credentials().path()).unwrap();

    let sender = FailureSender::connect(listener.credentials()).unwrap();
    let mut full = false;

    for _ in 0..65_536 {
        match invalid.send(b"invalid") {
            Ok(_) => {}
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.raw_os_error() == Some(libc::ENOBUFS) =>
            {
                full = true;

                break;
            }
            Err(error) => panic!("fill private queue: {error}"),
        }
    }

    assert!(full);

    match sender.report(1) {
        Ok(FailureDelivery::AlreadyPending) => {}
        // Linux stops the flooding socket at its own send buffer, so the
        // receiver's queue can still take another sender's report.
        #[cfg(target_os = "linux")]
        Ok(FailureDelivery::Delivered) => {}
        #[cfg(not(target_os = "linux"))]
        Ok(FailureDelivery::Delivered) => panic!("full queue unexpectedly accepted another report"),
        Err(error) => assert_eq!(error.raw_os_error(), Some(libc::ENOBUFS)),
    }

    runtime().block_on(async {
        let receiver = listener.into_async().unwrap();

        assert_eq!(next(&receiver).await, FailureNotice::IntegrityFailure);
    });
}

#[test]
fn stale_generations_tokens_and_oversized_packets_cannot_claim_a_reason() {
    runtime().block_on(async {
        for corruption in 0..4 {
            let listener = FailureListener::bind(generation()).unwrap();
            let raw = UnixDatagram::unbound().unwrap();

            raw.connect(listener.credentials().path()).unwrap();

            let mut packet = listener.credentials().packet().to_vec();

            packet[48] = 1;

            match corruption {
                0 => packet[15] ^= 1,
                1 => packet[16] ^= 1,
                2 => packet.push(0),
                3 => packet[48] = 0,
                _ => unreachable!(),
            }

            raw.send(&packet).unwrap();

            let receiver = listener.into_async().unwrap();

            assert_eq!(next(&receiver).await, FailureNotice::IntegrityFailure);
        }
    });
}

#[test]
fn closed_peer_is_a_delivery_error_not_coalescing_or_eof() {
    let listener = FailureListener::bind(generation()).unwrap();
    let sender = FailureSender::connect(listener.credentials()).unwrap();

    drop(listener);

    assert!(sender.report(1).is_err());
}

#[test]
fn startup_credentials_round_trip_without_loss_or_relaxing_validation() {
    let listener = FailureListener::bind(generation()).unwrap();
    let credentials = listener.credentials();
    let restored = FailureCredentials::from_transport(
        credentials.path().to_owned(),
        credentials.generation(),
        &credentials.token_hex(),
    )
    .unwrap();

    assert_eq!(restored.packet(), credentials.packet());

    assert!(
        FailureCredentials::from_transport(
            PathBuf::from("relative"),
            generation(),
            &credentials.token_hex()
        )
        .is_err()
    );

    assert!(
        FailureCredentials::from_transport(
            credentials.path().to_owned(),
            generation(),
            &"g".repeat(64)
        )
        .is_err()
    );
}

#[test]
fn sender_supports_carrier_threads_without_mutating_shared_state() {
    let listener = FailureListener::bind(generation()).unwrap();
    let sender = std::sync::Arc::new(FailureSender::connect(listener.credentials()).unwrap());
    let thread_sender = sender.clone();

    std::thread::spawn(move || thread_sender.report(2))
        .join()
        .unwrap()
        .unwrap();

    runtime().block_on(async {
        let receiver = listener.into_async().unwrap();

        assert_eq!(next(&receiver).await, FailureNotice::Reported(2));
    });
}

#[test]
fn final_receive_observes_queued_packet_without_reactor_poll() {
    let listener = FailureListener::bind(generation()).unwrap();
    let sender = FailureSender::connect(listener.credentials()).unwrap();

    runtime().block_on(async {
        let receiver = listener.into_async().unwrap();

        assert_eq!(receiver.try_receive().unwrap(), None);

        sender.report(2).unwrap();

        assert_eq!(
            receiver.try_receive().unwrap(),
            Some(FailureNotice::Reported(2))
        );

        assert_eq!(receiver.try_receive().unwrap(), None);
    });
}
