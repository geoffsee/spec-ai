import { useEffect, useMemo, useRef, useState } from 'react';
import Behavior from './Behavior.tsx';
import AgentTurn from './AgentTurn.tsx';
import { mergeTraces, mergeMetrics } from './state.ts';
import type { BehaviorCapture, Log, Metric, RelayStatus, Trace, ViewerEvent } from './types.ts';

function metricValue(value: number | string | undefined) {
  return typeof value === 'number' ? value.toLocaleString(undefined, { maximumSignificantDigits: 6 }) : value;
}

export default function App() {
  const [capture, setCapture] = useState<BehaviorCapture | null>(null);
  const [running, setRunning] = useState(true);
  const [traces, setTraces] = useState<Trace[]>([]);
  const [selected, setSelected] = useState<string | null>(null);
  const [serviceFilter, setServiceFilter] = useState('all');
  const [logs, setLogs] = useState<Log[]>([]);
  const [metrics, setMetrics] = useState<Metric[]>([]);
  const [status, setStatus] = useState<RelayStatus>({ connected: false });
  const [bridgeConnected, setBridgeConnected] = useState(false);
  const runningRef = useRef(running);
  runningRef.current = running;

  useEffect(() => {
    const stream = new EventSource('/events');
    stream.onopen = () => setBridgeConnected(true);
    stream.onerror = () => { setBridgeConnected(false); setStatus({ connected: false }); };
    stream.onmessage = message => {
      const event = JSON.parse(message.data) as ViewerEvent;
      if (event.kind === 'status') { setStatus(event.data); return; }
      if (!runningRef.current) return;
      if (event.kind === 'behavior_capture') setCapture(event.data);
      if (event.kind === 'traces') setTraces(prev => mergeTraces(prev, event.data));
      if (event.kind === 'logs') setLogs(prev => [...event.data.reverse(), ...prev].slice(0, 80));
      if (event.kind === 'metrics') setMetrics(prev => mergeMetrics(prev, event.data));
    };
    return () => stream.close();
  }, []);

  const services = [...new Set([
    ...traces.flatMap(t => t.spans.map(s => s.service)), ...logs.map(l => l.service), ...metrics.map(m => m.service),
  ])].sort();
  const filtered = serviceFilter === 'all' ? traces : traces.filter(t => t.spans.some(s => s.service === serviceFilter));
  const active = filtered.find(t => t.id === selected) || filtered[0];

  const maxDur = useMemo(() => Math.max(0.001, active ? active.end - active.start : 1), [active]);
  const filteredMetrics = metrics.filter(m => serviceFilter === 'all' || m.service === serviceFilter);
  const filteredLogs = logs.filter(l => serviceFilter === 'all' || l.service === serviceFilter);

  return (
    <div className="app">
      <header>
        <div>
          <h1>OTel Live Viewer</h1>
          <div className="stat">
            <span className="badge">{traces.length} traces</span>
            <span className="badge">{logs.length} logs</span>
            <span className="badge">{metrics.length} metric series</span>
            <span className="badge" style={{ color: status.connected ? 'var(--green)' : 'var(--amber)' }}>
              {!bridgeConnected ? 'bridge disconnected' : status.connected ? 'relay connected' : 'waiting for relay'}
            </span>
            {status.heartbeat && <span className="badge">{status.heartbeat.forwarded} forwarded · {status.heartbeat.dropped} dropped</span>}
            {running ? <span className="badge" style={{ color: 'var(--green)' }}>streaming</span> : <span className="badge">paused</span>}
          </div>
        </div>
        <div className="toolbar">
          {['all', ...services].map(s => (
            <button key={s} className={serviceFilter === s ? 'active' : ''} onClick={() => setServiceFilter(s)}>{s}</button>
          ))}
          <button onClick={() => setRunning(r => !r)}>{running ? 'Pause' : 'Resume'}</button>
          <button onClick={() => { setTraces([]); setLogs([]); setMetrics([]); setSelected(null); setServiceFilter('all'); }}>Clear</button>
        </div>
      </header>

      <Behavior live={capture} />
      <div className="grid">
        <div className="panel">
          <strong>Traces</strong>
          {!filtered.length && <p style={{ color: 'var(--muted)' }}>Waiting for live spans.</p>}
          {filtered.map(t => (
            <button key={t.id} className="trace" onClick={() => setSelected(t.id)}>
              <div>{t.service}</div>
              <div style={{ color: 'var(--muted)', fontSize: 12 }}>{t.spans.length} spans · {(t.end - t.start).toFixed(2)}ms</div>
            </button>
          ))}
        </div>

        <div className="panel">
          <AgentTurn trace={active} />
          <strong>Span waterfall{active ? ` — ${active.service}` : ''}</strong>
          {active && active.spans.map(s => {
            const left = ((s.start - active.spans[0].start) / maxDur) * 100;
            const width = Math.max(2, (s.duration / maxDur) * 100);
            return (
              <div className="span-row" key={s.id}>
                <div title={`${s.service}: ${s.name}`} style={{ fontSize: 12, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>{s.name}</div>
                <div className="bar-wrap">
                  <div className="bar" style={{ marginLeft: `${left}%`, width: `${width}%`, background: s.outcome === 'error' ? 'var(--red)' : s.outcome === 'cancelled' ? 'var(--amber)' : 'var(--accent)' }} />
                </div>
                <div style={{ fontSize: 12, textAlign: 'right', color: 'var(--muted)' }}>{s.duration.toFixed(2)}ms</div>
              </div>
            );
          })}

          <div style={{ marginTop: 16 }}>
            <strong>Metrics</strong>
            <div className="metrics">
              {filteredMetrics.map(m => (
                <div className="metric" key={m.id} title={JSON.stringify(m.attributes)}>
                  <div style={{ fontSize: 12 }}>{m.name}</div>
                  <div style={{ fontSize: 12, color: 'var(--muted)' }}>{m.service} · {m.kind}</div>
                  <div style={{ fontSize: 12, textAlign: 'right' }}>
                    {m.value !== undefined ? `${metricValue(m.value)} ${m.unit}` : `count ${m.count ?? 0}${m.sum !== undefined ? `, sum ${metricValue(m.sum)} ${m.unit}` : ''}`}
                  </div>
                </div>
              ))}
            </div>
          </div>

          <div style={{ marginTop: 16 }}>
            <strong>Logs</strong>
            <div className="logs">
              {filteredLogs.slice(0, 25).map(l => (
                <div className="log" key={l.id}>
                  <span style={{ color: 'var(--muted)' }}>{new Date(l.time).toLocaleTimeString()} {l.severity}</span>{' '}
                  <span style={{ color: 'var(--accent)' }}>{l.service}</span>{' '}
                  {l.msg}
                </div>
              ))}
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
