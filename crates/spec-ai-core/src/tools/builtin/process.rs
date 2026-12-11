//! Child process capture that can stream output lines while the process runs.

use crate::tools::{ToolOutputSink, ToolOutputStream};
use std::process::{ExitStatus, Stdio};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// Longest single line forwarded to an output sink; the captured output is not capped here.
pub(crate) const MAX_STREAMED_LINE_BYTES: usize = 4096;

pub(crate) struct CapturedOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: ExitStatus,
}

/// Runs `command` with piped stdout/stderr, forwarding each line to `sink` as it arrives.
///
/// Dropping the returned future drops the child, so callers rely on `kill_on_drop`
/// for timeouts exactly as they did with `Command::output`.
pub(crate) async fn capture_output(
    command: &mut Command,
    sink: Option<ToolOutputSink>,
) -> std::io::Result<CapturedOutput> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let (stdout, stderr) = tokio::try_join!(
        pump(stdout, ToolOutputStream::Stdout, sink.clone()),
        pump(stderr, ToolOutputStream::Stderr, sink),
    )?;
    let status = child.wait().await?;
    Ok(CapturedOutput {
        stdout,
        stderr,
        status,
    })
}

async fn pump<R: AsyncRead + Unpin>(
    mut reader: R,
    stream: ToolOutputStream,
    sink: Option<ToolOutputSink>,
) -> std::io::Result<Vec<u8>> {
    let mut captured = Vec::new();
    let mut line = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let read = reader.read(&mut buf).await?;
        if read == 0 {
            break;
        }
        captured.extend_from_slice(&buf[..read]);
        if let Some(sink) = &sink {
            for &byte in &buf[..read] {
                if byte == b'\n' {
                    emit_line(sink, stream, &line);
                    line.clear();
                } else if line.len() < MAX_STREAMED_LINE_BYTES {
                    line.push(byte);
                }
            }
        }
    }
    if let Some(sink) = &sink {
        if !line.is_empty() {
            emit_line(sink, stream, &line);
        }
    }
    Ok(captured)
}

fn emit_line(sink: &ToolOutputSink, stream: ToolOutputStream, line: &[u8]) {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let text = String::from_utf8_lossy(line);
    let mut end = text.len().min(MAX_STREAMED_LINE_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    sink(stream, &text[..end]);
}

#[cfg(test)]
pub(crate) mod test_support {
    use crate::tools::{ToolOutputSink, ToolOutputStream};
    use std::sync::{Arc, Mutex};

    /// A sink that records every line it receives.
    pub(crate) fn recording_sink() -> (ToolOutputSink, Arc<Mutex<Vec<(ToolOutputStream, String)>>>)
    {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let recorded = lines.clone();
        let sink: ToolOutputSink = Arc::new(move |stream, line: &str| {
            recorded.lock().unwrap().push((stream, line.to_string()));
        });
        (sink, lines)
    }

    pub(crate) fn lines_of(
        lines: &Mutex<Vec<(ToolOutputStream, String)>>,
        stream: ToolOutputStream,
    ) -> Vec<String> {
        lines
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, _)| *s == stream)
            .map(|(_, line)| line.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn long_lines_are_capped_for_the_sink_but_captured_in_full() {
        let (sink, lines) = recording_sink();
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("printf '%10000s' '' | tr ' ' x; echo; echo next");
        let output = capture_output(&mut command, Some(sink)).await.unwrap();
        assert_eq!(output.stdout.len(), 10000 + 1 + 5);
        let stdout = lines_of(&lines, ToolOutputStream::Stdout);
        assert_eq!(stdout.len(), 2);
        assert_eq!(stdout[0].len(), MAX_STREAMED_LINE_BYTES);
        assert_eq!(stdout[1], "next");
    }
}
