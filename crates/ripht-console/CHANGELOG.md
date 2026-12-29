# Changelog

## [Unreleased]

### Changed

- **Breaking:** Renamed `mod facts` to `mod profile`, `Facts` to
  `TerminalProfile`, and `Viewport::from_facts` to `Viewport::from_profile`.
- **Breaking:** Renamed `session::console_session` to `session::serve`,
  `session::session` to `session::serve_with`, `SessionTerminal` to `Terminal`,
  `SessionWaker` to `Waker`, and `SessionSocket` to `Socket`.
- Implemented `std::error::Error` for `session::Refusal`.
- **Breaking:** Moved `element::facts` and `element::listing` onto
  `Element::facts` and `Element::listing`.
- **Breaking:** Split `Element::hinting` into `Element::with_hint` (for
  `Element::Message`) and `Element::with_detail` (for `Element::Status` and
  status `Element::Rule`).
- **Breaking:** Split `Element::input(label, value, cursor, mask)` into
  `Element::input(label, value, cursor)` and
  `Element::password(label, value, cursor)`.

### Fixed

- `NumberField` bounds render in ASCII (`1-9`, `>=1`, `<=9`) on ASCII
  terminals.
- Progress bars keep their percentage visible when the message is long.
- Wrapped message lines align with the first line.
- Prompt statuses and messages start with the brand prompt mark.
- Console sessions on Windows enable 16-color output when `TERM` is unset.
- Deeply nested layouts render in linear work per depth level instead of
  doubling at each level.

### Removed

- **Breaking:** The `live`, `help`, `json`, `schema` and `surface` modules and
  the `Project` trait. `human::render` draws `Element`s as text for a
  `Viewport`, and a `session` draws them on a live terminal.
- **Breaking:** `report::{Report, Detail, Mode}`. `report::Stream` stays.
- **Breaking:** `terminal::{attended, is_terminal, size_of}`.
  `std::io::IsTerminal` tells whether a stream is a terminal, and
  `terminal::width_of` measures its width.
- **Breaking:** `Element::tone`.
- **Breaking:** `facts::color_from` and `facts::ENV_NAMES`.
  `TerminalProfile::resolve` decides about color.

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
