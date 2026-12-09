/* threemf.ts — a small, worker-safe 3MF mesh reader.

   three's ThreeMFLoader needs DOMParser (main thread only) and inflates EVERY zip
   entry, including the G-code and plate pictures a slicer project carries. On a
   several-hundred-MB project that froze the whole window. This reader runs in a
   Web Worker: it inflates only the `.model` parts (natively, via
   DecompressionStream, when the webview has it), scans their XML bytes with a
   hand-rolled tokenizer that parses numbers in place, and returns one indexed mesh
   with build/component transforms applied. It follows production-extension
   component paths (`p:path`), which is how Bambu and Orca store each object in its
   own file. */

import { unzipSync } from "fflate";

/** Thrown when the model parts are too big to parse safely in the webview. */
export const TOO_LARGE = "too large to preview in 3D";

/** Uncompressed XML across all `.model` parts we are willing to read. */
export const MAX_MODEL_XML_BYTES = 400 * 1024 * 1024;

export interface MeshArrays {
  position: Float32Array;
  normal: Float32Array;
  index: Uint32Array;
}

/* ---------- transforms ---------- */

/** 3MF affine transform, as written in the file: m00 m01 m02 m10 m11 m12 m20 m21 m22 m30 m31 m32.
    A point maps as x' = x*m00 + y*m10 + z*m20 + m30 (row-vector convention). */
type Affine = number[];
const IDENTITY: Affine = [1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];

function parseAffine(s: string | undefined): Affine {
  if (!s) return IDENTITY;
  const t = s.trim().split(/\s+/).map(Number);
  return t.length === 12 && t.every(Number.isFinite) ? t : IDENTITY;
}

/** Apply `inner` first, then `outer`. */
function compose(outer: Affine, inner: Affine): Affine {
  const r = new Array<number>(12);
  for (let row = 0; row < 4; row++) {
    const a = row * 3;
    for (let col = 0; col < 3; col++) {
      let v = inner[a] * outer[col] + inner[a + 1] * outer[3 + col] + inner[a + 2] * outer[6 + col];
      if (row === 3) v += outer[9 + col];
      r[a + col] = v;
    }
  }
  return r;
}

/* ---------- growable typed arrays ---------- */

class F32 {
  a = new Float32Array(3 * 1024); n = 0;
  push3(x: number, y: number, z: number) {
    if (this.n + 3 > this.a.length) { const b = new Float32Array(this.a.length * 2); b.set(this.a); this.a = b; }
    this.a[this.n++] = x; this.a[this.n++] = y; this.a[this.n++] = z;
  }
}
class U32 {
  a = new Uint32Array(3 * 1024); n = 0;
  push3(x: number, y: number, z: number) {
    if (this.n + 3 > this.a.length) { const b = new Uint32Array(this.a.length * 2); b.set(this.a); this.a = b; }
    this.a[this.n++] = x; this.a[this.n++] = y; this.a[this.n++] = z;
  }
}

/* ---------- XML tokenizer (bytes in, no strings for the hot path) ---------- */

interface Component { objectId: string; path?: string; transform: Affine }
interface ObjectDef { vertices?: F32; triangles?: U32; components: Component[] }
interface BuildItem { objectId: string; path?: string; transform: Affine }
interface ModelPart { objects: Map<string, ObjectDef>; items: BuildItem[] }

const LT = 60, GT = 62, SLASH = 47, COLON = 58, EQ = 61, QUOTE = 34, APOS = 39;
const isSpace = (c: number) => c === 32 || c === 9 || c === 10 || c === 13;
const POW10 = Array.from({ length: 23 }, (_, i) => 10 ** i);
const utf8 = new TextDecoder();

/** True when b[s..s+word.length) equals the ASCII `word`. */
function eq(b: Uint8Array, s: number, len: number, word: string): boolean {
  if (len !== word.length) return false;
  for (let k = 0; k < len; k++) if (b[s + k] !== word.charCodeAt(k)) return false;
  return true;
}

/** Parse a decimal number in b[s..e). Fast path for plain decimals; parseFloat otherwise. */
function num(b: Uint8Array, s: number, e: number): number {
  let i = s, neg = false;
  if (b[i] === 45) { neg = true; i++; } else if (b[i] === 43) i++;
  let v = 0, frac = 0, digits = 0, seenDot = false;
  for (; i < e; i++) {
    const c = b[i];
    if (c >= 48 && c <= 57) { v = v * 10 + (c - 48); digits++; if (seenDot) frac++; }
    else if (c === 46 && !seenDot) seenDot = true;
    else break;
  }
  if (i < e || digits === 0 || digits > 15 || frac >= POW10.length) {
    // exponent, odd syntax or too many digits for exact accumulation
    return parseFloat(utf8.decode(b.subarray(s, e)));
  }
  if (frac) v /= POW10[frac];
  return neg ? -v : v;
}

