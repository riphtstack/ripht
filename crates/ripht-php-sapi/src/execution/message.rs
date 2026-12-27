/// Severity of a PHP diagnostic message, ordered by syslog priority (`0` = most
/// severe).
///
/// Note that PHP's `error_log()` writes at [`SyslogLevel::Notice`] (syslog
/// level 5 on Unix, 6 on Windows — see [`ExecutionMessage::from_syslog`]), so
/// [`ExecutionMessage::is_error`] returns `false` for `error_log()` calls.
/// Check [`ExecutionMessage::is_warning_or_worse`] or inspect `level` directly
/// when triaging diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyslogLevel {
    /// Syslog `0` — system unusable.
    Emergency = 0,
    /// Syslog `1` — immediate action required.
    Alert = 1,
    /// Syslog `2` — critical condition.
    Critical = 2,
    /// Syslog `3` — PHP fatal errors, uncaught exceptions, and recoverable errors.
    Error = 3,
    /// Syslog `4` — PHP warnings.
    Warning = 4,
    /// Syslog `5` — PHP notices, deprecations, and `error_log()` output.
    Notice = 5,
    /// Syslog `6` — informational message.
    Info = 6,
    /// Syslog `7` — debug message.
    Debug = 7,
}

impl SyslogLevel {
    /// Converts a raw syslog priority integer to [`SyslogLevel`], clamping
    /// values below `0` to [`Emergency`](Self::Emergency) and above `7` to
    /// [`Debug`](Self::Debug).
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

    /// Returns `true` for [`Error`](Self::Error), [`Critical`](Self::Critical),
    /// [`Alert`](Self::Alert), or [`Emergency`](Self::Emergency).
    pub fn is_error_or_worse(&self) -> bool {
        matches!(
            self,
            Self::Emergency | Self::Alert | Self::Critical | Self::Error
        )
    }

    /// Returns `true` for [`Warning`](Self::Warning) or any more severe level.
    pub fn is_warning_or_worse(&self) -> bool {
        self.is_error_or_worse() || matches!(self, Self::Warning)
    }

    /// Returns the short syslog severity name (`"emerg"`, `"err"`,
    /// `"warning"`, `"notice"`, and so on).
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

/// A single diagnostic emitted by PHP during a request (fatal errors,
/// warnings, notices, deprecations, and `error_log()` calls).
///
/// With the default startup INI (`display_errors=1`, `log_errors=1`), a PHP
/// warning appears both in the response body and in
/// [`ExecutionResult::messages`](crate::ExecutionResult::messages).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ExecutionMessage {
    /// Diagnostic text formatted by PHP.
    pub message: String,
    /// Severity level; note that `error_log()` output arrives as
    /// [`SyslogLevel::Notice`].
    pub level: SyslogLevel,
}

impl ExecutionMessage {
    /// Creates a diagnostic message with the given severity `level`.
    pub fn new(level: SyslogLevel, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            level,
        }
    }

    /// Creates a message from the raw integer PHP passes to the SAPI
    /// `log_message` callback on this platform.
    ///
    /// On Unix this is a standard syslog priority; on Windows it maps PHP's
    /// `win32/syslog.h` constants (`LOG_ERR` = 4, `LOG_WARNING` = 5,
    /// `LOG_NOTICE`/`LOG_INFO`/`LOG_DEBUG` = 6, `LOG_EMERG`/`LOG_ALERT`/`LOG_CRIT` = 1).
    pub fn from_syslog(syslog_level: i32, message: impl Into<String>) -> Self {
        Self::new(php_log_level(syslog_level), message)
    }

    /// Returns `true` when [`level`](Self::level) is [`SyslogLevel::Error`] or
    /// worse. Returns `false` for `error_log()` output (which arrives as
    /// [`SyslogLevel::Notice`]).
    pub fn is_error(&self) -> bool {
        self.level.is_error_or_worse()
    }

    /// Returns `true` when [`level`](Self::level) is [`SyslogLevel::Warning`].
    pub fn is_warning(&self) -> bool {
        matches!(self.level, SyslogLevel::Warning)
    }

    /// Returns `true` when [`level`](Self::level) is [`SyslogLevel::Warning`]
    /// or worse. Useful in tests to catch PHP warnings alongside fatal errors.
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
