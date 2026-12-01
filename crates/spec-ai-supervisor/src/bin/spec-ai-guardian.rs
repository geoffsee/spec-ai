//! Standalone guardian used by supervisor integration tests.
fn main() {
    #[cfg(unix)]
    std::process::exit(spec_ai_supervisor::guardian::run());
    #[cfg(not(unix))]
    std::process::exit(69);
}
