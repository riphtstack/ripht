# Changelog

## [0.4.0-beta.15] - 2026-12-29

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.14] - 2026-12-29

### Breaking changes

- `TerminalInputError::source` and `TerminalControlError::source` do not repeat
  the I/O error that the text already holds.

#### Renamed or replaced

| Old | New |
| --- | --- |
| `measure_color` | `resolve_color` |
| `RawMode::restore` | `RawMode::suspend` |
| `RawMode::reenter` | `RawMode::resume` |
| `TerminalInput::restore` | `TerminalInput::suspend` |
| `DRAIN_BOUND` | `TerminalOutput::DRAIN_TIMEOUT` (macOS and Linux) |
| `ReceiveError::Timeout` | `ReceiveError::TimedOut` |

### Changed

- On macOS, `TerminalInput::open` reads the controlling terminal even when
  standard input is redirected or closed, as on Linux.
- `resolve_color` returns `Ansi16` on Windows when `TERM` is unset.
- `TerminalInputError::InvalidState` names its state in plain words.

### Fixed

- `TerminalInput::wait` returns waiting input or a pending wake even when its
  deadline has already passed.
- Keys, wakes and terminal resizes that come at the same time all arrive, and
  long pastes arrive whole on Linux.
- `TerminalInputWaker::wake` can be called any number of times before the wake
  is read. It failed once its pipe was full.
- `resolve_color` returns `TrueColor` when `TERM` contains `direct`, such as
  `xterm-direct`, and `Ansi256` when it contains `256`, both in any letter case.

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
