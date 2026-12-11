use std::collections::BTreeMap;

use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    },
    common::v1::{AnyValue, KeyValue, any_value::Value as ProtoValue},
    metrics::v1::{metric::Data as MetricData, number_data_point::Value as NumberValue},
    resource::v1::Resource,
};
use prost::Message;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::model::{Heartbeat, LogEntry, Metric, Span};

pub enum DecodedMessage {
    Heartbeat(Heartbeat),
    Traces(Vec<Span>),
    Logs(Vec<LogEntry>),
    Metrics(Vec<Metric>),
}

fn any_value_to_json(v: Option<&AnyValue>) -> Value {
    match v.and_then(|a| a.value.as_ref()) {
        Some(ProtoValue::StringValue(s)) => Value::String(s.clone()),
        Some(ProtoValue::BoolValue(b)) => Value::Bool(*b),
        Some(ProtoValue::IntValue(i)) => Value::String(i.to_string()),
        Some(ProtoValue::DoubleValue(d)) => serde_json::Number::from_f64(*d)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        Some(ProtoValue::ArrayValue(arr)) => Value::Array(
            arr.values
                .iter()
                .map(|item| any_value_to_json(Some(item)))
                .collect(),
        ),
        Some(ProtoValue::KvlistValue(kv)) => {
            let mut map = Map::new();
            for entry in &kv.values {
                map.insert(entry.key.clone(), any_value_to_json(entry.value.as_ref()));
            }
            Value::Object(map)
        },
        Some(ProtoValue::BytesValue(bytes)) => Value::String(hex_encode(bytes)),
        _ => Value::Null,
    }
}

fn kv_map(list: &[KeyValue]) -> BTreeMap<String, Value> {
    list.iter()
        .map(|kv| (kv.key.clone(), any_value_to_json(kv.value.as_ref())))
        .collect()
}

fn service_name(resource: Option<&Resource>) -> String {
    resource
        .and_then(|r| {
            r.attributes
                .iter()
                .find(|kv| kv.key == "service.name")
                .and_then(|kv| kv.value.as_ref())
        })
        .map(|v| match any_value_to_json(Some(v)) {
            Value::String(s) => s,
            other => other.to_string(),
        })
        .unwrap_or_else(|| "unknown".to_string())
}