/** Walk the attributes of a tag starting at i; calls fn(nameStart, nameEnd, valStart, valEnd).
    Returns the index of the closing '>' (or b.length). */
function attrs(b: Uint8Array, i: number, fn: (ns: number, ne: number, vs: number, ve: number) => void): number {
  const n = b.length;
  for (;;) {
    while (i < n && isSpace(b[i])) i++;
    if (i >= n || b[i] === GT || b[i] === SLASH) break;
    let ns = i;
    while (i < n && b[i] !== EQ && !isSpace(b[i]) && b[i] !== GT) { if (b[i] === COLON) ns = i + 1; i++; }
    const ne = i;
    while (i < n && b[i] !== EQ && b[i] !== GT) i++;
    if (b[i] !== EQ) break;
    i++;
    while (i < n && isSpace(b[i])) i++;
    const q = b[i];
    if (q !== QUOTE && q !== APOS) break;
    const vs = ++i;
    const ve = b.indexOf(q, vs);
    if (ve < 0) return n;
    fn(ns, ne, vs, ve);
    i = ve + 1;
  }
  const gt = b.indexOf(GT, i);
  return gt < 0 ? n : gt;
}

function strAttrs(b: Uint8Array, i: number): { end: number; get: (k: string) => string | undefined } {
  const m = new Map<string, string>();
  const end = attrs(b, i, (ns, ne, vs, ve) => m.set(utf8.decode(b.subarray(ns, ne)), utf8.decode(b.subarray(vs, ve))));
  return { end, get: (k) => m.get(k) };
}

const normPath = (p: string | undefined) => (p ? p.replace(/^\/+/, "") : undefined);

/** Parse one `.model` XML document from its bytes. */
export function parseModelBytes(b: Uint8Array): ModelPart {
  const objects = new Map<string, ObjectDef>();
  const items: BuildItem[] = [];
  const n = b.length;
  let cur: ObjectDef | null = null;
  let vx = 0, vy = 0, vz = 0, t1 = -1, t2 = -1, t3 = -1;
  const onVertex = (ns: number, ne: number, vs: number, ve: number) => {
    if (ne - ns !== 1) return;
    const c = b[ns];
    if (c === 120) vx = num(b, vs, ve); else if (c === 121) vy = num(b, vs, ve); else if (c === 122) vz = num(b, vs, ve);
  };
  const onTriangle = (ns: number, ne: number, vs: number, ve: number) => {
    if (ne - ns !== 2 || b[ns] !== 118) return;
    const c = b[ns + 1];
    if (c === 49) t1 = num(b, vs, ve); else if (c === 50) t2 = num(b, vs, ve); else if (c === 51) t3 = num(b, vs, ve);
  };

  let i = 0;
  for (;;) {
    i = b.indexOf(LT, i);
    if (i < 0) break;
    let j = i + 1;
    let close = false;
    if (b[j] === SLASH) { close = true; j++; }
    let s = j;
    while (j < n) {
      const c = b[j];
      if (isSpace(c) || c === SLASH || c === GT) break;
      if (c === COLON) s = j + 1;
      j++;
    }
    const len = j - s;
    if (close) {
      if (eq(b, s, len, "object")) cur = null;
      i = j;
      continue;
    }
    if (cur && eq(b, s, len, "vertex")) {
      vx = vy = vz = NaN;
      i = attrs(b, j, onVertex);
      (cur.vertices ??= new F32()).push3(vx, vy, vz);
    } else if (cur && eq(b, s, len, "triangle")) {
      t1 = t2 = t3 = -1;
      i = attrs(b, j, onTriangle);
      (cur.triangles ??= new U32()).push3(t1, t2, t3);
    } else if (eq(b, s, len, "object")) {
      const a = strAttrs(b, j);
      i = a.end;
      cur = { components: [] };
      const id = a.get("id");
      if (id) objects.set(id, cur);
      if (b[i - 1] === SLASH) cur = null; // <object …/>
    } else if (cur && eq(b, s, len, "component")) {
      const a = strAttrs(b, j);
      i = a.end;
      const objectId = a.get("objectid");
      if (objectId) cur.components.push({ objectId, path: normPath(a.get("path")), transform: parseAffine(a.get("transform")) });
    } else if (eq(b, s, len, "item")) {
      const a = strAttrs(b, j);
      i = a.end;
      const objectId = a.get("objectid");
      if (objectId) items.push({ objectId, path: normPath(a.get("path")), transform: parseAffine(a.get("transform")) });
    } else {
      i = j;
    }
  }
  return { objects, items };
}

