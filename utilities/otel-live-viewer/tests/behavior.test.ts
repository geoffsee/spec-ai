import { test, expect } from 'bun:test';
import { compare, validate, fixture } from '../src/behavior.ts';
const tick = (tick: number) => ({tick, input: {x:1}, expected:'go', observed:'go', confidence:1, reward:1, evidence:{trace:'a'}});
const base = {scenario:'maze', run_id:'one', initial_state:{}, config:{seed:1}, ticks:[tick(0), tick(2), tick(4)]};
const next = structuredClone(base);
next.config.seed = 2;
next.ticks[1].observed = 'stop';
next.ticks[1].input.x = 2;
test('aligns tick IDs and identifies independent comparability and behavior changes', () => {
  const diff = compare(base,next);
  expect(diff.divergence).toBe(2); expect(diff.mismatch).toBe(2);
  expect(diff.config[0].path).toBe('/seed'); expect(diff.warnings).toContain('Tick 2: input differs');
  expect(compare(base,{...next,ticks:[next.ticks[1]]}).divergence).toBe(0);
});
test('exports unchanged prefix and explicitly chosen expectation without mutating capture', () => {
  expect(fixture(next,2,'wait')).toEqual({...next,ticks:[next.ticks[0],{...next.ticks[1],expected:'wait'}]});
  expect(next.ticks[1].expected).toBe('go'); expect(() => fixture(next,9,'wait')).toThrow();
});
test('rejects malformed captures and duplicate ticks', () => {
  expect(validate(base)).toBe(base); expect(() => validate({...base,ticks:[tick(1),tick(1)]})).toThrow();
  expect(() => validate({...base,ticks:[{tick:0}]})).toThrow();
});
