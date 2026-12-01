export type AttributeValue = string | number | boolean | null | undefined
  | AttributeValue[] | { [key: string]: AttributeValue };
export type Attributes = Record<string, AttributeValue>;

export interface Span {
  traceId: string;
  id: string;
  parentId: string;
  name: string;
  service: string;
  scope: string;
  start: number;
  duration: number;
  outcome: 'error' | 'success' | 'unset' | 'cancelled';
  attributes: Attributes;
}

export interface Trace {
  id: string;
  service: string;
  start: number;
  end: number;
  spans: Span[];
}

export interface Log {
  id: string;
  time: number;
  service: string;
  severity: string | number;
  msg: string | undefined;
  traceId: string;
  attributes: Attributes;
}

export type MetricKind = 'gauge' | 'sum' | 'histogram' | 'exponentialHistogram' | 'summary';
export interface Metric {
  id: string;
  service: string;
  name: string;
  kind: MetricKind;
  unit: string;
  attributes: Attributes;
  time: number;
  value?: number | string;
  count?: number | string;
  sum?: number;
  min?: number;
  max?: number;
  temporality?: number;
}

export interface Heartbeat {
  forwarded?: number | string;
  dropped?: number | string;
}
export interface RelayStatus {
  connected: boolean;
  endpoint?: string;
  heartbeat?: Heartbeat | null;
  malformed?: number;
}

export interface BehaviorTick {
  tick: number;
  input: unknown;
  observed: unknown;
  expected: unknown;
  reward: unknown;
  confidence: unknown;
  evidence: unknown;
  [key: string]: unknown;
}
export interface BehaviorCapture {
  scenario: unknown;
  run_id: unknown;
  config: Record<string, unknown>;
  initial_state?: unknown;
  ticks: BehaviorTick[];
  [key: string]: unknown;
}

export type CaptureEvent = { kind: 'behavior_capture'; data: BehaviorCapture };
export type TelemetryEvent =
  | { kind: 'traces'; data: Span[] }
  | { kind: 'metrics'; data: Metric[] }
  | { kind: 'logs'; data: Log[] }
  | { kind: 'heartbeat'; data: Heartbeat };
export type ViewerEvent = TelemetryEvent | CaptureEvent | { kind: 'status'; data: RelayStatus };