/** String convenience for tests. */
export function parseModelXml(xml: string) {
  const p = parseModelBytes(new TextEncoder().encode(xml));
  return {
    items: p.items,
    objects: new Map([...p.objects].map(([k, o]) => [k, {
      components: o.components,
      vertices: o.vertices ? Array.from(o.vertices.a.subarray(0, o.vertices.n)) : undefined,
      triangles: o.triangles ? Array.from(o.triangles.a.subarray(0, o.triangles.n)) : undefined,
    }])),
  };
}

/* ---------- zip: only the .model entries ---------- */

const isModel = (name: string) => /\.model$/i.test(name);

interface Entry { name: string; method: number; compSize: number; size: number; localOffset: number }

/** Read the zip central directory (zip64 aware). Throws on anything unexpected. */
function zipEntries(b: Uint8Array): Entry[] {
  const dv = new DataView(b.buffer, b.byteOffset, b.byteLength);
  let e = b.length - 22;
  const stop = Math.max(0, e - 65535);
  while (e >= stop && dv.getUint32(e, true) !== 0x06054b50) e--;
  if (e < stop) throw new Error("no zip directory");
  let count = dv.getUint16(e + 10, true);
  let off = dv.getUint32(e + 16, true);
  if (count === 0xffff || off === 0xffffffff) {
    const loc = e - 20;
    if (dv.getUint32(loc, true) !== 0x07064b50) throw new Error("bad zip64 locator");
    const z = Number(dv.getBigUint64(loc + 8, true));
    if (dv.getUint32(z, true) !== 0x06064b50) throw new Error("bad zip64 directory");
    count = Number(dv.getBigUint64(z + 32, true));
    off = Number(dv.getBigUint64(z + 48, true));
  }
  const out: Entry[] = [];
  for (let k = 0; k < count; k++) {
    if (dv.getUint32(off, true) !== 0x02014b50) throw new Error("bad zip entry");
    const method = dv.getUint16(off + 10, true);
    let compSize = dv.getUint32(off + 20, true);
    let size = dv.getUint32(off + 24, true);
    const nameLen = dv.getUint16(off + 28, true), extraLen = dv.getUint16(off + 30, true), commentLen = dv.getUint16(off + 32, true);
    let localOffset = dv.getUint32(off + 42, true);
    const name = utf8.decode(b.subarray(off + 46, off + 46 + nameLen));
    // zip64 extra field: the 0xFFFFFFFF fields follow in order size, compSize, offset.
    let x = off + 46 + nameLen;
    const xEnd = x + extraLen;
    while (x + 4 <= xEnd) {
      const id = dv.getUint16(x, true), sz = dv.getUint16(x + 2, true);
      if (id === 1) {
        let p = x + 4;
        if (size === 0xffffffff) { size = Number(dv.getBigUint64(p, true)); p += 8; }
        if (compSize === 0xffffffff) { compSize = Number(dv.getBigUint64(p, true)); p += 8; }
        if (localOffset === 0xffffffff) { localOffset = Number(dv.getBigUint64(p, true)); }
      }
      x += 4 + sz;
    }
    out.push({ name, method, compSize, size, localOffset });
    off = xEnd + commentLen;
  }
  return out;
}

function checkSize(total: number, max: number) {
  if (total > max) throw new Error(TOO_LARGE);
}

/** Inflate the .model entries with the webview's native DecompressionStream. */
async function unzipModelsNative(b: Uint8Array, max: number): Promise<Map<string, Uint8Array>> {
  const entries = zipEntries(b).filter((en) => isModel(en.name));
  checkSize(entries.reduce((s, en) => s + en.size, 0), max);
  const dv = new DataView(b.buffer, b.byteOffset, b.byteLength);
  const out = new Map<string, Uint8Array>();
  await Promise.all(entries.map(async (en) => {
    if (dv.getUint32(en.localOffset, true) !== 0x04034b50) throw new Error("bad local header");
    const start = en.localOffset + 30 + dv.getUint16(en.localOffset + 26, true) + dv.getUint16(en.localOffset + 28, true);
    const raw = b.subarray(start, start + en.compSize);
    let data: Uint8Array;
    if (en.method === 0) data = raw;
    else if (en.method === 8) {
      const stream = new Blob([raw as BlobPart]).stream().pipeThrough(new DecompressionStream("deflate-raw"));
      data = new Uint8Array(await new Response(stream).arrayBuffer());
    } else throw new Error(`zip method ${en.method}`);
    out.set(en.name.replace(/^\/+/, ""), data);
  }));
  return out;
}

function unzipModelsFflate(b: Uint8Array, max: number): Map<string, Uint8Array> {
  let total = 0;
  const files = unzipSync(b, {
    filter: (f) => {
      if (!isModel(f.name)) return false;
      total += f.originalSize;
      checkSize(total, max);
      return true;
    },
  });
  return new Map(Object.entries(files).map(([k, v]) => [k.replace(/^\/+/, ""), v]));
}

