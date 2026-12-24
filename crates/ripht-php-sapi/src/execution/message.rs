/// PHP diagnostic severity, in syslog priority order (0 = worst).
///
/// One mapping surprises PHP developers: **`error_log()` output arrives at
/// [`Notice`](Self::Notice)** — PHP logs it at syslog level 5, which is 6 on
/// Windows (see [`ExecutionMessage::from_syslog`]) — so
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

    /// Builds a message from the level PHP passes the SAPI's `log_message` on
    /// this platform: syslog's numbers, or on Windows those of PHP's
    /// `win32/syslog.h`, where `LOG_ERR` is 4, `LOG_WARNING` 5, `LOG_NOTICE`,
    /// `LOG_INFO` and `LOG_DEBUG` 6, and `LOG_EMERG`, `LOG_ALERT` and
    /// `LOG_CRIT` 1.
    pub fn from_syslog(syslog_level: i32, message: impl Into<String>) -> Self {
        Self::new(php_log_level(syslog_level), message)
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

/// The level PHP's `log_message` value names on this platform.
#[cfg(windows)]
fn php_log_level(raw: i32) -> SyslogLevel {
    match raw {
        ..=1 => SyslogLevel::Alert,
        2..=4 => SyslogLevel::Error,
        5 => SyslogLevel::Warning,
        _ => SyslogLevel::Notice,
    }
}

/// The level PHP's `log_message` value names on this platform.
#[cfg(not(windows))]
fn php_log_level(raw: i32) -> SyslogLevel {
    SyslogLevel::from_raw(raw)
}

#[cfg(test)]
mod tests {
    use super::{ExecutionMessage, SyslogLevel};

    fn level(raw: i32) -> SyslogLevel {
        ExecutionMessage::from_syslog(raw, "").level
    }

    #[cfg(windows)]
    #[test]
    fn php_log_levels_follow_win32_syslog_h() {
        assert_eq!(level(1), SyslogLevel::Alert);
        assert_eq!(level(4), SyslogLevel::Error);
        assert_eq!(level(5), SyslogLevel::Warning);
        assert_eq!(level(6), SyslogLevel::Notice);
    }

    #[cfg(not(windows))]
    #[test]
    fn php_log_levels_follow_syslog_h() {
        assert_eq!(level(0), SyslogLevel::Emergency);
        assert_eq!(level(3), SyslogLevel::Error);
        assert_eq!(level(4), SyslogLevel::Warning);
        assert_eq!(level(5), SyslogLevel::Notice);
        assert_eq!(level(7), SyslogLevel::Debug);
    }
}
