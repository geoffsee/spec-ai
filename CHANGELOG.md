# Changelog

## [1.2.1](https://github.com/geoffsee/spec-ai/compare/v1.2.0...v1.2.1) (2026-12-12)


### Performance Improvements

* **pruning:** batch tool-output pruning into cache-friendly checkpoints ([#32](https://github.com/geoffsee/spec-ai/issues/32)) ([dc1d205](https://github.com/geoffsee/spec-ai/commit/dc1d205e65c1a80f558ee5b60069e892ddadddca))

## [1.2.0](https://github.com/geoffsee/spec-ai/compare/v1.1.1...v1.2.0) (2026-12-12)


### Features

* **telemetry:** surface and persist per-turn token usage (input, output, cached) ([#20](https://github.com/geoffsee/spec-ai/issues/20)) ([8094b3a](https://github.com/geoffsee/spec-ai/commit/8094b3a77d7ba615ac7712578a6ce0d51957813b))


### Bug Fixes

* **agent:** retry tool_use_failed, fall back when rg missing, improve file_edit hints ([#19](https://github.com/geoffsee/spec-ai/issues/19)) ([6acaae8](https://github.com/geoffsee/spec-ai/commit/6acaae8331723c0805f2947a3a5b1e88fa921b94))


### Performance Improvements

* **agent:** prune stale tool outputs and compact resumed session context ([#21](https://github.com/geoffsee/spec-ai/issues/21)) ([e6e10f5](https://github.com/geoffsee/spec-ai/commit/e6e10f51b60c3226017b4083aa2c8c92616c7190))

## [1.1.1](https://github.com/geoffsee/spec-ai/compare/v1.1.0...v1.1.1) (2026-12-12)


### Bug Fixes

* **release:** stage assets on draft release before publishing for immutable releases ([#12](https://github.com/geoffsee/spec-ai/issues/12)) ([5bc35ad](https://github.com/geoffsee/spec-ai/commit/5bc35ade1391c8a636932ef3702ac6c66157234f))

## [1.1.0](https://github.com/geoffsee/spec-ai/compare/v1.0.0...v1.1.0) (2026-12-12)


### Features

* **acp:** add Agent Client Protocol (ACP) v1 compatibility layer ([#3](https://github.com/geoffsee/spec-ai/issues/3)) ([979ce48](https://github.com/geoffsee/spec-ai/commit/979ce48ec43feb76e2c6c58f02674e171a859378))
