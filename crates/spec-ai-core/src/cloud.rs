//! Optional hooks for a privately built hosted-cloud extension.
//!
//! Public builds do not enable the `cloud` feature, so none of this compiles
//! into released binaries. A private build registers a [`CloudHooks`] value
//! once at startup, before `spec_ai_cli::run()`.

use anyhow::Result;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::OnceLock;

/// `api_key_source` prefix that asks the registered hooks for a fresh access token.
pub const CLOUD_KEY_SOURCE_PREFIX: &str = "cloud:";

/// Actions of the `spec-ai auth` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudAuthAction {
    Login,
    Logout,
    Status,
}

pub type AuthFuture = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

/// Callbacks supplied by the private extension.
pub struct CloudHooks {
    /// Return a valid access token for the named credential profile,
    /// refreshing it first when it is close to expiry.
    pub resolve_token: fn(profile: &str) -> Result<String>,
    /// Run `spec-ai auth <action>`; `config` is the `--config` path, if any.
    pub run_auth: fn(action: CloudAuthAction, config: Option<PathBuf>) -> AuthFuture,
}

static HOOKS: OnceLock<CloudHooks> = OnceLock::new();

/// Register the hooks. The first registration wins.
pub fn register(hooks: CloudHooks) {
    let _ = HOOKS.set(hooks);
}

/// The registered hooks, if a private extension installed them.
pub fn hooks() -> Option<&'static CloudHooks> {
    HOOKS.get()
}

/// Resolve a `cloud:<profile>` key source to an access token.
pub fn resolve_key_source(profile: &str) -> Result<String> {
    match hooks() {
        Some(hooks) => (hooks.resolve_token)(profile),
        None => Err(anyhow::anyhow!(
            "this build has no hosted-cloud support; use a different api_key_source"
        )),
    }
}
