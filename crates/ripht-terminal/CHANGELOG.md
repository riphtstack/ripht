# Changelog

## [Unreleased]

### Changed

- **Breaking:** Renamed `measure_color` to `resolve_color`.
- **Breaking:** Renamed `RawMode::restore` to `RawMode::suspend` and
  `RawMode::reenter` to `RawMode::resume`.
- **Breaking:** Moved `DRAIN_BOUND` to `TerminalOutput::DRAIN_TIMEOUT` (Unix).
- **Breaking:** Renamed `ReceiveError::Timeout` to `ReceiveError::TimedOut`.
- **Breaking:** `TerminalInputError::source` and `TerminalControlError::source`
  do not repeat the I/O error that the text already holds.
- `TerminalInputError::InvalidState` formats its state in plain words instead
  of `Debug` output.
- On macOS, `TerminalInput::open` reads the controlling terminal even when
  standard input is redirected or closed, matching Linux.

### Fixed

- `TerminalInput::wait` returns waiting input or a pending wake even when its
  deadline has already passed.
- Concurrent keys, wakes, and terminal resizes are delivered without loss, and
  long pastes arrive whole on Linux.
- `TerminalInputWaker::wake` coalesces repeated calls while a wake is already
  pending instead of failing once the internal pipe fills.
- `resolve_color` recognizes `TERM` containing `direct` (such as
  `xterm-direct`) as `TrueColor`, matches `TERM` case-insensitively (any `256`
  yields `Ansi256`), and returns `Ansi16` on Windows when `TERM` is unset.

### Removed

- **Breaking:** `TerminalInput::restore`. Use `TerminalInput::suspend`, which
  does the same.

## [0.4.0-beta.13] - 2026-12-28

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.12] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.11] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.10] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.9] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.8] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.6] - 2026-12-21

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.5] - 2026-12-20

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.4] - 2026-12-18

### Changed
- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.3] - 2026-12-13

### Added
- First release: backend-neutral terminal capabilities and restoration.
