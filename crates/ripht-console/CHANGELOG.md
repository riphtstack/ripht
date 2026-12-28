# Changelog

## [Unreleased]

### Removed

- The `live`, `help`, `json`, `schema` and `surface` modules and the `Project`
  trait. `human::render` draws `Element`s as text for a `Viewport`, and a
  `session` draws them on a live terminal.
- `report::{Report, Detail, Mode}`. `report::Stream` stays.
- `terminal::{attended, is_terminal, size_of}`. `std::io::IsTerminal` tells
  whether a stream is a terminal, and `terminal::width_of` measures its width.
- `Element::tone`.
- `facts::color_from`. `Facts::resolve` decides about color.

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
