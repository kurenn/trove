/* threemf.ts — a small, worker-safe 3MF mesh reader.

   three's ThreeMFLoader needs DOMParser (main thread only) and inflates EVERY zip
   entry, including the G-code and plate pictures a slicer project carries. On a
   several-hundred-MB project that froze the whole window. This reader runs in a
   Web Worker: it inflates only the `.model` parts, scans their XML with a tag
   tokenizer, and returns one indexed mesh with build/component transforms applied.
   It follows production-extension component paths (`p:path`), which is how Bambu
   and Orca store each object in its own file. */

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

interface Component { objectId: string; path?: string; transform: Affine }
interface ObjectDef { vertices?: number[]; triangles?: number[]; components: Component[] }
interface BuildItem { objectId: string; path?: string; transform: Affine }
interface ModelPart { objects: Map<string, ObjectDef>; items: BuildItem[] }

const TAG = /<(\/?)(?:[\w-]+:)?(object|vertex|triangle|component|item)\b([^>]*)>/g;

const ATTR_RE = new Map<string, RegExp>();
function attr(attrs: string, name: string): string | undefined {
  // Matches `name="…"` or a namespaced `p:name="…"`, never a longer attribute name.
  let re = ATTR_RE.get(name);
  if (!re) ATTR_RE.set(name, (re = new RegExp(`(?:^|\\s)(?:[\\w-]+:)?${name}\\s*=\\s*"([^"]*)"`)));
  const m = re.exec(attrs);
  return m ? m[1] : undefined;
}

function num(attrs: string, name: string): number {
  return parseFloat(attr(attrs, name) ?? "NaN");
}

function normPath(p: string | undefined): string | undefined {
  return p ? p.replace(/^\/+/, "") : undefined;
}

/** Parse one `.model` XML document. Exported for tests. */
export function parseModelXml(xml: string): ModelPart {
  const objects = new Map<string, ObjectDef>();
  const items: BuildItem[] = [];
  let cur: ObjectDef | null = null;
  TAG.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = TAG.exec(xml))) {
    const [, close, tag, attrs] = m;
    if (tag === "object") {
      if (close) { cur = null; continue; }
      const id = attr(attrs, "id");
      cur = { components: [] };
      if (id) objects.set(id, cur);
      if (attrs.trimEnd().endsWith("/")) cur = null;
    } else if (close) {
      continue;
    } else if (tag === "vertex" && cur) {
      (cur.vertices ??= []).push(num(attrs, "x"), num(attrs, "y"), num(attrs, "z"));
    } else if (tag === "triangle" && cur) {
      (cur.triangles ??= []).push(num(attrs, "v1"), num(attrs, "v2"), num(attrs, "v3"));
    } else if (tag === "component" && cur) {
      const objectId = attr(attrs, "objectid");
      if (objectId) cur.components.push({ objectId, path: normPath(attr(attrs, "path")), transform: parseAffine(attr(attrs, "transform")) });
    } else if (tag === "item") {
      const objectId = attr(attrs, "objectid");
      if (objectId) items.push({ objectId, path: normPath(attr(attrs, "path")), transform: parseAffine(attr(attrs, "transform")) });
    }
  }
  return { objects, items };
}

class Builder {
  pos: number[] = [];
  idx: number[] = [];
  add(def: ObjectDef, t: Affine) {
    const v = def.vertices, tri = def.triangles;
    if (!v || !tri || !v.length || !tri.length) return;
    const base = this.pos.length / 3;
    const n = v.length / 3;
    for (let i = 0; i < v.length; i += 3) {
      const x = v[i], y = v[i + 1], z = v[i + 2];
      this.pos.push(
        x * t[0] + y * t[3] + z * t[6] + t[9],
        x * t[1] + y * t[4] + z * t[7] + t[10],
        x * t[2] + y * t[5] + z * t[8] + t[11],
      );
    }
    for (let i = 0; i + 2 < tri.length; i += 3) {
      const a = tri[i], b = tri[i + 1], c = tri[i + 2];
      if (a >= 0 && b >= 0 && c >= 0 && a < n && b < n && c < n) this.idx.push(base + a, base + b, base + c);
    }
  }
}

function computeNormals(position: Float32Array, index: Uint32Array): Float32Array {
  const normal = new Float32Array(position.length);
  for (let i = 0; i < index.length; i += 3) {
    const a = index[i] * 3, b = index[i + 1] * 3, c = index[i + 2] * 3;
    const ux = position[b] - position[a], uy = position[b + 1] - position[a + 1], uz = position[b + 2] - position[a + 2];
    const vx = position[c] - position[a], vy = position[c + 1] - position[a + 1], vz = position[c + 2] - position[a + 2];
    const nx = uy * vz - uz * vy, ny = uz * vx - ux * vz, nz = ux * vy - uy * vx;
    for (const k of [a, b, c]) { normal[k] += nx; normal[k + 1] += ny; normal[k + 2] += nz; }
  }
  for (let i = 0; i < normal.length; i += 3) {
    const l = Math.hypot(normal[i], normal[i + 1], normal[i + 2]) || 1;
    normal[i] /= l; normal[i + 1] /= l; normal[i + 2] /= l;
  }
  return normal;
}

/** Read a 3MF archive into one indexed mesh. Returns null when it holds no mesh
    (a sliced `.gcode.3mf`); throws TOO_LARGE when the model XML exceeds the cap. */
export function parse3MF(bytes: Uint8Array, maxXmlBytes = MAX_MODEL_XML_BYTES): MeshArrays | null {
  let xmlBytes = 0;
  const files = unzipSync(bytes, {
    filter: (f) => {
      if (!/\.model$/i.test(f.name)) return false;
      xmlBytes += f.originalSize;
      if (xmlBytes > maxXmlBytes) throw new Error(TOO_LARGE);
      return true;
    },
  });
  const decoder = new TextDecoder();
  const parts = new Map<string, ModelPart>();
  for (const [name, data] of Object.entries(files)) parts.set(name.replace(/^\/+/, ""), parseModelXml(decoder.decode(data)));
  if (!parts.size) return null;

  const root = [...parts.keys()].find((k) => /(^|\/)3dmodel\.model$/i.test(k))
    ?? [...parts.entries()].find(([, p]) => p.items.length)?.[0]
    ?? [...parts.keys()][0];
  const out = new Builder();

  const place = (file: string, objectId: string, t: Affine, depth: number) => {
    if (depth > 16) return; // malformed self-reference
    const def = parts.get(file)?.objects.get(objectId);
    if (!def) return;
    out.add(def, t);
    for (const c of def.components) place(c.path ?? file, c.objectId, compose(t, c.transform), depth + 1);
  };

  const rootPart = parts.get(root)!;
  if (rootPart.items.length) {
    for (const it of rootPart.items) place(it.path ?? root, it.objectId, it.transform, 0);
  } else {
    // No build section: show every mesh object as stored.
    for (const p of parts.values()) for (const def of p.objects.values()) out.add(def, IDENTITY);
  }
  if (!out.idx.length) return null;
  const position = new Float32Array(out.pos);
  const index = new Uint32Array(out.idx);
  return { position, normal: computeNormals(position, index), index };
}
