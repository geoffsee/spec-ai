import protobuf from 'protobufjs';
import { readFileSync } from 'node:fs';
import type { Attributes, AttributeValue, Heartbeat, Log, Metric, MetricKind, Span, TelemetryEvent } from '../src/types.ts';

// protobufjs projects the validated wire schema into these plain objects.
interface AnyValue {
  stringValue?: string;
  boolValue?: boolean;
  intValue?: string;
  doubleValue?: number;
  arrayValue?: { values?: AnyValue[] };
  kvlistValue?: { values?: KeyValue[] };
  bytesValue?: string;
}
interface KeyValue { key: string; value?: AnyValue }
interface Resource { attributes?: KeyValue[] }
interface WireSpan {
  traceId?: string; spanId?: string; parentSpanId?: string; name?: string;
  startTimeUnixNano?: string; endTimeUnixNano?: string;
  status?: { code?: number }; attributes?: KeyValue[];
}
interface WireLog {
  body?: AnyValue; timeUnixNano?: string; observedTimeUnixNano?: string;
  severityText?: string; severityNumber?: number; traceId?: string; attributes?: KeyValue[];
}
interface Point {
  attributes?: KeyValue[]; timeUnixNano?: string; asDouble?: number; asInt?: string;
  count?: string; sum?: number; min?: number; max?: number;
}
interface Aggregation { dataPoints?: Point[]; aggregationTemporality?: number }
type WireMetric = Partial<Record<MetricKind, Aggregation>> & { name?: string; unit?: string };
interface Scope {
  scope?: { name?: string }; spans?: WireSpan[]; logRecords?: WireLog[]; metrics?: WireMetric[];
}
interface OtlpRequest {
  resourceSpans?: { resource?: Resource; scopeSpans?: Scope[] }[];
  resourceLogs?: { resource?: Resource; scopeLogs?: Scope[] }[];
  resourceMetrics?: { resource?: Resource; scopeMetrics?: Scope[] }[];
}

const root = protobuf.parse(readFileSync(new URL('./otlp.proto', import.meta.url), 'utf8')).root;
export const requestTypes = Object.fromEntries(['traces', 'metrics', 'logs'].map((signal, i) =>
  [signal, root.lookupType(['ExportTraceServiceRequest', 'ExportMetricsServiceRequest', 'ExportLogsServiceRequest'][i])]));

function value(v: AnyValue = {}): AttributeValue {
  if ('stringValue' in v) return v.stringValue;
  if ('boolValue' in v) return v.boolValue;
  if ('intValue' in v) return v.intValue; // Preserve 64-bit integers as strings.
  if ('doubleValue' in v) return v.doubleValue;
  if (v.arrayValue) return (v.arrayValue.values || []).map(value);
  if (v.kvlistValue) return attributes(v.kvlistValue.values);
  if (v.bytesValue) return v.bytesValue;
  return null;
}
function attributes(list: KeyValue[] = []): Attributes { return Object.fromEntries(list.map(kv => [kv.key, value(kv.value)])); }
function service(resource: Resource | undefined) { return String(attributes(resource?.attributes)['service.name'] ?? 'unknown'); }
function millis(ns = '0') { return Number(BigInt(ns) / 1000n) / 1000; }
function hex(base64 = '') { return Buffer.from(base64, 'base64').toString('hex'); }

export function decode(topic: 'otlp.traces', payload: Uint8Array): Extract<TelemetryEvent, { kind: 'traces' }>;
export function decode(topic: 'otlp.logs', payload: Uint8Array): Extract<TelemetryEvent, { kind: 'logs' }>;
export function decode(topic: 'otlp.metrics', payload: Uint8Array): Extract<TelemetryEvent, { kind: 'metrics' }>;
export function decode(topic: string, payload: Uint8Array): TelemetryEvent | null;
export function decode(topic: string, payload: Uint8Array): TelemetryEvent | null {
  if (topic === 'sidecar.heartbeat') return { kind: 'heartbeat', data: JSON.parse(Buffer.from(payload).toString()) as Heartbeat };
  const signal = topic.slice(5);
  const type = requestTypes[signal];
  if (!type || topic !== `otlp.${signal}`) return null;
  const request = type.toObject(type.decode(payload), { longs: String, bytes: String }) as OtlpRequest;
  if (signal === 'traces') {
    const data: Span[] = [];
    for (const resource of request.resourceSpans || []) {
      for (const scope of resource.scopeSpans || []) {
        for (const span of scope.spans || []) {
          const traceId = hex(span.traceId);
          const id = hex(span.spanId);
          if (traceId.length !== 32 || id.length !== 16) continue;
          const start = millis(span.startTimeUnixNano);
          const end = millis(span.endTimeUnixNano);
          data.push({
            traceId, id, parentId: hex(span.parentSpanId), name: span.name || '(unnamed)',
            service: service(resource.resource), scope: scope.scope?.name || '',
            start, duration: Math.max(0, end - start),
            outcome: span.status?.code === 2 ? 'error' : span.status?.code === 1 ? 'success' : 'unset',
            attributes: attributes(span.attributes),
          });
        }
      }
    }
    return { kind: 'traces', data };
  } else if (signal === 'logs') {
    const data: Log[] = [];
    for (const resource of request.resourceLogs || []) {
      for (const scope of resource.scopeLogs || []) {
        for (const record of scope.logRecords || []) {
          const body = value(record.body);
          data.push({
            id: crypto.randomUUID(), time: millis(record.timeUnixNano || record.observedTimeUnixNano),
            service: service(resource.resource), severity: record.severityText || record.severityNumber || '',
            msg: typeof body === 'string' ? body : JSON.stringify(body),
            traceId: hex(record.traceId), attributes: attributes(record.attributes),
          });
        }
      }
    }
    return { kind: 'logs', data };
  } else {
    const data: Metric[] = [];
    for (const resource of request.resourceMetrics || []) {
      for (const scope of resource.scopeMetrics || []) {
        for (const metric of scope.metrics || []) {
          const kind = (['gauge', 'sum', 'histogram', 'exponentialHistogram', 'summary'] as const).find(k => metric[k]);
          if (!kind) continue;
          const aggregation = metric[kind]!;
          for (const point of aggregation.dataPoints || []) {
            const attrs = attributes(point.attributes);
            const name = metric.name || '(unnamed)';
            const svc = service(resource.resource);
            const labels = Object.entries(attrs).sort(([a], [b]) => a.localeCompare(b));
            data.push({
              id: JSON.stringify([svc, scope.scope?.name, name, kind, metric.unit, labels]),
              service: svc, name, kind, unit: metric.unit || '', attributes: attrs,
              time: millis(point.timeUnixNano),
              value: point.asDouble ?? point.asInt,
              count: point.count, sum: point.sum, min: point.min, max: point.max,
              temporality: aggregation.aggregationTemporality,
            });
          }
        }
      }
    }
    return { kind: 'metrics', data };
  }
}