async function unzipModels(b: Uint8Array, max: number): Promise<Map<string, Uint8Array>> {
  if (typeof DecompressionStream !== "undefined") {
    try { return await unzipModelsNative(b, max); }
    catch (e) { if (e instanceof Error && e.message === TOO_LARGE) throw e; /* else fall back */ }
  }
  return unzipModelsFflate(b, max);
}

/* ---------- assembly ---------- */

function computeNormals(position: Float32Array, index: Uint32Array): Float32Array {
  const nr = new Float32Array(position.length);
  for (let i = 0; i < index.length; i += 3) {
    const a = index[i] * 3, b = index[i + 1] * 3, c = index[i + 2] * 3;
    const ux = position[b] - position[a], uy = position[b + 1] - position[a + 1], uz = position[b + 2] - position[a + 2];
    const vx = position[c] - position[a], vy = position[c + 1] - position[a + 1], vz = position[c + 2] - position[a + 2];
    const nx = uy * vz - uz * vy, ny = uz * vx - ux * vz, nz = ux * vy - uy * vx;
    nr[a] += nx; nr[a + 1] += ny; nr[a + 2] += nz;
    nr[b] += nx; nr[b + 1] += ny; nr[b + 2] += nz;
    nr[c] += nx; nr[c + 1] += ny; nr[c + 2] += nz;
  }
  for (let i = 0; i < nr.length; i += 3) {
    const l = Math.hypot(nr[i], nr[i + 1], nr[i + 2]) || 1;
    nr[i] /= l; nr[i + 1] /= l; nr[i + 2] /= l;
  }
  return nr;
}

/** Read a 3MF archive into one indexed mesh. Resolves null when it holds no mesh
    (a sliced `.gcode.3mf`); rejects with TOO_LARGE when the model XML exceeds the cap. */
export async function parse3MF(bytes: Uint8Array, maxXmlBytes = MAX_MODEL_XML_BYTES): Promise<MeshArrays | null> {
  const files = await unzipModels(bytes, maxXmlBytes);
  const parts = new Map<string, ModelPart>();
  for (const [name, data] of files) parts.set(name, parseModelBytes(data));
  if (!parts.size) return null;

  const root = [...parts.keys()].find((k) => /(^|\/)3dmodel\.model$/i.test(k))
    ?? [...parts.entries()].find(([, p]) => p.items.length)?.[0]
    ?? [...parts.keys()][0];

  // Collect placements first, so the output arrays are allocated once at full size.
  const placed: { def: ObjectDef; t: Affine }[] = [];
  const place = (file: string, objectId: string, t: Affine, depth: number) => {
    if (depth > 16) return; // malformed self-reference
    const def = parts.get(file)?.objects.get(objectId);
    if (!def) return;
    if (def.vertices?.n && def.triangles?.n) placed.push({ def, t });
    for (const c of def.components) place(c.path ?? file, c.objectId, compose(t, c.transform), depth + 1);
  };
  const rootPart = parts.get(root)!;
  if (rootPart.items.length) {
    for (const it of rootPart.items) place(it.path ?? root, it.objectId, it.transform, 0);
  } else {
    // No build section: show every mesh object as stored.
    for (const p of parts.values()) for (const def of p.objects.values()) if (def.vertices?.n && def.triangles?.n) placed.push({ def, t: IDENTITY });
  }
  if (!placed.length) return null;

  let nv = 0, nt = 0;
  for (const { def } of placed) { nv += def.vertices!.n; nt += def.triangles!.n; }
  const position = new Float32Array(nv);
  const index = new Uint32Array(nt);
  let pv = 0, pi = 0;
  for (const { def, t } of placed) {
    const v = def.vertices!.a, vn = def.vertices!.n, tri = def.triangles!.a, tn = def.triangles!.n;
    const base = pv / 3, count = vn / 3;
    for (let k = 0; k < vn; k += 3) {
      const x = v[k], y = v[k + 1], z = v[k + 2];
      position[pv++] = x * t[0] + y * t[3] + z * t[6] + t[9];
      position[pv++] = x * t[1] + y * t[4] + z * t[7] + t[10];
      position[pv++] = x * t[2] + y * t[5] + z * t[8] + t[11];
    }
    for (let k = 0; k + 2 < tn; k += 3) {
      const a = tri[k], b = tri[k + 1], c = tri[k + 2];
      if (a < count && b < count && c < count) { index[pi++] = base + a; index[pi++] = base + b; index[pi++] = base + c; }
    }
  }
  if (!pi) return null;
  const idx = pi === index.length ? index : index.slice(0, pi);
  return { position, normal: computeNormals(position, idx), index: idx };
}
