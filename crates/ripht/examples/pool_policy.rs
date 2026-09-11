//! Build validated PHP worker-pool policy through the advanced facade.
//!
//! Run from the workspace root:
//! `cargo run -p ripht --example pool_policy --no-default-features --features serve --locked --offline`

use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

use ripht::advanced::serve::{PoolConfig, RestartPolicy, WorkerCount, WorkerMemoryPolicy};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let workers = WorkerCount::Fixed(NonZeroU32::new(4).expect("nonzero worker count"));
    let policy = PoolConfig::builder(workers)
        .queue(NonZeroU32::new(16).expect("nonzero queue"))
        .request_timeout(Duration::from_secs(5))
        .max_requests(NonZeroU32::new(500).expect("nonzero request limit"))
        .restart(RestartPolicy::OnCrash)
        .worker_memory(WorkerMemoryPolicy::new(
            NonZeroU64::new(256 * 1024 * 1024).expect("nonzero RSS limit"),
            Duration::from_secs(1),
        )?)
        .build()?;

    println!("workers: {:?}", policy.workers());
    println!("queue: {}", policy.queue());
    println!("request timeout: {:?}", policy.request_timeout());
    println!("max requests: {}", policy.max_requests());
    println!("restart: {:?}", policy.restart());

    let invalid = PoolConfig::builder(workers)
        .request_timeout(Duration::ZERO)
        .build();
    println!("zero timeout accepted: {}", invalid.is_ok());
    if invalid.is_ok() {
        return Err("zero request timeout should be refused".into());
    }

    Ok(())
}
