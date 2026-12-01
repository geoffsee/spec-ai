import type { Span, Trace } from './types.ts';

// Use exported parent IDs, never timestamp proximity, to associate concurrent calls.
export default function AgentTurn({trace}: { trace: Trace | undefined }) {
  if (!trace) return null;
  const byId=new Map(trace.spans.map(s=>[s.id,s]));
  function request(s: Span | undefined): Span | null {const visited=new Set<string>();while(s && !visited.has(s.id)){if(s.name==='agent.tool.request')return s;visited.add(s.id);s=byId.get(s.parentId ?? '');}return null;}
  const relevant=trace.spans.filter(s=>['agent.tool.request','agent.tool.approval','policy.check','tool.execute','agent.turn.outcome'].includes(s.name ?? ''));
  if(!relevant.length)return null;
  return <section><strong>Agent decisions · selected trace</strong><ol>{relevant.map(s=>{const a=s.attributes??{}, parent=request(s);return <li key={s.id}>{s.name} · {String(a.tool_name??parent?.attributes?.tool_name??a.policy_action??'turn')}{parent && ` · call ${parent.attributes?.tool_call_id}`}{Boolean(a.run_id) && ` · ${a.run_id}`}{Boolean(a.result) && ` · result: ${a.result}`}{Boolean(a.decision) && ` · ${a.decision}`}{a.approved!==undefined && ` · ${a.approved?'approved':'denied'}`}{Boolean(a.finish_reason) && ` · ${a.finish_reason}`}{a.next_action_recommended!==undefined && ` · next action ${a.next_action_recommended?'recommended':'not recommended'}`}</li>;})}</ol></section>;
}
