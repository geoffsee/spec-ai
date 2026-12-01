import type { Span, Trace } from './types.ts';

export function mergeTraces(previous: Trace[], incoming: Span[]): Trace[] {
  const traces = new Map([...previous].reverse().map(trace => [trace.id, trace]));
  for (const span of incoming) {
    const old = traces.get(span.traceId);
    const spans = new Map((old?.spans || []).map(s => [s.id, s]));
    spans.set(span.id, span);
    const sorted = [...spans.values()].sort((a, b) => a.start - b.start).slice(-1000);
    traces.delete(span.traceId);
    traces.set(span.traceId, {
      id: span.traceId, service: sorted[0].service,
      start: Math.min(...sorted.map(s => s.start)),
      end: Math.max(...sorted.map(s => s.start + s.duration)), spans: sorted,
    });
  }
  return [...traces.values()].reverse().slice(0, 200);
}

export function mergeMetrics<T extends { id: string }>(previous: T[], incoming: T[]): T[] {
  const metrics = new Map(previous.map(metric => [metric.id, metric]));
  for (const metric of incoming) {
    metrics.delete(metric.id);
    metrics.set(metric.id, metric);
  }
  return [...metrics.values()].slice(-200);
}
