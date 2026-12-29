//! The process's limit of open files, which connections count against.

use crate::process::inheritance::keep_open_file_limit;

/// Each connection has a socket and, for a static file, that file. As many more
/// sockets may linger as connections may be open.
const FILES_PER_CONNECTION: usize = 3;

/// What the workers, the logs and the application's Rust routes use.
const OTHER_FILES: usize = 256;

/// Raises the limit to what `connections` need, up to what the process is
/// allowed, and returns how many of them fit.
pub(super) fn make_room_for(connections: usize) -> usize {
    let needed = connections
        .saturating_mul(FILES_PER_CONNECTION)
        .saturating_add(OTHER_FILES);
    let open_files = raise_limit(needed);

    if open_files >= needed {
        return connections;
    }

    // A quarter leaves some for the rest where `OTHER_FILES` would take all.
    let limit = (open_files.saturating_sub(OTHER_FILES) / FILES_PER_CONNECTION)
        .max(open_files / 4)
        .clamp(1, connections);

    tracing::warn!(
        target: "ripht::server",
        event = "connection.limit_lowered",
        configured = connections,
        limit,
        open_files,
        "open-file limit allows only {limit} connections (configured {connections})"
    );

    limit
}

/// Raises the limit to `needed` where the process may, and returns the limit
/// that applies.
fn raise_limit(needed: usize) -> usize {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };

    // SAFETY: `limit` is a live, writable `rlimit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return needed;
    }

    keep_open_file_limit(limit);

    let wanted = libc::rlim_t::try_from(needed)
        .unwrap_or(libc::RLIM_INFINITY)
        .min(limit.rlim_max);

    if wanted > limit.rlim_cur {
        let raised = libc::rlimit {
            rlim_cur: wanted,
            ..limit
        };

        // SAFETY: `raised` is a live `rlimit`.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const raised) } == 0 {
            limit = raised;
        }
    }

    usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX)
}
