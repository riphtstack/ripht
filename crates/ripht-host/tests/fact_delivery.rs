use std::num::{NonZeroU64, NonZeroUsize};

use ripht_host::{
    FactChannelError, FactPublishOutcome, FactReceiveError, HostFact, MAX_FACT_CAPACITY,
    fact_channel,
};

fn completion(id: u64) -> HostFact {
    serde_json::from_value(serde_json::json!({
        "kind": "request_completed",
        "fact": {
            "request_id": id,
            "method": "GET",
            "path": format!("/{id}"),
            "route": "static",
            "status_code": 200,
            "duration_ns": id,
            "response_bytes": id,
            "client_closed": false,
            "outcome": "completed",
            "php": null,
        },
    }))
    .expect("request completion fact")
}

fn completion_id(fact: HostFact) -> u64 {
    match fact {
        HostFact::RequestCompleted(completion) => completion.request_id.get(),
        fact => panic!("unexpected fact: {fact:?}"),
    }
}

#[test]
fn saturation_reports_exact_loss_and_retains_newest_facts() {
    let (publisher, mut subscriber) =
        fact_channel(NonZeroUsize::new(2).expect("nonzero capacity")).expect("supported capacity");

    assert!(matches!(
        publisher.publish(completion(1)),
        FactPublishOutcome::Delivered { receivers } if receivers == NonZeroUsize::MIN
    ));
    let _outcome = publisher.publish(completion(2));
    let _outcome = publisher.publish(completion(3));

    assert_eq!(
        subscriber.try_receive(),
        Err(FactReceiveError::Lagged {
            dropped: NonZeroU64::MIN,
        })
    );
    assert_eq!(
        completion_id(subscriber.try_receive().expect("second fact")),
        2
    );
    assert_eq!(
        completion_id(subscriber.try_receive().expect("third fact")),
        3
    );
    assert_eq!(subscriber.try_receive(), Err(FactReceiveError::Empty));
}

#[test]
fn delivery_never_coalesces_equal_facts() {
    let (publisher, mut subscriber) =
        fact_channel(NonZeroUsize::new(2).expect("nonzero capacity")).expect("supported capacity");

    let _outcome = publisher.publish(completion(1));
    let _outcome = publisher.publish(completion(1));

    assert_eq!(
        completion_id(subscriber.try_receive().expect("first fact")),
        1
    );
    assert_eq!(
        completion_id(subscriber.try_receive().expect("second fact")),
        1
    );
}

#[test]
fn subscribers_are_independent_and_forward_only() {
    let (publisher, mut first) =
        fact_channel(NonZeroUsize::new(2).expect("nonzero capacity")).expect("supported capacity");
    let _outcome = publisher.publish(completion(1));
    let mut second = publisher.subscribe();
    let _outcome = publisher.publish(completion(2));

    assert_eq!(completion_id(first.try_receive().expect("first fact")), 1);
    assert_eq!(completion_id(first.try_receive().expect("second fact")), 2);
    assert_eq!(
        completion_id(second.try_receive().expect("forward fact")),
        2
    );
    assert_eq!(second.try_receive(), Err(FactReceiveError::Empty));
}

#[test]
fn publishers_report_absent_subscribers_and_close_after_drain() {
    let (publisher, subscriber) =
        fact_channel(NonZeroUsize::new(2).expect("nonzero capacity")).expect("supported capacity");
    drop(subscriber);
    assert_eq!(
        publisher.publish(completion(1)),
        FactPublishOutcome::NoSubscribers
    );

    let mut subscriber = publisher.subscribe();
    let _outcome = publisher.publish(completion(2));
    drop(publisher);

    assert_eq!(
        completion_id(subscriber.try_receive().expect("retained fact")),
        2
    );
    assert_eq!(subscriber.try_receive(), Err(FactReceiveError::Closed));
}

#[test]
fn a_panicking_subscriber_cannot_affect_the_publisher() {
    let (publisher, subscriber) =
        fact_channel(NonZeroUsize::new(2).expect("nonzero capacity")).expect("supported capacity");
    let panic = std::panic::catch_unwind(move || {
        drop(subscriber);
        panic!("subscriber failed");
    });

    assert!(panic.is_err());
    assert_eq!(
        publisher.publish(completion(1)),
        FactPublishOutcome::NoSubscribers
    );
}

#[test]
fn unsupported_capacities_return_typed_errors_without_panicking() {
    let rounded = NonZeroUsize::new(3).expect("nonzero capacity");
    assert_eq!(
        fact_channel(rounded).expect_err("rounded capacity is refused"),
        FactChannelError::CapacityNotPowerOfTwo { requested: rounded }
    );

    let too_large = NonZeroUsize::new(MAX_FACT_CAPACITY.saturating_mul(2))
        .expect("platform supports a larger usize");
    assert!(matches!(
        fact_channel(too_large),
        Err(FactChannelError::CapacityTooLarge { requested, maximum })
            if requested == too_large && maximum.get() == MAX_FACT_CAPACITY
    ));
}
