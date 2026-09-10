/// PHP diagnostic severity, in syslog priority order (0 = worst).
///
/// One mapping surprises PHP developers: **`error_log()` output arrives at
/// [`Notice`](Self::Notice)** — PHP logs it at syslog level 5 — so
/// [`ExecutionMessage::is_error`] is `false` for it. Filter with
/// [`is_warning_or_worse`](Self::is_warning_or_worse) or match levels
/// yourself when triaging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyslogLevel {
    /// Syslog 0 — unusable system.
    Emergency = 0,
    /// Syslog 1 — immediate action required.
    Alert = 1,
    /// Syslog 2 — critical condition.
    Critical = 2,
    /// Syslog 3 — PHP fatal and recoverable errors.
    Error = 3,
    /// Syslog 4 — PHP warnings.
    Warning = 4,
    /// Syslog 5 — PHP notices and `error_log()` output.
    Notice = 5,
    /// Syslog 6 — informational.
    Info = 6,
    /// Syslog 7 — debug chatter.
    Debug = 7,
}

impl SyslogLevel {
    /// Maps a raw syslog integer; out-of-range values clamp to the nearest
    /// end (`<0` → `Emergency`, `>7` → `Debug`).
    pub fn from_raw(level: i32) -> Self {
        match level {
            0 => Self::Emergency,
            1 => Self::Alert,
            2 => Self::Critical,
            3 => Self::Error,
            4 => Self::Warning,
            5 => Self::Notice,
            6 => Self::Info,
            7 => Self::Debug,
            _ if level < 0 => Self::Emergency,
            _ => Self::Debug,
        }
    }

    /// `Error` or more severe.
    pub fn is_error_or_worse(&self) -> bool {
        matches!(
            self,
            Self::Emergency | Self::Alert | Self::Critical | Self::Error
        )
    }

    /// `Warning` or more severe.
    /// `Warning` or more severe.
    pub fn is_warning_or_worse(&self) -> bool {
        self.is_error_or_worse() || matches!(self, Self::Warning)
    }

    /// The syslog short name (`"err"`, `"warning"`, ...).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Emergency => "emerg",
            Self::Alert => "alert",
            Self::Critical => "crit",
            Self::Error => "err",
            Self::Warning => "warning",
            Self::Notice => "notice",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

impl std::fmt::Display for SyslogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl From<i32> for SyslogLevel {
    fn from(level: i32) -> Self {
        Self::from_raw(level)
    }
}

impl From<SyslogLevel> for i32 {
    fn from(level: SyslogLevel) -> Self {
        level as i32
    }
}

/// One diagnostic captured during a request: errors, warnings, notices,
/// and `error_log()` output.
///
/// With the default INI (`display_errors=1`, `log_errors=1`) a PHP warning
/// shows up **twice**: once in the response body and once here.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ExecutionMessage {
    /// The diagnostic text as PHP produced it.
    pub message: String,
    /// Severity — see [`SyslogLevel`] for the `error_log()` caveat.
    pub level: SyslogLevel,
}

impl ExecutionMessage {
    /// Builds a message at `level`.
    pub fn new(level: SyslogLevel, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            level,
        }
    }

    /// Builds a message from a raw syslog integer.
    pub fn from_syslog(syslog_level: i32, message: impl Into<String>) -> Self {
        Self::new(SyslogLevel::from_raw(syslog_level), message)
    }

    /// `Error` or more severe. `false` for `error_log()` output (Notice).
    pub fn is_error(&self) -> bool {
        self.level.is_error_or_worse()
    }

    /// Exactly `Warning`.
    pub fn is_warning(&self) -> bool {
        matches!(self.level, SyslogLevel::Warning)
    }

    /// `Warning` or more severe.
    pub fn is_warning_or_worse(&self) -> bool {
        self.level
            .is_warning_or_worse()
    }
}

impl std::fmt::Display for ExecutionMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.level, self.message)
    }
}
