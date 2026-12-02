//! Shared native clipboard with a bounded OSC 52 fallback.
use crate::config::Osc52Mode;
use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::io::{IsTerminal, Write};

pub const OSC52_MAX_BYTES: usize = 100 * 1024;

pub fn osc52(text: &str) -> Result<String> {
    anyhow::ensure!(
        text.len() <= OSC52_MAX_BYTES,
        "OSC52 copy exceeds 100 KiB; use /export instead"
    );
    Ok(format!(
        "\x1b]52;c;{}\x07",
        STANDARD.encode(text.as_bytes())
    ))
}

pub fn copy_with(
    text: &str,
    mode: Osc52Mode,
    terminal: bool,
    native: impl FnOnce(&str) -> Result<()>,
    output: &mut impl Write,
) -> Result<&'static str> {
    match native(text) {
        Ok(()) => Ok("Copied to clipboard."),
        Err(error) => {
            anyhow::ensure!(
                mode == Osc52Mode::Always || (mode == Osc52Mode::Auto && terminal),
                "Native clipboard unavailable ({error}); OSC52 disabled or output is not a terminal. Use /export."
            );
            output.write_all(osc52(text)?.as_bytes())?;
            output.flush()?;
            Ok("Copied via OSC52 (terminal clipboard support required).")
        },
    }
}

pub fn copy(text: &str, mode: Osc52Mode) -> Result<&'static str> {
    let terminal = std::io::stdout().is_terminal();
    copy_with(
        text,
        mode,
        terminal,
        |text| {
            arboard::Clipboard::new()
                .context("open clipboard")?
                .set_text(text.to_string())
                .context("copy text")
        },
        &mut std::io::stdout(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fallback_chain_and_encoding() {
        let mut output = Vec::new();
        let fail = |_: &str| anyhow::bail!("no clipboard");
        assert!(
            copy_with("hi", Osc52Mode::Auto, true, fail, &mut output)
                .unwrap()
                .contains("OSC52")
        );
        assert_eq!(output, b"\x1b]52;c;aGk=\x07");
        output.clear();
        assert!(copy_with("hi", Osc52Mode::Never, true, fail, &mut output).is_err());
        assert!(copy_with("hi", Osc52Mode::Auto, false, fail, &mut output).is_err());
        assert!(copy_with("hi", Osc52Mode::Always, false, fail, &mut output).is_ok());
        output.clear();
        assert!(copy_with("hi", Osc52Mode::Always, true, |_| Ok(()), &mut output).is_ok());
        assert!(output.is_empty());
        assert!(osc52(&"x".repeat(OSC52_MAX_BYTES + 1)).is_err());
        assert!(osc52(&"x".repeat(OSC52_MAX_BYTES)).is_ok());
    }
}
