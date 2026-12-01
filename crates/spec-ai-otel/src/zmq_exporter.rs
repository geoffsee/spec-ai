//! OTLP over ZeroMQ exporter (feature `zmq`).
//!
//! Encodes each export as the standard binary protobuf
//! `Export{Trace,Metrics,Logs}ServiceRequest` and PUSHes it as a
//! `[topic, payload]` message to a sidecar relay. Sends never block: with no
//! relay running, or a full queue, messages are dropped and counted, so
//! telemetry can never stall the agent.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use opentelemetry::InstrumentationScope;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::transform::common::tonic::ResourceAttributesWithSchema;
use opentelemetry_proto::transform::logs::tonic::group_logs_by_resource_and_scope;
use opentelemetry_proto::transform::trace::tonic::group_spans_by_resource_and_scope;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::{LogBatch, SdkLogRecord};
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::trace::SpanData;
use prost::Message;
use spec_ai_sidecar::bus::{self, Sender};

use crate::{BoxFuture, LogExporter, LogRecord, MetricExporter, TraceExporter};

/// Topic for `ExportTraceServiceRequest` payloads.
pub const TOPIC_TRACES: &str = "otlp.traces";
/// Topic for `ExportMetricsServiceRequest` payloads.
pub const TOPIC_METRICS: &str = "otlp.metrics";
/// Topic for `ExportLogsServiceRequest` payloads.
pub const TOPIC_LOGS: &str = "otlp.logs";

/// How long queued messages may still be delivered after shutdown.
const SHUTDOWN_LINGER: Duration = Duration::from_millis(500);

/// One exporter for all three signals, sharing a single PUSH socket.
///
/// Register clones of the same value with
/// [`ToolkitBuilder::with_trace_exporter`](crate::ToolkitBuilder::with_trace_exporter),
/// `with_log_exporter`, and `with_metric_exporter`.
#[derive(Debug, Clone)]
pub struct ZmqExporter {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    sender: Sender,
    // The log provider never forwards its resource to custom exporters, so
    // the resource received by the trace side is shared with the log side.
    resource: RwLock<Option<Resource>>,
}

impl ZmqExporter {
    /// Connects to a relay's ingest endpoint, for example `tcp://127.0.0.1:47110`.
    pub fn connect(endpoint: &str) -> Result<Self, bus::Error> {
        let sender = Sender::push_connect(endpoint, bus::DEFAULT_HWM, SHUTDOWN_LINGER)?;
        Ok(Self {
            inner: Arc::new(Inner {
                sender,
                resource: RwLock::new(None),
            }),
        })
    }

    /// Messages queued for the relay so far.
    pub fn sent(&self) -> u64 {
        self.inner.sender.counters().sent()
    }

    /// Messages dropped because the relay was unreachable or slow.
    pub fn dropped(&self) -> u64 {
        self.inner.sender.counters().dropped()
    }

    fn store_resource(&self, resource: &Resource) {
        let mut slot = self
            .inner
            .resource
            .write()
            .unwrap_or_else(|p| p.into_inner());
        *slot = Some(resource.clone());
    }

    fn resource_attributes(&self) -> ResourceAttributesWithSchema {
        let slot = self
            .inner
            .resource
            .read()
            .unwrap_or_else(|p| p.into_inner());
        slot.as_ref().map(Into::into).unwrap_or_default()
    }

    fn publish(&self, topic: &str, message: &impl Message) -> OTelSdkResult {
        self.inner
            .sender
            .send(topic.as_bytes(), &message.encode_to_vec());
        Ok(())
    }

    /// Closes the shared transport after all SDK providers have shut down.
    ///
    /// Per-signal shutdown must not close it while another signal still has
    /// its final batch to export. Call this before stopping the relay.
    pub fn close(&self) {
        self.inner.sender.close();
    }
}

impl TraceExporter for ZmqExporter {
    fn export(&self, batch: Vec<SpanData>) -> BoxFuture<'_, OTelSdkResult> {
        let request = ExportTraceServiceRequest {
            resource_spans: group_spans_by_resource_and_scope(batch, &self.resource_attributes()),
        };
        Box::pin(std::future::ready(self.publish(TOPIC_TRACES, &request)))
    }

    fn set_resource(&self, resource: &Resource) {
        self.store_resource(resource);
    }
}

impl LogExporter for ZmqExporter {
    fn export(&self, batch: Vec<LogRecord>) -> BoxFuture<'_, OTelSdkResult> {
        let entries: Vec<(&SdkLogRecord, &InstrumentationScope)> = batch
            .iter()
            .map(|entry| (&entry.record, &entry.scope))
            .collect();
        let log_batch = LogBatch::new(&entries);
        let request = ExportLogsServiceRequest {
            resource_logs: group_logs_by_resource_and_scope(
                &log_batch,
                &self.resource_attributes(),
            ),
        };
        Box::pin(std::future::ready(self.publish(TOPIC_LOGS, &request)))
    }

    fn set_resource(&self, resource: &Resource) {
        self.store_resource(resource);
    }
}

impl MetricExporter for ZmqExporter {
    fn export<'a>(&'a self, metrics: &'a ResourceMetrics) -> BoxFuture<'a, OTelSdkResult> {
        let request = ExportMetricsServiceRequest::from(metrics);
        Box::pin(std::future::ready(self.publish(TOPIC_METRICS, &request)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ToolkitBuilder, ToolkitConfig};
    use opentelemetry::trace::Tracer;

    #[test]
    fn test_spans_arrive_as_otlp_protobuf_on_traces_topic() {
        let endpoint = "tcp://127.0.0.1:47198";
        let context = bus::Context::new();
        let pull = bus::pull_bind(&context, endpoint, bus::DEFAULT_HWM).unwrap();
        pull.set_rcvtimeo(5000).unwrap();

        let exporter = ZmqExporter::connect(endpoint).unwrap();
        let toolkit = ToolkitBuilder::new(ToolkitConfig::new("zmq-test"))
            .with_trace_exporter(Arc::new(exporter.clone()))
            .with_log_exporter(Arc::new(exporter.clone()))
            .with_metric_exporter(Arc::new(exporter.clone()))
            .build()
            .unwrap();

        toolkit.tracer("test").in_span("zmq.span", |_cx| {});

        let frames = pull.recv_multipart(0).expect("span message");
        assert_eq!(frames[0], TOPIC_TRACES.as_bytes());
        let request = ExportTraceServiceRequest::decode(frames[1].as_slice()).unwrap();
        let resource_spans = &request.resource_spans[0];
        let span = &resource_spans.scope_spans[0].spans[0];
        assert_eq!(span.name, "zmq.span");
        let service = resource_spans
            .resource
            .as_ref()
            .unwrap()
            .attributes
            .iter()
            .find(|kv| kv.key == "service.name")
            .expect("service.name resource attribute");
        assert!(format!("{:?}", service.value).contains("zmq-test"));

        toolkit.shutdown().unwrap();
    }
}
