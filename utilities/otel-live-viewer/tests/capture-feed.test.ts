import { test, expect } from 'bun:test';
import { mkdtemp, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { captureFeed } from '../server/capture-feed.ts';
import type { CaptureEvent } from '../src/types.ts';

test('publishes a finished capture once and retries a partial write', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'capture-feed-'));
  try {
    const seen: CaptureEvent[] = [];
    const feed = captureFeed(dir, event => seen.push(event));
    const file = join(dir, 'test.behavior.json');
    await writeFile(file, '{');
    await feed.scan();
    expect(seen).toEqual([]);
    const data = {scenario:'sample', run_id:'run', config:{}, ticks:[], initial_state:null};
    await writeFile(file, JSON.stringify(data));
    await feed.scan(); await feed.scan();
    expect(seen).toEqual([{ kind:'behavior_capture', data }]);
    expect(feed.latest()).toEqual(seen[0]);
  } finally { await rm(dir, {recursive:true, force:true}); }
});
