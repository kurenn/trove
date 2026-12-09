/* viewerWorker.ts — parses a mesh file (STL / OBJ / 3MF) off the main thread for
   the 3D viewer, so a big file can't freeze the window. One worker per load; the
   caller terminates it when done or when the viewer closes, freeing its memory. */

import { parseMesh } from "./meshParse";

const ctx = self as unknown as Worker;

ctx.onmessage = async (e: MessageEvent<{ ext: string; buffer: ArrayBuffer }>) => {
  try {
    const mesh = await parseMesh(e.data.ext, e.data.buffer);
    if (!mesh) { ctx.postMessage({ ok: true, empty: true }); return; }
    const transfer = [mesh.position.buffer, mesh.normal?.buffer, mesh.index?.buffer].filter(Boolean) as ArrayBuffer[];
    ctx.postMessage({ ok: true, ...mesh }, transfer);
  } catch (err) {
    ctx.postMessage({ ok: false, error: err instanceof Error ? err.message : String(err) });
  }
};
