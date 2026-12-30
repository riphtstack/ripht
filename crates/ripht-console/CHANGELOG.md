# Changelog

## [0.4.0-beta.15] - 2026-12-30

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.14] - 2026-12-29

### Breaking changes

- `Element::input(label, value, cursor)` has no `mask`. For a password, call
  `Element::password(label, value, cursor)`.

#### Renamed or replaced

| Old | New |
| --- | --- |
| module `facts` | module `profile` |
| `facts::Facts` | `profile::TerminalProfile` |
| `facts::color_from` | `profile::TerminalProfile::resolve` |
| `Viewport::from_facts` | `Viewport::from_profile` |
| `session::console_session` | `session::serve` |
| `session::session` | `session::serve_with` |
| `session::SessionTerminal` | `session::Terminal` |
| `session::SessionWaker` | `session::Waker` |
| `session::SessionSocket` | `session::Socket` |
| `element::facts` | `Element::facts` |
| `element::listing` | `Element::listing` |
| `Element::hinting` | `Element::with_hint` for an `Element::Message`, `Element::with_detail` for an `Element::Status` or a status `Element::Rule` |
| `terminal::size_of` | `terminal::width_of` |

#### Removed

- The `live`, `help`, `json`, `schema` and `surface` modules and the `Project`
  trait. `human::render` draws `Element`s as text for a `Viewport`, and a
  `session` draws them on a live terminal.
- `report::{Report, Detail, Mode}`. `report::Stream` stays.
- `terminal::{attended, is_terminal}`. `std::io::IsTerminal` tells whether a
  stream is a terminal.
- `Element::tone` and `facts::ENV_NAMES`.

### Added

- `session::Refusal` implements `std::error::Error`.

### Fixed

- The range of a `NumberField` is ASCII (`1-9`, `>=1`, `<=9`) on ASCII
  terminals.
- Progress bars keep their percentage visible when the message is long.
- Wrapped message lines align with the first line.
- Prompt statuses and messages start with the brand's prompt mark.
- Console sessions on Windows use 16 colors when `TERM` is unset.
- Deeply nested layouts no longer take twice as long to render with each level.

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
- First release: themed terminal rendering, content model, and prompts.
