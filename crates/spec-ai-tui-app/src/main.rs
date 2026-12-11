fn main() -> anyhow::Result<()> {
    // Guardian and worker roles must start before any runtime or terminal setup.
    if spec_ai_core::jobs::dispatch_internal_entry()? {
        return Ok(());
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(spec_ai_tui_app::run_tui(None))
}
