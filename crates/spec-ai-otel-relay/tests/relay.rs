use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use prost::Message;
use spec_ai_otel::{ToolkitBuilder, ToolkitConfig, ZmqExporter};
use spec_ai_sidecar::{Readiness, Sidecar, SidecarSpec, bus};

fn endpoint() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("tcp://{}", listener.local_addr().unwrap())
}

fn spec(ingest: &str, publish: &str) -> SidecarSpec {
    let mut spec = SidecarSpec::new("otel-relay", "spec-ai-otel-relay")
        .arg("--ingest")
        .arg(ingest)
        .arg("--publish")
        .arg(publish)
        .arg("--heartbeat-ms")
        .arg("50");
    spec.path = Some(PathBuf::from(env!("CARGO_BIN_EXE_spec-ai-otel-relay")));
    spec
}

#[test]
fn forwards_all_signals_including_final_metrics_and_stops_on_lifeline() {
    use opentelemetry::logs::{LogRecord as _, Logger};
    use opentelemetry::trace::Tracer;

    let ingest = endpoint();
    let publish = endpoint();
    let context = bus::Context::new();
    let subscriber = context.socket(bus::SUB).unwrap();
    subscriber.set_subscribe(b"").unwrap();
    subscriber.set_rcvtimeo(5000).unwrap();
    subscriber.connect(&publish).unwrap();
    let mut relay = Sidecar::spawn(&spec(&ingest, &publish)).unwrap();
    assert!(matches!(relay.wait_ready(), Readiness::Ready(_)));
    // Receiving a heartbeat proves the SUB subscription has reached the PUB,
    // avoiding arbitrary sleeps for the ZeroMQ slow-joiner handshake.
    let frames = subscriber.recv_multipart(0).unwrap();
    assert_eq!(frames[0], b"sidecar.heartbeat");

    let exporter = Arc::new(ZmqExporter::connect(&ingest).unwrap());
    let toolkit = ToolkitBuilder::new(ToolkitConfig::new("relay-integration"))
        .with_trace_exporter(exporter.clone())
        .with_metric_exporter(exporter.clone())
        .with_log_exporter(exporter.clone())
        .build()
        .unwrap();
    toolkit.tracer("relay-test").in_span("relay.work", |_| {});
    let logger = toolkit.logger("relay-test");
    let mut record = logger.create_log_record();
    record.set_body("relay log".into());
    logger.emit(record);
    toolkit
        .meter("relay-test")
        .u64_counter("relay.count")
        .build()
        .add(7, &[]);
    // Do not force_flush first: final metrics export during shutdown must
    // survive the trace exporter's earlier shutdown of a shared transport.
    toolkit.shutdown().unwrap();
    exporter.close();
    let mut signals = std::collections::BTreeSet::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while signals.len() < 3 && Instant::now() < deadline {
        let frames = subscriber.recv_multipart(0).unwrap();
        let topic = String::from_utf8(frames[0].clone()).unwrap();
        if topic.starts_with("otlp.") {
            if topic == "otlp.metrics" {
                let request = ExportMetricsServiceRequest::decode(frames[1].as_slice()).unwrap();
                assert!(
                    request
                        .resource_metrics
                        .iter()
                        .flat_map(|r| &r.scope_metrics)
                        .flat_map(|s| &s.metrics)
                        .any(|m| m.name == "relay.count")
                );
            }
            signals.insert(topic);
        }
    }
    assert_eq!(
        signals,
        ["otlp.logs", "otlp.metrics", "otlp.traces"]
            .map(String::from)
            .into()
    );

    let mut duplicate = Sidecar::spawn(&spec(&ingest, &publish)).unwrap();
    assert_eq!(
        duplicate.wait_ready(),
        Readiness::Exited(Some(spec_ai_sidecar::EXIT_ALREADY_RUNNING))
    );
    duplicate.stop();
    assert!(
        relay.try_status().is_none(),
        "duplicate must not stop owner"
    );
    relay.stop();
    assert!(relay.try_status().unwrap().success());
}
