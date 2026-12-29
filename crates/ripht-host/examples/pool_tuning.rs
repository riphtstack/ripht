//! Worker-pool policy: what `PoolConfig::builder` controls and how
//! validation refuses bad combinations.
//!
//! Every default is documented on `PoolConfigBuilder`; this prints the
//! resulting policy for a few realistic profiles and shows a validation
//! failure surfacing as `PoolConfigError`.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht-host --example pool_tuning`

use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

use ripht_host::{PoolConfig, RestartPolicy, WorkerCount, WorkerMemoryPolicy};

fn describe(label: &str, config: &PoolConfig) {
    println!(
        "{label:<22} workers={:?} queue={} max_requests={} request_timeout={:?} restart={:?} memory={}",
        config.workers(),
        config.queue(),
        config.max_requests(),
        config.request_timeout(),
        config.restart(),
        config
            .worker_memory()
            .map(|policy| format!(
                "{} bytes/{:?}",
                policy.rss_limit_bytes(),
                policy.sample_interval()
            ))
            .unwrap_or_else(|| "disabled".to_string()),
    );
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The defaults: one required decision (worker count), sane policy free.
    let defaults =
        PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::new(4).expect("workers"))).build()?;
    describe("defaults", &defaults);

    // A latency-sensitive API profile: short timeouts, shallow queue.
    let api = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::new(8).expect("workers")))
        .queue(NonZeroU32::new(16).expect("queue"))
        .request_timeout(Duration::from_secs(5))
        .shutdown_grace(Duration::from_secs(2))
        .restart(RestartPolicy::OnCrash)
        .build()?;
    describe("latency-sensitive", &api);

    // A batch profile: long requests, worker recycling after idle periods.
    let batch = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::new(2).expect("workers")))
        .request_timeout(Duration::from_secs(300))
        .idle_timeout(Duration::from_secs(60))
        .max_requests(NonZeroU32::new(50).expect("max requests"))
        .build()?;
    describe("batch", &batch);

    let bounded_memory =
        PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::new(4).expect("workers")))
            .worker_memory(
                WorkerMemoryPolicy::new(
                    NonZeroU64::new(256 * 1024 * 1024).expect("RSS limit"),
                    Duration::from_secs(1),
                )
                .expect("memory policy"),
            )
            .build()?;
    describe("bounded-memory", &bounded_memory);

    // Validation refuses nonsense instead of running with it.
    let refused = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::new(2).expect("workers")))
        .request_timeout(Duration::ZERO)
        .build();
    println!("zero timeout        -> {refused:?}");
    assert!(refused.is_err());

    println!("pool tuning ok");

    Ok(())
}
