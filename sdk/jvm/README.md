# `spec-ai-sdk` (JVM / Kotlin)

UniFFI-backed JVM/Kotlin bindings for an embedded spec-ai agent session (`crates/spec-ai-sdk`).

## Coordinates

- Group: `io.github.geoffsee`
- Artifact: `spec-ai-sdk`
- Repository: `https://maven.pkg.github.com/geoffsee/spec-ai`

The base JAR (`io.github.geoffsee:spec-ai-sdk:<ver>`) contains only the Kotlin/UniFFI bindings and the pure-Java `zstd` native loader. Add the platform-classified JAR matching your target OS/architecture so the compressed native library (`libspec_ai_sdk.so` / `libspec_ai_sdk.dylib`) is available on the classpath:

```kotlin
dependencies {
    implementation("io.github.geoffsee:spec-ai-sdk:<ver>")
    runtimeOnly("io.github.geoffsee:spec-ai-sdk:<ver>:macos-aarch64") // or :linux-x86_64, :linux-aarch64
}
```

Available classifiers:

- `linux-x86_64`
- `linux-aarch64`
- `macos-aarch64`

## Usage

```kotlin
import io.github.geoffsee.specai.SpecAiSdk

fun main() {
    val session = SpecAiSdk.openSession(SpecAiSdk.defaultSessionConfig())
    try {
        println(session.prompt("Summarize this project").response)
    } finally {
        session.close()
    }
}
```

`SpecAiSdk` calls `NativeLoader.ensureLoaded()`, which extracts `/spec-ai-native/<platform>/<libname>.zst` to `~/.cache/spec-ai/native/<sha256>/<libname>` (overridable via `SPEC_AI_CACHE_DIR`), verifies the optional `.sha256` checksum, and prepends the cache directory to `jna.library.path`.

`SessionConfig.configPath` points at a `spec-ai.config.toml`. `SessionConfig.projectDir` is the project whose tools and database the session uses. Omit either field to use the CLI defaults (config search path, process current directory).

## Local Binding Generation & Staging

Build the native library and generate Kotlin sources into `sdk/jvm/src/generated/kotlin`:

```sh
cargo build -p spec-ai-sdk --features bundled --lib --bin uniffi-bindgen
./target/debug/uniffi-bindgen generate \
  --library target/debug/libspec_ai_sdk.dylib \
  --language kotlin \
  --out-dir sdk/jvm/src/generated/kotlin
```

To exercise the JUnit suite, also stage a zstd-compressed library where the loader expects it:

```sh
mkdir -p sdk/jvm/build/native/macos-aarch64
zstd -19 -f target/debug/libspec_ai_sdk.dylib \
  -o sdk/jvm/build/native/macos-aarch64/libspec_ai_sdk.dylib.zst
(cd target/debug && shasum -a 256 libspec_ai_sdk.dylib) \
  > sdk/jvm/build/native/macos-aarch64/libspec_ai_sdk.dylib.sha256
```

For Linux `x86_64` / `aarch64`, stage `libspec_ai_sdk.so.zst` and `libspec_ai_sdk.so.sha256` under `sdk/jvm/build/native/linux-x86_64/` or `sdk/jvm/build/native/linux-aarch64/`.

`./gradlew test` (from `sdk/jvm`) loads that resource, opens a mock-provider session, and checks the canned response.

## Publishing

[`.github/workflows/sdk-publish.yml`](../../.github/workflows/sdk-publish.yml) builds the native library for `linux-x86_64`, `linux-aarch64`, and `macos-aarch64`, generates the Kotlin bindings, runs the JUnit suite, and publishes to `https://maven.pkg.github.com/geoffsee/spec-ai`.

The Linux x86_64 build and the JVM test run in the public image [`ghcr.io/geoffsee/spec-ai-ci:latest`](https://github.com/users/geoffsee/packages/container/package/spec-ai-ci). That image already has the compiler toolchain, JDK, and native build libraries, and the test loads `libspec_ai_sdk.so` on the glibc it was linked against. The same job generates the Kotlin bindings. Linux aarch64 (`ubuntu-24.04-arm`) and macOS aarch64 (`macos-15`) build on GitHub-hosted runners. Each build caches the Cargo registry, the Rust toolchain, `target/`, and the ONNX Runtime download.

The published library is built with the `bundled` DuckDB feature and with `ORT_LIB_LOCATION` cleared, so `ort` statically links the ONNX Runtime it downloads. The platform JAR carries that library by itself.

- A release tag `vX.Y.Z` (or `sdk-vX.Y.Z`) publishes version `X.Y.Z`.
- A manual run publishes `<workspace version>-SNAPSHOT` (currently `1.0.0-SNAPSHOT`).

GitHub Packages needs `packages: write` on the workflow token, which the publish job requests. Consumers authenticate to `https://maven.pkg.github.com/geoffsee/spec-ai` with a GitHub account that can read packages from this repository.
