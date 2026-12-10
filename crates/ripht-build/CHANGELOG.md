# Changelog

## [0.4.0-beta.1] - Unreleased

### Added
- First release: reproducible static PHP runtime construction and the `ripht-prefix` tool.
- `code()` returns the stable snake_case code `ripht` emits:
  `RuntimePublicationStoreError`, `RuntimeStoreError`, `RuntimeAssemblyError`
  and `RuntimeBuildError` as `error.code`; `RuntimeGenerationState` as a
  generation's `state`, with `is_ready()` and `reason()`; `RuntimeGcKeepReason`
  as a kept generation's `reason`, with `reason()` for an unsafe entry's detail;
  `RuntimeGcLeftoverOutcome` and `RuntimePublicationDisposition` as `outcome`
  and `disposition`.
- `RuntimeGenerationState`, `StaticPhpCliCommandFailure`,
  `StaticPhpCliPlatformCommandFailure`, `ProviderCommandOutcome`,
  `UnsupportedKind`, `UnarchivableReason`, `PathRefusal` and `TreeLimit` are
  `#[non_exhaustive]`.
