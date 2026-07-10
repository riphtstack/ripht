use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ControlSnapshot {
    pub draining: bool,
    pub generation: u64,
    pub reason: Option<String>,
    pub soft_deadline: Option<Duration>,
    pub hard_deadline: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlRequest {
    pub generation: u64,
    pub reason: Option<String>,
    pub soft_deadline: Option<Duration>,
    pub hard_deadline: Option<Duration>,
}

pub trait HostControl: Send + Sync + 'static {
    fn snapshot(&self) -> ControlSnapshot;

    fn request_shutdown(&self, request: ControlRequest);
}
