import { readdir, stat, readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { validate } from '../src/behavior.ts';
import type { CaptureEvent } from '../src/types.ts';

// Only read explicitly opted-in experiment artifacts, never arbitrary workspace JSON.
export function captureFeed(dir: string, publish: (event: CaptureEvent) => void) {
  const seen = new Map<string, string>(); let latest: CaptureEvent | null = null, busy = false;
  return { latest: () => latest, async scan() {
    if (busy) return;
    busy = true;
    try {
      const files = (await readdir(dir,{withFileTypes:true})).filter(f=>f.isFile() && f.name.endsWith('.behavior.json'));
      const entries = await Promise.all(files.map(async f=>({name:f.name,info:await stat(join(dir,f.name))})));
      for (const {name,info} of entries.sort((a,b)=>a.info.mtimeMs-b.info.mtimeMs)) {
        const key=`${info.mtimeMs}:${info.size}`;
        if (info.size>8*1024*1024 || seen.get(name)===key) continue;
        let data;
        try { data=validate(JSON.parse(await readFile(join(dir,name),'utf8'))); } catch { continue; }
        seen.set(name,key); latest={kind:'behavior_capture',data}; publish(latest);
      }
      const names=new Set(files.map(f=>f.name)); for(const name of seen.keys()) if(!names.has(name)) seen.delete(name);
    } finally { busy=false; }
  }};
}
