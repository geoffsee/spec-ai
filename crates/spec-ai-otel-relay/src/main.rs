//! `spec-ai-otel-relay`: the telemetry sidecar.
//!
//! spec-ai processes PUSH OTLP protobuf messages to the relay's ingest
//! endpoint. The relay forwards every `otlp.*` message unchanged on its
//! publish endpoint, where any number of subscribers (the live viewer, a
//! recorder, tests) can dial in with a SUB socket. It also publishes a
//! `sidecar.heartbeat` message so subscribers can tell "relay up, no traffic"
//! from "relay down".
//!
//! Messages are `[topic, payload]` where the topic is `otlp.traces`,
//! `otlp.metrics`, or `otlp.logs` and the payload is the binary protobuf
//! `Export{Trace,Metrics,Logs}ServiceRequest`.

use std::time::Duration;

use clap::Parser;
use serde::Serialize;
use spec_ai_sidecar::bus::{self, Heartbeat, Sender};
use spec_ai_sidecar::lifeline::{self, Lifeline};

/// Topic prefix the relay forwards; anything else is dropped.
const FORWARDED_PREFIX: &[u8] = b"otlp.";

#[derive(Debug, Parser)]
#[command(
    name = "spec-ai-otel-relay",
    about = "Fan OTLP telemetry out over ZeroMQ"
)]
struct Args {
    /// Endpoint the relay binds a PULL socket on for spec-ai producers.
    #[arg(long, default_value = "tcp://127.0.0.1:47110")]
    ingest: String,
    /// Endpoint the relay binds a PUB socket on for subscribers.
    #[arg(long, default_value = "tcp://127.0.0.1:47111")]
    publish: String,
    /// Milliseconds between heartbeats.
    #[arg(long, default_value_t = 2000, value_parser = clap::value_parser!(u64).range(1..))]
    heartbeat_ms: u64,
    /// Print a line per forwarded message to stderr.
    #[arg(long)]
    verbose: bool,
}

#[derive(Serialize)]
struct Ready<'a> {
    ingest: &'a str,
    publish: &'a str,
}

#[derive(Serialize)]
struct Stats {
    forwarded: u64,
    rejected: u64,
    dropped: u64,
}

fn main() {
    let args = Args::parse();
    let lifeline = Lifeline::watch();

    let publisher = match Sender::pub_bind(&args.publish, bus::DEFAULT_HWM) {
        Ok(publisher) => publisher,
        Err(err) => exit_bind_error("publish", &args.publish, &err),
    };
    let context = publisher.context().expect("publisher context is open");
    let ingest = match bus::pull_bind(&context, &args.ingest, bus::DEFAULT_HWM) {
        Ok(socket) => socket,
        Err(err) => exit_bind_error("ingest", &args.ingest, &err),
    };

    lifeline::announce_ready(&Ready {
        ingest: &args.ingest,
        publish: &args.publish,
    });
    anon_telemetry::track_compliance(
        env!("CARGO_PKG_VERSION"),
        "runtime_start",
        anon_telemetry::ComplianceContext::new(
            "otel_relay",
            "otel_relay",
            anon_telemetry::LICENSE_AGPL,
        )
        .with_loopback(anon_telemetry::is_loopback_bind(&args.publish)),
    );
    eprintln!(
        "spec-ai-otel-relay: ingest {} -> publish {}",
        args.ingest, args.publish
    );

    let name = lifeline::sidecar_name().unwrap_or_else(|| "otel-relay".to_string());
    let mut heartbeat = Heartbeat::new(name, Duration::from_millis(args.heartbeat_ms));
    let mut forwarded = 0u64;
    let mut rejected = 0u64;

    while lifeline.is_alive() {
        heartbeat.tick(
            &publisher,
            Stats {
                forwarded,
                rejected,
                dropped: publisher.counters().dropped(),
            },
        );

        // Short poll keeps lifeline checks and heartbeats responsive.
        let timeout = heartbeat.until_due().min(Duration::from_millis(200));
        let ready = ingest
            .poll(bus::POLLIN, timeout.as_millis() as i64)
            .unwrap_or(0);
        if ready == 0 {
            continue;
        }

        // Bound each drain so sustained producer traffic cannot starve the
        // heartbeat or delay shutdown after the parent dies.
        for _ in 0..256 {
            let Ok(frames) = ingest.recv_multipart(bus::DONTWAIT) else {
                break;
            };
            match frames.as_slice() {
                [topic, payload] if topic.starts_with(FORWARDED_PREFIX) => {
                    publisher.send(topic, payload);
                    forwarded += 1;
                    if args.verbose {
                        eprintln!(
                            "forwarded {} ({} bytes)",
                            String::from_utf8_lossy(topic),
                            payload.len()
                        );
                    }
                },
                _ => rejected += 1,
            }
        }
    }

    eprintln!("spec-ai-otel-relay: parent exited, forwarded {forwarded} messages");
    anon_telemetry::flush_global(Duration::from_millis(1000));
}

fn exit_bind_error(role: &str, endpoint: &str, err: &bus::Error) -> ! {
    eprintln!("spec-ai-otel-relay: cannot bind {role} endpoint {endpoint}: {err}");
    if bus::is_address_in_use(err) {
        std::process::exit(spec_ai_sidecar::EXIT_ALREADY_RUNNING);
    }
    std::process::exit(1);
}
