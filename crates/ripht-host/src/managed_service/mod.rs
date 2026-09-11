//! Wake-driven lifecycle ownership for one generic child service.
//!
//! A managed service has one actor, one exact owned process tree, and no
//! process-global state. The actor blocks on typed commands, `SIGCHLD`, or its
//! nearest real deadline; stable idle has no recurring timer.

mod actor;
mod failure_guard;
mod state;
mod types;

pub use actor::{ManagedService, ManagedServiceController, ManagedServiceWait};
pub use failure_guard::{
    ManagedServiceCleanup, ManagedServiceCleanupError, ManagedServiceFailureGuard,
};
pub use types::{
    ManagedServiceCleanupCompletion, ManagedServiceCompletion, ManagedServiceConfig,
    ManagedServiceControlError, ManagedServiceDrain, ManagedServiceExit, ManagedServiceHealth,
    ManagedServiceLaunchError, ManagedServiceOutcome, ManagedServicePhase, ManagedServiceReadiness,
    ManagedServiceRefusal, ManagedServiceStatus, ManagedServiceStop, ManagedServiceWaitError,
};
