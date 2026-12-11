//! Async adapter for the resident Candle synthesizer. Only PCM crosses threads.

use super::local::Playback;
use crate::config::TtsConfig;
use anyhow::{Context, Result, bail, ensure};
use lfm_voice::{Backend, Cancellation, Options, SpeechEvent, Synthesizer, Voice};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[derive(Default)]
pub(super) struct Native {
    model_dir: Option<PathBuf>,
    loading: Option<JoinHandle<lfm_voice::Result<Synthesizer>>>,
    closing: Option<JoinHandle<lfm_voice::Result<()>>>,
    synth: Option<Synthesizer>,
    active: Option<Bridge>,
}

struct CancelOnDrop(Cancellation);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct Bridge {
    cancel: Cancellation,
    task: JoinHandle<()>,
}

struct AcknowledgedStream {
    stream: lfm_voice::SpeechStream,
    finished: bool,
}

impl Iterator for AcknowledgedStream {
    type Item = lfm_voice::Result<SpeechEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        let event = self.stream.next();
        self.finished = !matches!(event, Some(Ok(SpeechEvent::Audio(_))));
        event
    }
}

impl Drop for AcknowledgedStream {
    fn drop(&mut self) {
        if !self.finished {
            // Runs on the blocking bridge. Wait for native cancellation before
            // freeing admission for another response.
            let _ = self.stream.cancel_and_wait();
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Bound both the native queue and the async handoff. Dropping the receiving
/// operation wakes blocking_send; cancellation also interrupts native inference.
fn bridge(
    stream: impl Iterator<Item = lfm_voice::Result<SpeechEvent>> + Send + 'static,
    cancel: Cancellation,
) -> (Bridge, mpsc::Receiver<lfm_voice::Result<SpeechEvent>>) {
    let (tx, rx) = mpsc::channel(1);
    let task = tokio::task::spawn_blocking(move || {
        for event in stream {
            let terminal = !matches!(event, Ok(SpeechEvent::Audio(_)));
            if tx.blocking_send(event).is_err() || terminal {
                break;
            }
        }
    });
    (Bridge { cancel, task }, rx)
}

fn request(config: &TtsConfig, text: &str) -> Result<lfm_voice::Request> {
    let mut request = lfm_voice::Request::new(text);
    request.voice = match config.voice.as_str() {
        "female" => Voice::Female,
        "male" => Voice::Male,
        _ => bail!("LFM voice must be female or male"),
    };
    request.language = config.language.clone();
    request
        .validate()
        .context("Invalid native speech request")?;
    Ok(request)
}

impl Native {
    pub(super) async fn ready(&mut self, config: &TtsConfig) -> Result<()> {
        // Validate before allocating GPU memory, including during warm-up.
        request(config, "Warm-up")?;
        self.finish_close().await;
        if self.model_dir != config.model_dir {
            self.close().await;
            self.model_dir = config.model_dir.clone();
        }
        if self.synth.is_some() {
            return Ok(());
        }
        if self.loading.is_none() {
            let mut options = Options {
                backend: Backend::Metal,
                ..Default::default()
            };
            if let Some(directory) = &config.model_dir {
                options.model_dir = directory.clone();
            }
            self.loading = Some(tokio::task::spawn_blocking(move || {
                Synthesizer::load(options)
            }));
        }
        // Retain the handle if this await is interrupted by a new response.
        // Starting another load would violate the crate's single-owner contract.
        let loaded = tokio::time::timeout(
            Duration::from_secs(45),
            self.loading.as_mut().expect("native load started"),
        )
        .await
        .context("Native speech model startup timed out")?;
        self.loading.take();
        let synth = loaded
            .context("Native speech loader task failed")?
            .context(
                "Native speech needs the standard BF16 LFM3-Audio-2B checkpoint; \
                 set audio.tts.model_dir or HF_HUB_CACHE (MLX quantized weights are unsupported)",
            )?;
        tracing::info!(load_s = synth.load_s, "Native LFM model ready");
        self.synth = Some(synth);
        Ok(())
    }

    pub(super) async fn speak(&mut self, config: &TtsConfig, text: &str) -> Result<()> {
        let request = request(config, text)?;
        self.ready(config).await?;
        let stream = self
            .synth
            .as_ref()
            .expect("native model ready")
            .synthesize(request)
            .context("Could not submit native speech")?;
        let cancel = stream.cancellation();
        let _cancel_on_drop = CancelOnDrop(cancel.clone());
        let stream = AcknowledgedStream {
            stream,
            finished: false,
        };
        let (active, mut rx) = bridge(stream, cancel);
        self.active = Some(active);
        let mut playback = Playback::new();
        let started = Instant::now();
        let mut offset = 0;
        while let Some(event) = rx.recv().await {
            match event.context("Native speech generation failed")? {
                SpeechEvent::Audio(chunk) => {
                    validate_chunk(&chunk, offset)?;
                    if offset == 0 {
                        tracing::info!(
                            first_audio_s = started.elapsed().as_secs_f64(),
                            "Native LFM audio received"
                        );
                    }
                    offset += chunk.samples.len() as u64;
                    playback.send(chunk.samples).await?;
                },
                SpeechEvent::Done(stats) => {
                    ensure!(offset > 0, "Native LFM produced no audio");
                    playback.finish().await?;
                    tracing::info!(
                        audio_s = stats.audio_s,
                        rtf = stats.rtf,
                        elapsed_s = started.elapsed().as_secs_f64(),
                        "Native LFM playback completed"
                    );
                    return Ok(());
                },
            }
        }
        bail!("Native speech stream ended without completion")
    }

    pub(super) async fn cancel_active(&mut self) {
        if let Some(active) = self.active.as_mut() {
            active.cancel.cancel();
            let _ = (&mut active.task).await;
        }
        self.active.take();
    }

    pub(super) async fn close(&mut self) {
        self.cancel_active().await;
        // These awaits can themselves be interrupted during a provider/config
        // change. Keep ownership until each task acknowledges completion.
        if let Some(loading) = self.loading.as_mut() {
            let loaded = loading.await;
            self.loading.take();
            if let Ok(Ok(synth)) = loaded {
                self.synth = Some(synth);
            }
        }
        if let Some(mut synth) = self.synth.take() {
            self.closing = Some(tokio::task::spawn_blocking(move || synth.close()));
        }
        self.finish_close().await;
    }

    async fn finish_close(&mut self) {
        if let Some(closing) = self.closing.as_mut() {
            let result = closing.await;
            if !matches!(result, Ok(Ok(()))) {
                tracing::warn!("Native speech worker cleanup failed");
            }
        }
        self.closing.take();
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        // Controller abort must never join the inference thread on a Tokio worker.
        self.active.take();
        if let Some(synth) = self.synth.take() {
            let _ = std::thread::Builder::new()
                .name("lfm-cleanup".into())
                .spawn(move || drop(synth));
        }
        // A detached blocking load drops its result when it finishes.
    }
}

fn validate_chunk(chunk: &lfm_voice::AudioChunk, offset: u64) -> Result<()> {
    ensure!(
        chunk.sample_rate == lfm_voice::SAMPLE_RATE && chunk.sample_offset == offset,
        "Native speech PCM rate or offset mismatch"
    );
    ensure!(
        !chunk.samples.is_empty()
            && chunk.samples.len() <= 6 * 1_920
            && chunk.samples.iter().all(|sample| sample.is_finite()),
        "Invalid native speech PCM chunk"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_request_preserves_voice_language_and_text() {
        let config = TtsConfig {
            voice: "male".into(),
            language: "British English".into(),
            ..Default::default()
        };
        let request = request(&config, "Hello").unwrap();
        assert!(matches!(request.voice, Voice::Male));
        assert_eq!(request.language, "British English");
        assert_eq!(request.text, "Hello");
        for text in ["", "<|audio|>", "\0"] {
            assert!(super::request(&config, text).is_err());
        }
        assert!(
            super::request(
                &TtsConfig {
                    voice: "unknown".into(),
                    ..config
                },
                "Hello"
            )
            .is_err()
        );
    }

    #[test]
    fn native_pcm_checks_offsets_rate_size_and_finiteness() {
        let mut chunk = lfm_voice::AudioChunk {
            samples: vec![0.5; 5_760],
            sample_offset: 0,
            sample_rate: 24_000,
        };
        assert!(validate_chunk(&chunk, 0).is_ok());
        assert!(validate_chunk(&chunk, 1).is_err());
        chunk.samples[0] = f32::NAN;
        assert!(validate_chunk(&chunk, 0).is_err());
        chunk.samples = vec![0.0; 11_521];
        assert!(validate_chunk(&chunk, 0).is_err());
        chunk.samples = vec![0.5];
        chunk.sample_rate = 16_000;
        assert!(validate_chunk(&chunk, 0).is_err());
    }

    #[tokio::test]
    async fn interrupted_bridge_cancels_and_releases_full_handoff() {
        let cancel = Cancellation::default();
        let flag = cancel.clone();
        let stream = std::iter::from_fn(move || {
            (!flag.is_cancelled()).then(|| {
                Ok(SpeechEvent::Audio(lfm_voice::AudioChunk {
                    samples: vec![0.0; 5_760],
                    sample_offset: 0,
                    sample_rate: 24_000,
                }))
            })
        });
        let (active, mut rx) = bridge(stream, cancel.clone());
        assert!(rx.recv().await.is_some());
        let mut native = Native::default();
        native.active = Some(active);
        drop(rx);
        tokio::time::timeout(Duration::from_secs(1), native.cancel_active())
            .await
            .unwrap();
        assert!(cancel.is_cancelled());
        assert!(native.active.is_none());
    }

    #[tokio::test]
    async fn native_load_failure_is_actionable_and_releases_owner() {
        let mut native = Native::default();
        let config = TtsConfig {
            model_dir: Some(PathBuf::from("/nonexistent/spec-ai-lfm-test")),
            ..Default::default()
        };
        for _ in 0..2 {
            let error = native.ready(&config).await.err().unwrap();
            assert!(format!("{error:#}").contains("audio.tts.model_dir"));
            assert!(native.loading.is_none());
        }
        native.close().await;
        assert!(native.synth.is_none());
    }

    #[tokio::test]
    async fn interrupted_cleanup_retains_load_and_close_ownership() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut native = Native::default();
        native.loading = Some(tokio::spawn(async move {
            let _ = rx.await;
            Err(lfm_voice::Error::Closed)
        }));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), native.close())
                .await
                .is_err()
        );
        assert!(native.loading.is_some());
        tx.send(()).unwrap();
        native.close().await;
        assert!(native.loading.is_none());

        let (tx, rx) = tokio::sync::oneshot::channel();
        native.closing = Some(tokio::spawn(async move {
            let _ = rx.await;
            Ok(())
        }));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), native.close())
                .await
                .is_err()
        );
        assert!(native.closing.is_some());
        tx.send(()).unwrap();
        native.close().await;
        assert!(native.closing.is_none());
    }

    #[tokio::test]
    #[ignore = "requires the BF16 checkpoint and a native audio output device"]
    async fn real_controller_streams_replaces_stops_and_reloads() {
        use crate::speech::SpeechController;
        use std::sync::Arc;

        let _ = tracing_subscriber::fmt()
            .with_env_filter("spec_ai_core::speech=info")
            .with_test_writer()
            .try_init();
        let config = TtsConfig {
            model_dir: std::env::var_os("SPEC_AI_SPEECH_TEST_MODEL_DIR").map(PathBuf::from),
            ..Default::default()
        };
        let controller = Arc::new(SpeechController::default());
        let mut errors = controller.subscribe();
        controller.prepare(&config);
        // A response arriving during load must reuse the same loading task.
        controller
            .speak_and_wait(&config, "The native female voice is ready.")
            .await
            .unwrap();
        let long = "The local voice streams on this Mac. You can interrupt playback. ".repeat(8);
        let active = controller.clone();
        let settings = config.clone();
        let text = long.clone();
        let interrupted =
            tokio::spawn(async move { active.speak_and_wait(&settings, &text).await });
        tokio::time::sleep(Duration::from_secs(1)).await;
        let male = TtsConfig {
            voice: "male".into(),
            ..config.clone()
        };
        controller
            .speak_and_wait(&male, "The replacement male voice is ready.")
            .await
            .unwrap();
        assert!(interrupted.await.unwrap().is_err());

        let active = controller.clone();
        let settings = config.clone();
        let interrupted =
            tokio::spawn(async move { active.speak_and_wait(&settings, &long).await });
        tokio::time::sleep(Duration::from_secs(1)).await;
        controller.stop();
        assert!(interrupted.await.unwrap().is_err());
        controller
            .speak_and_wait(&config, "Speech is enabled again.")
            .await
            .unwrap();
        controller.shutdown().await;
        assert!(errors.try_recv().is_err(), "no background speech failures");
        // A second controller can acquire the process-wide model after shutdown.
        controller
            .speak_and_wait(&male, "The model was released and reloaded.")
            .await
            .unwrap();
        controller.shutdown().await;
    }
}
