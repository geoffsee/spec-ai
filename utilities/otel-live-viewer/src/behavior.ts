import type { BehaviorCapture, BehaviorTick } from './types.ts';

const record = (x: unknown): x is Record<string, unknown> => x !== null && typeof x === 'object' && !Array.isArray(x);
export function validate(c: unknown): BehaviorCapture {
  if (!record(c) || !c.scenario || !c.run_id || !record(c.config) || !Array.isArray(c.ticks)) throw Error('Not a behavior capture');
  let last = -1;
  for (const t of c.ticks) {
    if (!record(t) || typeof t.tick !== 'number' || !Number.isSafeInteger(t.tick) || t.tick <= last || !['input','observed','expected','reward','confidence','evidence'].every(k => Object.hasOwn(t,k))) throw Error('Invalid or unordered tick');
    last = t.tick;
  }
  // Only fields checked above are typed; recorded evidence remains unknown.
  return c as BehaviorCapture;
}
interface Change { path: string; baseline: unknown; candidate: unknown }
function changes(a: unknown,b: unknown,path=''): Change[] {
  if (Object.is(a,b)) return [];
  if ((record(a)&&record(b)) || (Array.isArray(a)&&Array.isArray(b))) return [...new Set([...Object.keys(a),...Object.keys(b)])].sort().flatMap(k => changes(Reflect.get(a,k),Reflect.get(b,k),`${path}/${k}`));
  return [{path,baseline:a,candidate:b}];
}
export function compare(base: BehaviorCapture | null,candidate: BehaviorCapture) {
  const rows = new Map<number, { base?: BehaviorTick; candidate?: BehaviorTick }>(), warnings: string[] = [];
  for (const t of base?.ticks ?? []) rows.set(t.tick,{base:t});
  for (const t of candidate.ticks) rows.set(t.tick,{...rows.get(t.tick),candidate:t});
  const config = base ? changes(base.config,candidate.config).filter(d=>!d.path.startsWith('/output_dir')) : [];
  if (base) for (const [name,a,b] of [['scenario',base.scenario,candidate.scenario],['seed',base.config.seed,candidate.config.seed],['initial state',base.initial_state,candidate.initial_state]]) if (changes(a,b).length) warnings.push(`${name} differs`);
  let divergence: number | null=null, mismatch: number | null=null, confidenceChange: number | null=null;
  const ticks=[...rows.keys()].sort((a,b)=>a-b);
  for (const i of ticks) {
    const {base:a,candidate:b}=rows.get(i)!;
    if (base && (!a || !b)) warnings.push(`Tick ${i}: missing from one run`);
    if (a && b) for (const k of ['input','reward','expected']) if (changes(a[k],b[k]).length) warnings.push(`Tick ${i}: ${k} differs`);
    if (base && divergence===null && (!a || !b || a.observed!==b.observed)) divergence=i;
    if (a && b && confidenceChange===null && a.confidence!==b.confidence) confidenceChange=i;
    if (b && mismatch===null && b.expected!=null && b.observed!=null && b.expected!==b.observed) mismatch=i;
  }
  return {config,warnings,divergence,mismatch,confidenceChange,rows,ticks};
}
export function fixture(c: BehaviorCapture,tick: number,expected: unknown): BehaviorCapture {
  const i=c.ticks.findIndex(t=>t.tick===tick);
  if (i<0 || expected==null) throw Error('Select a tick and confirm an expectation');
  return {...c,ticks:[...c.ticks.slice(0,i),{...c.ticks[i],expected}]};
}
