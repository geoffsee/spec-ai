# Changelog

## [1.9.1](https://github.com/geoffsee/spec-ai/compare/v1.9.0...v1.9.1) (2026-12-24)


### Bug Fixes

* **config,embeddings:** allow coding tools in default templates and circuit-break unsupported embeddings ([#138](https://github.com/geoffsee/spec-ai/issues/138)) ([a93374c](https://github.com/geoffsee/spec-ai/commit/a93374c80a402e4c9d752cbaa4e9eef65a2c326a))
* **tools:** treat empty rg/grep path as workspace root and slim rg/file_edit schemas ([#136](https://github.com/geoffsee/spec-ai/issues/136)) ([8324fe9](https://github.com/geoffsee/spec-ai/commit/8324fe91d38a78c875520527ecbf0d597c1686ae))


### Performance Improvements

* **agent:** encourage parallel read-only tool batching and reduce blind shell probing ([#139](https://github.com/geoffsee/spec-ai/issues/139)) ([3a91fe9](https://github.com/geoffsee/spec-ai/commit/3a91fe94d26db5380385a71eec8d39305000f1f9))
* **tools:** omit inactive/unbound builtin tool schemas ([#137](https://github.com/geoffsee/spec-ai/issues/137)) ([c48829f](https://github.com/geoffsee/spec-ai/commit/c48829f0913fe738fed5bcdcfb75b6bac79e393a))

## [1.9.0](https://github.com/geoffsee/spec-ai/compare/v1.8.4...v1.9.0) (2026-12-23)


### Features

* **core:** classify and instrument acyclic and cyclic agent dataflow paths ([#122](https://github.com/geoffsee/spec-ai/issues/122)) ([adc8822](https://github.com/geoffsee/spec-ai/commit/adc882205971f2f8edff2c392de4edd5c001766f))
* **monitor:** add themed real-time dataflow, state, and settling views ([#120](https://github.com/geoffsee/spec-ai/issues/120)) ([#123](https://github.com/geoffsee/spec-ai/issues/123)) ([ccf9304](https://github.com/geoffsee/spec-ai/commit/ccf93044e6d47bff99ab2361fbd49ab7ff53e0b3))
* **otel:** proc-macro dataflow translation layer and trace replay ([#121](https://github.com/geoffsee/spec-ai/issues/121)) ([eb411ea](https://github.com/geoffsee/spec-ai/commit/eb411ea0b18011e14a6b0bee46e05b8df63bdc7f))

## [1.8.4](https://github.com/geoffsee/spec-ai/compare/v1.8.3...v1.8.4) (2026-12-22)


### Features

* **tui:** support trackpad and mouse-wheel scrolling in the chat pane ([#116](https://github.com/geoffsee/spec-ai/issues/116)) ([d500999](https://github.com/geoffsee/spec-ai/commit/d500999f071afb783d34f01a02ed653f27cfdfb6))

## [1.8.3](https://github.com/geoffsee/spec-ai/compare/v1.8.2...v1.8.3) (2026-12-21)


### Bug Fixes

* **tui:** discover /model completions asynchronously from configured provider and base_url ([#113](https://github.com/geoffsee/spec-ai/issues/113)) ([728a90e](https://github.com/geoffsee/spec-ai/commit/728a90ed8d865825cf89da85a1e29dfaaeefb0a7))

## [1.8.2](https://github.com/geoffsee/spec-ai/compare/v1.8.1...v1.8.2) (2026-12-21)


### Features

* **memory:** lazily backfill memory_vectors for pre-upgrade and switched embedding models ([#109](https://github.com/geoffsee/spec-ai/issues/109)) ([9e532fb](https://github.com/geoffsee/spec-ai/commit/9e532fb6276932cbebd0f5ac075a19cce524de2e)), closes [#104](https://github.com/geoffsee/spec-ai/issues/104)


### Bug Fixes

* **mcp,tui:** isolate stdio MCP child stderr and surface startup warnings ([#110](https://github.com/geoffsee/spec-ai/issues/110)) ([976e014](https://github.com/geoffsee/spec-ai/commit/976e014d501c3743a2a925fc64ca78376ad54685))

## [1.8.1](https://github.com/geoffsee/spec-ai/compare/v1.8.0...v1.8.1) (2026-12-21)


### Bug Fixes

* **release:** fix containerized fetch-cloud ownership and spec-ai-cloud lockfile build ([#107](https://github.com/geoffsee/spec-ai/issues/107)) ([ada1dbe](https://github.com/geoffsee/spec-ai/commit/ada1dbeb4870224d543066a713db9638869d4079))

## [1.8.0](https://github.com/geoffsee/spec-ai/compare/v1.7.2...v1.8.0) (2026-12-21)


### Features

* **cloud:** optional hosted-cloud hooks and private spec-ai-cloud submodule ([#103](https://github.com/geoffsee/spec-ai/issues/103)) ([2f3b2b7](https://github.com/geoffsee/spec-ai/commit/2f3b2b705d0b41a7cfad0e20997cf4acf5b2c1e6))
* **tui:** port spec-ai-tui-app to vendored Dioxus/Ratatui ViewNode bridge ([#102](https://github.com/geoffsee/spec-ai/issues/102)) ([f327abe](https://github.com/geoffsee/spec-ai/commit/f327abebf12c440948ddfdfd8a5fc52b34905ffe))

## [1.7.2](https://github.com/geoffsee/spec-ai/compare/v1.7.1...v1.7.2) (2026-12-20)


### Bug Fixes

* **tui:** remove compile-time CARGO_MANIFEST_DIR config fallback ([#99](https://github.com/geoffsee/spec-ai/issues/99)) ([85ca18d](https://github.com/geoffsee/spec-ai/commit/85ca18d8be42ecba517f369e5c4194639430ba2f)), closes [#98](https://github.com/geoffsee/spec-ai/issues/98)

## [1.7.1](https://github.com/geoffsee/spec-ai/compare/v1.7.0...v1.7.1) (2026-12-19)


### Features

* **acp:** advertise terminal authMethods, add login command, and add ACP Registry assets ([#89](https://github.com/geoffsee/spec-ai/issues/89)) ([fee72a6](https://github.com/geoffsee/spec-ai/commit/fee72a6fc3ca41d0328307d83351fba0c0b8509f))
* **memory,neocortex:** 2-stage [Repo Graph] W_decl shortlist, calibrated DenseHead&lt;10,2&gt;, and rg guard ([#94](https://github.com/geoffsee/spec-ai/issues/94)) ([dc97f93](https://github.com/geoffsee/spec-ai/commit/dc97f93a2b4e80eca017655417bab5b4637fba28))

## [1.7.0](https://github.com/geoffsee/spec-ai/compare/v1.6.0...v1.7.0) (2026-12-18)


### Features

* **agent,cli:** add ATIF-v1.6 export, OpenAI base_url/effort config, fix auto_tool, and compact tool surface ([5b5497c](https://github.com/geoffsee/spec-ai/commit/5b5497c730d4583c9fb27ba673f1505b3ad27a54)), closes [#85](https://github.com/geoffsee/spec-ai/issues/85) [#86](https://github.com/geoffsee/spec-ai/issues/86)


### Bug Fixes

* **linux:** gate vtt-rs behind vttrs feature and switch TLS crates to rustls-tls ([e838b7a](https://github.com/geoffsee/spec-ai/commit/e838b7aec10193b15630921f7e6c06e6e50622ca)), closes [#84](https://github.com/geoffsee/spec-ai/issues/84)

## [1.6.0](https://github.com/geoffsee/spec-ai/compare/v1.5.0...v1.6.0) (2026-12-14)


### Features

* **dev:** add scoped local coverage targets and spec-ai-lldb-mcp debugger bridge ([d6f47c1](https://github.com/geoffsee/spec-ai/commit/d6f47c1f76018f6e3ae5d58228769c289217621c))
* **embeddings:** default local model2vec embeddings to minishlab/blink-code-16M ([#64](https://github.com/geoffsee/spec-ai/issues/64)) ([5b4766e](https://github.com/geoffsee/spec-ai/commit/5b4766e1bb070e5e0732cf29bfa65d52ff92796d))
* **kg:** canonical project graph hubs and zero-LLM code entity extraction ([#61](https://github.com/geoffsee/spec-ai/issues/61)) ([6d2dc47](https://github.com/geoffsee/spec-ai/commit/6d2dc470fd4283aea26fabc7dda967b6a993167b))
* **kg:** cross-session project hub recall with compact top-6 [Repo Graph] injection ([#62](https://github.com/geoffsee/spec-ai/issues/62)) ([aa2073a](https://github.com/geoffsee/spec-ai/commit/aa2073a901296bc7026939e22e7df27215f8effa))
* **neocortex,kg:** add GraphSalienceHead with .cortex.zst persistence (off by default) ([#63](https://github.com/geoffsee/spec-ai/issues/63)) ([4549ede](https://github.com/geoffsee/spec-ai/commit/4549edea0bf602d568fec2c1f674f38dc54b0977))
* **neocortex:** add tinymind-rs online routing heads (DenseHead & PrototypeHead) ([#56](https://github.com/geoffsee/spec-ai/issues/56)) ([c3d1917](https://github.com/geoffsee/spec-ai/commit/c3d19176ed491b6f39be56ad8cc82f67b3ffb967))
* **telemetry:** instrument all agent loop stages and persist per-call cached_tokens ([#67](https://github.com/geoffsee/spec-ai/issues/67)) ([3ad350f](https://github.com/geoffsee/spec-ai/commit/3ad350faa7a59993b0d8078bfa8818d7c199c9d6))
* **tools:** add multi-edit batch support to file_edit ([#72](https://github.com/geoffsee/spec-ai/issues/72)) ([#78](https://github.com/geoffsee/spec-ai/issues/78)) ([a52fdb0](https://github.com/geoffsee/spec-ai/commit/a52fdb0e86fd978181078031eea9d2e3d4c40611))


### Bug Fixes

* **acp:** include safetyLimit details in prompt response _meta ([#76](https://github.com/geoffsee/spec-ai/issues/76)) ([#81](https://github.com/geoffsee/spec-ai/issues/81)) ([6fa792b](https://github.com/geoffsee/spec-ai/commit/6fa792bddacab307ba743ce5937e8369d1940121))
* **core:** stop rg and file_edit retry loops and reject empty rg patterns pre-call ([#59](https://github.com/geoffsee/spec-ai/issues/59)) ([052f8b4](https://github.com/geoffsee/spec-ai/commit/052f8b49e669c2050494d0e4b2baeccd118dbdeb))
* **cortex:** bound score_outcome tool reward with smoothed rate ([#69](https://github.com/geoffsee/spec-ai/issues/69)) ([2b11b90](https://github.com/geoffsee/spec-ai/commit/2b11b901da78146b5477862935f6b29652f79f61))
* **tools:** compact verbose shell output to prevent max_tool_output_bytes kills ([#74](https://github.com/geoffsee/spec-ai/issues/74)) ([#79](https://github.com/geoffsee/spec-ai/issues/79)) ([838ea02](https://github.com/geoffsee/spec-ai/commit/838ea02a91122e66e52eebecd1ebd912f1a019c0))
* **tools:** extend RetryLoopGuard to intercept repeated search calls ([#75](https://github.com/geoffsee/spec-ai/issues/75)) ([#80](https://github.com/geoffsee/spec-ai/issues/80)) ([78d421b](https://github.com/geoffsee/spec-ai/commit/78d421b88d7caae43dfc3d96d10afbd75312fd66))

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
