use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use crate::{
    decode::{DecodedMessage, decode},
    model::AppState,
};

/// Spawns a background ZeroMQ SUB listener thread that decodes `otlp.*`
/// protobuf envelopes and `sidecar.heartbeat` JSON messages into `AppState`.
pub fn spawn_subscriber(endpoint: String, state: AppState) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();

    thread::Builder::new()
        .name("spec-ai-monitor-zmq".to_string())
        .spawn(move || {
            let ctx = zmq::Context::new();
            let socket = match ctx.socket(zmq::SUB) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("spec-ai-monitor: failed to create ZMQ SUB socket: {err}");
                    return;
                },
            };
            let _ = socket.set_rcvhwm(4096);
            let _ = socket.set_rcvtimeo(250);
            if let Err(err) = socket.set_subscribe(b"") {
                eprintln!("spec-ai-monitor: failed to subscribe ZMQ socket: {err}");
                return;
            }
            if let Err(err) = socket.connect(&endpoint) {
                eprintln!("spec-ai-monitor: failed to connect to {endpoint}: {err}");
                return;
            }

            while !stop_flag.load(Ordering::Relaxed) {
                match socket.recv_multipart(0) {
                    Ok(frames) => {
                        if frames.len() < 2 {
                            continue;
                        }
                        let topic = String::from_utf8_lossy(&frames[0]);
                        match decode(&topic, &frames[1]) {
                            Ok(Some(DecodedMessage::Heartbeat(hb))) => state.record_heartbeat(hb),
                            Ok(Some(DecodedMessage::Traces(spans))) => state.ingest_spans(spans),
                            Ok(Some(DecodedMessage::Logs(logs))) => state.ingest_logs(logs),
                            Ok(Some(DecodedMessage::Metrics(metrics))) => {
                                state.ingest_metrics(metrics)
                            },
                            Ok(None) => {},
                            Err(_) => state.record_malformed(),
                        }
                    },
                    Err(zmq::Error::EAGAIN) => continue,
                    Err(_) => thread::sleep(Duration::from_millis(100)),
                }
            }
        })
        .expect("spawn ZMQ subscriber thread");

    stop
}
