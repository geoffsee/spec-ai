# Changelog

## [1.5.0](https://github.com/geoffsee/spec-ai/compare/v1.4.0...v1.5.0) (2026-12-13)


### Features

* **config:** adopt experiment-proven optimal defaults for embeddings, neocortex, and safety ([#54](https://github.com/geoffsee/spec-ai/issues/54)) ([0659f36](https://github.com/geoffsee/spec-ai/commit/0659f3635f72c19a84631c859ffc9ef6d7a22408))
* **tools:** add softer file_edit recovery on near-matches and no-op identical edits ([#46](https://github.com/geoffsee/spec-ai/issues/46)) ([c94191d](https://github.com/geoffsee/spec-ai/commit/c94191dc2386ab0deecc1cc88732226ff7093ea9))


### Bug Fixes

* **acp:** report partial turn token usage on mid-flight ACP prompt errors ([#52](https://github.com/geoffsee/spec-ai/issues/52)) ([06abc83](https://github.com/geoffsee/spec-ai/commit/06abc833f675e36056d517c48939bfbeab479c67))
* **embeddings:** co-download external .onnx_data sidecar weights in ORT backend ([#51](https://github.com/geoffsee/spec-ai/issues/51)) ([ff21e70](https://github.com/geoffsee/spec-ai/commit/ff21e70edc7b2f5082db0100d31bf80f8c5c969b))
* **telemetry:** separate non-zero shell exit codes from tool execution failures ([#47](https://github.com/geoffsee/spec-ai/issues/47)) ([1bb19c1](https://github.com/geoffsee/spec-ai/commit/1bb19c1d1ffc82e508f1848138341c5b933f1cee))

## [1.4.0](https://github.com/geoffsee/spec-ai/compare/v1.3.0...v1.4.0) (2026-12-12)


### Features

* **embeddings:** pluggable [embeddings] abstraction with Model2Vec and ORT backends ([#41](https://github.com/geoffsee/spec-ai/issues/41)) ([fee288d](https://github.com/geoffsee/spec-ai/commit/fee288defcfb595d31a0e659cb5ddc5b8eaa268d))


### Bug Fixes

* **graph:** resolve DuckDB foreign-key constraint error when updating goal status ([#40](https://github.com/geoffsee/spec-ai/issues/40)) ([d5b08bf](https://github.com/geoffsee/spec-ai/commit/d5b08bfc0de045ba9630db92aaf5b5720a4d5e2a))
* **neocortex:** calibrate novelty with projected familiarity trace ([#39](https://github.com/geoffsee/spec-ai/issues/39)) ([2a902da](https://github.com/geoffsee/spec-ai/commit/2a902dafb301255d958eb82e824326e7efa13c61))


### Performance Improvements

* **neocortex:** zstd-compress cortex observer snapshots with atomic writes ([#38](https://github.com/geoffsee/spec-ai/issues/38)) ([52b9ebd](https://github.com/geoffsee/spec-ai/commit/52b9ebd99c7b8d14558b36ca214e4b381b691de8))

## [1.3.0](https://github.com/geoffsee/spec-ai/compare/v1.2.0...v1.3.0) (2026-12-12)


### Features

* **safety:** support uncached-token and cache-discounted budgets ([#29](https://github.com/geoffsee/spec-ai/issues/29)) ([8b621e1](https://github.com/geoffsee/spec-ai/commit/8b621e19e0be4a9160142f32c804870c5b6b4e99))


### Performance Improvements

* **anthropic:** attach explicit cache_control ephemeral breakpoints ([#30](https://github.com/geoffsee/spec-ai/issues/30)) ([81f047b](https://github.com/geoffsee/spec-ai/commit/81f047ba7606f3704afc3782e36ee2cdb3642e67))
* **pruning:** batch tool-output pruning into cache-friendly checkpoints ([#32](https://github.com/geoffsee/spec-ai/issues/32)) ([dc1d205](https://github.com/geoffsee/spec-ai/commit/dc1d205e65c1a80f558ee5b60069e892ddadddca))
* **pruning:** prune stale and superseded file_write and file_edit arguments ([#28](https://github.com/geoffsee/spec-ai/issues/28)) ([c79e56e](https://github.com/geoffsee/spec-ai/commit/c79e56e342ee7474aee95392d808ae902e292b16))
* **tools:** detect redundant consecutive file_read calls on unchanged files ([#31](https://github.com/geoffsee/spec-ai/issues/31)) ([ff78815](https://github.com/geoffsee/spec-ai/commit/ff788155702366a4f9fd6cb20b6d00e23707ab1e))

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
