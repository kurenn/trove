/* threemfWorker.ts — runs parse3MF off the main thread so a big slicer project
   can't freeze the window. One worker per load; the caller terminates it when done
   or when the viewer closes, which also frees its memory. */

import { parse3MF } from "./threemf";

const ctx = self as unknown as Worker;

ctx.onmessage = (e: MessageEvent<{ buffer: ArrayBuffer }>) => {
  try {
    const mesh = parse3MF(new Uint8Array(e.data.buffer));
    if (!mesh) { ctx.postMessage({ ok: true, empty: true }); return; }
    ctx.postMessage({ ok: true, ...mesh }, [mesh.position.buffer, mesh.normal.buffer, mesh.index.buffer]);
  } catch (err) {
    ctx.postMessage({ ok: false, error: err instanceof Error ? err.message : String(err) });
  }
};