fn nanos_to_millis(ns: u64) -> f64 {
    (ns / 1_000) as f64 / 1_000.0
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn decode(topic: &str, payload: &[u8]) -> Result<Option<DecodedMessage>, String> {
    match topic {
        "sidecar.heartbeat" => {
            let hb: Heartbeat = serde_json::from_slice(payload)
                .map_err(|e| format!("invalid heartbeat json: {e}"))?;
            Ok(Some(DecodedMessage::Heartbeat(hb)))
        },
        "otlp.traces" => decode_traces(payload).map(|v| Some(DecodedMessage::Traces(v))),
        "otlp.logs" => decode_logs(payload).map(|v| Some(DecodedMessage::Logs(v))),
        "otlp.metrics" => decode_metrics(payload).map(|v| Some(DecodedMessage::Metrics(v))),
        _ => Ok(None),
    }
}

fn decode_traces(payload: &[u8]) -> Result<Vec<Span>, String> {
    let req = ExportTraceServiceRequest::decode(payload)
        .map_err(|e| format!("invalid otlp.traces protobuf: {e}"))?;
    let mut spans = Vec::new();
    for resource_spans in &req.resource_spans {
        let svc = service_name(resource_spans.resource.as_ref());
        for scope_spans in &resource_spans.scope_spans {
            let scope = scope_spans
                .scope
                .as_ref()
                .map(|s| s.name.clone())
                .unwrap_or_default();
            for span in &scope_spans.spans {
                if let Some(decoded) = decode_span(span, &svc, &scope) {
                    spans.push(decoded);
                }
            }
        }
    }
    Ok(spans)
}

fn decode_span(
    span: &opentelemetry_proto::tonic::trace::v1::Span,
    svc: &str,
    scope: &str,
) -> Option<Span> {
    let trace_id = hex_encode(&span.trace_id);
    let id = hex_encode(&span.span_id);
    if trace_id.len() != 32 || id.len() != 16 {
        return None;
    }
    let start = nanos_to_millis(span.start_time_unix_nano);
    let end = nanos_to_millis(span.end_time_unix_nano);
    let outcome = match span.status.as_ref().map(|s| s.code) {
        Some(2) => "error",
        Some(1) => "success",
        _ => "unset",
    }
    .to_string();
    let name = if span.name.is_empty() {
        "(unnamed)".to_string()
    } else {
        span.name.clone()
    };
    Some(Span {
        trace_id,
        id,
        parent_id: hex_encode(&span.parent_span_id),
        name,
        service: svc.to_string(),
        scope: scope.to_string(),
        start,
        duration: (end - start).max(0.0),
        outcome,
        attributes: kv_map(&span.attributes),
    })
}

fn decode_logs(payload: &[u8]) -> Result<Vec<LogEntry>, String> {
    let req = ExportLogsServiceRequest::decode(payload)
        .map_err(|e| format!("invalid otlp.logs protobuf: {e}"))?;
    let mut logs = Vec::new();
    for resource_logs in &req.resource_logs {
        let svc = service_name(resource_logs.resource.as_ref());
        for scope_logs in &resource_logs.scope_logs {
            for record in &scope_logs.log_records {
                logs.push(decode_log_record(record, &svc));
            }
        }
    }
    Ok(logs)
}

fn decode_log_record(
    record: &opentelemetry_proto::tonic::logs::v1::LogRecord,
    svc: &str,
) -> LogEntry {
    let body = any_value_to_json(record.body.as_ref());
    let msg = match body {
        Value::String(s) => s,
        other => other.to_string(),
    };
    let time_ns = if record.time_unix_nano != 0 {
        record.time_unix_nano
    } else {
        record.observed_time_unix_nano
    };
    let severity = if !record.severity_text.is_empty() {
        record.severity_text.clone()
    } else if record.severity_number != 0 {
        record.severity_number.to_string()
    } else {
        String::new()
    };
    LogEntry {
        id: Uuid::new_v4().to_string(),
        time: nanos_to_millis(time_ns),
        service: svc.to_string(),
        severity,
        msg,
        trace_id: hex_encode(&record.trace_id),
        attributes: kv_map(&record.attributes),
    }
}

fn number_value_to_json(val: Option<&NumberValue>) -> Option<Value> {
    match val {
        Some(NumberValue::AsDouble(d)) => serde_json::Number::from_f64(*d).map(Value::Number),
        Some(NumberValue::AsInt(i)) => Some(Value::String(i.to_string())),
        None => None,
    }
}

fn decode_metrics(payload: &[u8]) -> Result<Vec<Metric>, String> {
    let req = ExportMetricsServiceRequest::decode(payload)
        .map_err(|e| format!("invalid otlp.metrics protobuf: {e}"))?;
    let mut metrics = Vec::new();
    for resource_metrics in &req.resource_metrics {
        let svc = service_name(resource_metrics.resource.as_ref());
        for scope_metrics in &resource_metrics.scope_metrics {
            let scope = scope_metrics
                .scope
                .as_ref()
                .map(|s| s.name.clone())
                .unwrap_or_default();
            for metric in &scope_metrics.metrics {
                decode_metric(metric, &svc, &scope, &mut metrics);
            }
        }
    }
    Ok(metrics)
}

fn decode_metric(
    metric: &opentelemetry_proto::tonic::metrics::v1::Metric,
    svc: &str,
    scope: &str,
    out: &mut Vec<Metric>,
) {
    let name = if metric.name.is_empty() {
        "(unnamed)".to_string()
    } else {
        metric.name.clone()
    };
    let unit = metric.unit.clone();
    match metric.data.as_ref() {
        Some(MetricData::Gauge(g)) => {
            for pt in &g.data_points {
                let attrs = kv_map(&pt.attributes);
                out.push(Metric {
                    id: metric_id(svc, scope, &name, "gauge", &unit, &attrs),
                    service: svc.to_string(),
                    name: name.clone(),
                    kind: "gauge".to_string(),
                    unit: unit.clone(),
                    attributes: attrs,
                    time: nanos_to_millis(pt.time_unix_nano),
                    value: number_value_to_json(pt.value.as_ref()),
                    count: None,
                    sum: None,
                    min: None,
                    max: None,
                    temporality: None,
                });
            }
        },
        Some(MetricData::Sum(s)) => {
            for pt in &s.data_points {
                let attrs = kv_map(&pt.attributes);
                out.push(Metric {
                    id: metric_id(svc, scope, &name, "sum", &unit, &attrs),
                    service: svc.to_string(),
                    name: name.clone(),
                    kind: "sum".to_string(),
                    unit: unit.clone(),
                    attributes: attrs,
                    time: nanos_to_millis(pt.time_unix_nano),
                    value: number_value_to_json(pt.value.as_ref()),
                    count: None,
                    sum: None,
                    min: None,
                    max: None,
                    temporality: Some(s.aggregation_temporality),
                });
            }
        },
        Some(MetricData::Histogram(h)) => {
            for pt in &h.data_points {
                let attrs = kv_map(&pt.attributes);
                out.push(Metric {
                    id: metric_id(svc, scope, &name, "histogram", &unit, &attrs),
                    service: svc.to_string(),
                    name: name.clone(),
                    kind: "histogram".to_string(),
                    unit: unit.clone(),
                    attributes: attrs,
                    time: nanos_to_millis(pt.time_unix_nano),
                    value: None,
                    count: Some(pt.count),
                    sum: pt.sum,
                    min: pt.min,
                    max: pt.max,
                    temporality: Some(h.aggregation_temporality),
                });
            }
        },
        Some(MetricData::ExponentialHistogram(h)) => {
            for pt in &h.data_points {
                let attrs = kv_map(&pt.attributes);
                out.push(Metric {
                    id: metric_id(svc, scope, &name, "exponentialHistogram", &unit, &attrs),
                    service: svc.to_string(),
                    name: name.clone(),
                    kind: "exponentialHistogram".to_string(),
                    unit: unit.clone(),
                    attributes: attrs,
                    time: nanos_to_millis(pt.time_unix_nano),
                    value: None,
                    count: Some(pt.count),
                    sum: pt.sum,
                    min: pt.min,
                    max: pt.max,
                    temporality: Some(h.aggregation_temporality),
                });
            }
        },
        Some(MetricData::Summary(s)) => {
            for pt in &s.data_points {
                let attrs = kv_map(&pt.attributes);
                out.push(Metric {
                    id: metric_id(svc, scope, &name, "summary", &unit, &attrs),
                    service: svc.to_string(),
                    name: name.clone(),
                    kind: "summary".to_string(),
                    unit: unit.clone(),
                    attributes: attrs,
                    time: nanos_to_millis(pt.time_unix_nano),
                    value: None,
                    count: Some(pt.count),
                    sum: Some(pt.sum),
                    min: None,
                    max: None,
                    temporality: None,
                });
            }
        },
        None => {},
    }
}

fn metric_id(
    service: &str,
    scope: &str,
    name: &str,
    kind: &str,
    unit: &str,
    attrs: &BTreeMap<String, Value>,
) -> String {
    serde_json::json!([service, scope, name, kind, unit, attrs]).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::{
        common::v1::{ArrayValue, InstrumentationScope, KeyValueList},
        logs::v1::{LogRecord, ResourceLogs, ScopeLogs},
        metrics::v1::{
            ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram,
            HistogramDataPoint, Metric as ProtoMetric, NumberDataPoint, ResourceMetrics,
            ScopeMetrics, Sum, Summary, SummaryDataPoint,
        },
        trace::v1::{ResourceSpans, ScopeSpans, Span as ProtoSpan, Status},
    };

    fn kv(key: &str, val: ProtoValue) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue { value: Some(val) }),
            ..Default::default()
        }
    }

    fn resource(service: &str) -> Option<Resource> {
        Some(Resource {
            attributes: vec![kv(
                "service.name",
                ProtoValue::StringValue(service.to_string()),
            )],
            ..Default::default()
        })
    }

    #[test]
    fn decodes_heartbeat_and_rejects_malformed() {
        let payload =
            br#"{"name":"otel-relay","forwarded":12,"rejected":1,"dropped":0,"uptime_ms":5000}"#;
        let DecodedMessage::Heartbeat(hb) = decode("sidecar.heartbeat", payload).unwrap().unwrap()
        else {
            panic!("expected heartbeat");
        };
        assert_eq!(hb.name, "otel-relay");
        assert_eq!(hb.forwarded, 12);
        assert_eq!(hb.rejected, 1);
        assert_eq!(hb.dropped, 0);

        assert!(decode("sidecar.heartbeat", b"not-json").is_err());
        assert!(decode("unknown.topic", b"anything").unwrap().is_none());
    }

    #[test]
    fn decodes_traces_all_attribute_types_statuses_and_filters_invalid_ids() {
        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: resource("agent-svc"),
                scope_spans: vec![ScopeSpans {
                    scope: Some(InstrumentationScope {
                        name: "spec-ai-core".to_string(),
                        ..Default::default()
                    }),
                    spans: vec![
                        // Invalid trace_id length -> skipped
                        ProtoSpan {
                            trace_id: vec![1, 2, 3],
                            span_id: vec![0x11; 8],
                            name: "ignored".to_string(),
                            ..Default::default()
                        },
                        ProtoSpan {
                            trace_id: vec![0xaa; 16],
                            span_id: vec![0xbb; 8],
                            parent_span_id: vec![0xcc; 8],
                            name: String::new(),
                            start_time_unix_nano: 2_000_000_000,
                            end_time_unix_nano: 2_050_500_000,
                            status: Some(Status {
                                code: 2,
                                ..Default::default()
                            }),
                            attributes: vec![
                                kv("s", ProtoValue::StringValue("hi".into())),
                                kv("b", ProtoValue::BoolValue(true)),
                                kv("i", ProtoValue::IntValue(42)),
                                kv("d", ProtoValue::DoubleValue(3.5)),
                                kv("bytes", ProtoValue::BytesValue(vec![0xde, 0xad])),
                                kv(
                                    "arr",
                                    ProtoValue::ArrayValue(ArrayValue {
                                        values: vec![AnyValue {
                                            value: Some(ProtoValue::IntValue(7)),
                                        }],
                                    }),
                                ),
                                kv(
                                    "kv",
                                    ProtoValue::KvlistValue(KeyValueList {
                                        values: vec![kv("nested", ProtoValue::BoolValue(false))],
                                    }),
                                ),
                            ],
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let mut buf = Vec::new();
        req.encode(&mut buf).unwrap();
        let DecodedMessage::Traces(spans) = decode("otlp.traces", &buf).unwrap().unwrap() else {
            panic!("expected traces");
        };
        assert_eq!(spans.len(), 1);
        let s = &spans[0];
        assert_eq!(s.name, "(unnamed)");
        assert_eq!(s.service, "agent-svc");
        assert_eq!(s.scope, "spec-ai-core");
        assert_eq!(s.parent_id, "cccccccccccccccc");
        assert_eq!(s.outcome, "error");
        assert!((s.duration - 50.5).abs() < 0.01);
        assert_eq!(s.attributes["s"], serde_json::json!("hi"));
        assert_eq!(s.attributes["b"], serde_json::json!(true));
        assert_eq!(s.attributes["i"], serde_json::json!("42"));
        assert_eq!(s.attributes["d"], serde_json::json!(3.5));
        assert_eq!(s.attributes["bytes"], serde_json::json!("dead"));
        assert_eq!(s.attributes["arr"], serde_json::json!(["7"]));
        assert_eq!(s.attributes["kv"], serde_json::json!({"nested": false}));

        assert!(decode("otlp.traces", b"\xff\xff\xff").is_err());
    }

    #[test]
    fn decodes_logs_with_fallback_timestamp_and_severity() {
        let req = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: resource("log-svc"),
                scope_logs: vec![ScopeLogs {
                    log_records: vec![
                        LogRecord {
                            time_unix_nano: 0,
                            observed_time_unix_nano: 1_500_000_000,
                            severity_text: String::new(),
                            severity_number: 17,
                            body: Some(AnyValue {
                                value: Some(ProtoValue::StringValue("disk full".into())),
                            }),
                            trace_id: vec![0x01; 16],
                            ..Default::default()
                        },
                        LogRecord {
                            time_unix_nano: 2_000_000_000,
                            severity_text: "INFO".into(),
                            body: Some(AnyValue {
                                value: Some(ProtoValue::IntValue(99)),
                            }),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let mut buf = Vec::new();
        req.encode(&mut buf).unwrap();
        let DecodedMessage::Logs(logs) = decode("otlp.logs", &buf).unwrap().unwrap() else {
            panic!("expected logs");
        };
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].service, "log-svc");
        assert_eq!(logs[0].severity, "17");
        assert_eq!(logs[0].msg, "disk full");
        assert!((logs[0].time - 1500.0).abs() < 0.01);
        assert_eq!(logs[0].trace_id.len(), 32);
        assert_eq!(logs[1].severity, "INFO");
        assert_eq!(logs[1].msg, "99");
    }

    #[test]
    fn decodes_all_metric_kinds() {
        let req = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: resource("metric-svc"),
                scope_metrics: vec![ScopeMetrics {
                    scope: Some(InstrumentationScope {
                        name: "meter".into(),
                        ..Default::default()
                    }),
                    metrics: vec![
                        ProtoMetric {
                            name: "cpu".into(),
                            unit: "%".into(),
                            data: Some(MetricData::Gauge(Gauge {
                                data_points: vec![NumberDataPoint {
                                    value: Some(NumberValue::AsDouble(42.5)),
                                    ..Default::default()
                                }],
                            })),
                            ..Default::default()
                        },
                        ProtoMetric {
                            name: "tokens".into(),
                            unit: "1".into(),
                            data: Some(MetricData::Sum(Sum {
                                aggregation_temporality: 2,
                                data_points: vec![NumberDataPoint {
                                    value: Some(NumberValue::AsInt(1000)),
                                    ..Default::default()
                                }],
                                ..Default::default()
                            })),
                            ..Default::default()
                        },
                        ProtoMetric {
                            name: "latency".into(),
                            unit: "ms".into(),
                            data: Some(MetricData::Histogram(Histogram {
                                aggregation_temporality: 1,
                                data_points: vec![HistogramDataPoint {
                                    count: 5,
                                    sum: Some(125.0),
                                    min: Some(10.0),
                                    max: Some(40.0),
                                    ..Default::default()
                                }],
                            })),
                            ..Default::default()
                        },
                        ProtoMetric {
                            name: "exp_lat".into(),
                            data: Some(MetricData::ExponentialHistogram(ExponentialHistogram {
                                aggregation_temporality: 1,
                                data_points: vec![ExponentialHistogramDataPoint {
                                    count: 3,
                                    sum: Some(9.0),
                                    ..Default::default()
                                }],
                            })),
                            ..Default::default()
                        },
                        ProtoMetric {
                            name: "summary_m".into(),
                            data: Some(MetricData::Summary(Summary {
                                data_points: vec![SummaryDataPoint {
                                    count: 4,
                                    sum: 16.0,
                                    ..Default::default()
                                }],
                            })),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let mut buf = Vec::new();
        req.encode(&mut buf).unwrap();
        let DecodedMessage::Metrics(metrics) = decode("otlp.metrics", &buf).unwrap().unwrap()
        else {
            panic!("expected metrics");
        };
        assert_eq!(metrics.len(), 5);
        assert_eq!(metrics[0].kind, "gauge");
        assert_eq!(metrics[0].value, Some(serde_json::json!(42.5)));
        assert_eq!(metrics[1].kind, "sum");
        assert_eq!(metrics[1].value, Some(serde_json::json!("1000")));
        assert_eq!(metrics[1].temporality, Some(2));
        assert_eq!(metrics[2].kind, "histogram");
        assert_eq!(metrics[2].count, Some(5));
        assert_eq!(metrics[2].sum, Some(125.0));
        assert_eq!(metrics[3].kind, "exponentialHistogram");
        assert_eq!(metrics[4].kind, "summary");
        assert_eq!(metrics[4].sum, Some(16.0));
    }
}
