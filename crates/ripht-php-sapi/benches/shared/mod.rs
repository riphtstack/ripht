#![allow(
    dead_code,
    unused_imports,
    reason = "every bench target compiles `shared` and uses a different part of it"
)]

pub mod backend;
pub mod env;
#[cfg(unix)]
pub mod fpm;
pub mod frankenphp;
pub mod pool;
pub mod protocol;
pub mod sapi;
pub mod worker;

pub use backend::{Backend, BenchSuite};
pub use env::{
    fpm_bin, frankenphp_bin, scripts_dir, should_run_fpm_sapi,
    should_run_frankenphp_sapi, should_run_ripht_sapi, workers_from_env,
};
#[cfg(unix)]
pub use fpm::FpmBackend;
pub use frankenphp::FrankenPhpBackend;
pub use pool::{Pool, PooledBackend};
pub use protocol::Method;
pub use sapi::SapiBackend;
