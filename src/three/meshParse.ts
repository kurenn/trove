/* meshParse.ts — turn a mesh file's bytes into plain arrays for the 3D viewer.
   Runs inside viewerWorker.ts so no format parses on the main thread; it has no
   DOM dependency, so tests (and a webview without workers) can call it directly. */

import * as THREE from "three";
import { STLLoader } from "three/examples/jsm/loaders/STLLoader.js";
import { OBJLoader } from "three/examples/jsm/loaders/OBJLoader.js";
import { parse3MF } from "./threemf";

const arr = (g: THREE.BufferGeometry, name: string) => (g.getAttribute(name) as THREE.BufferAttribute).array as Float32Array;

export interface ParsedMesh {
  position: Float32Array;
  normal?: Float32Array;
  index?: Uint32Array;
}

/** Concatenate every mesh's geometry in an object tree (non-indexed), applying world transforms. */
function flatten(obj: THREE.Object3D): ParsedMesh | null {
  obj.updateMatrixWorld(true);
  const parts: THREE.BufferGeometry[] = [];
  obj.traverse((o) => {
    const m = o as THREE.Mesh;
    if (!m.isMesh || !m.geometry?.getAttribute("position")) return;
    let g = m.geometry.index ? m.geometry.toNonIndexed() : m.geometry.clone();
    g.applyMatrix4(m.matrixWorld);
    if (!g.getAttribute("normal")) g.computeVertexNormals();
    parts.push(g);
  });
  const total = parts.reduce((s, g) => s + arr(g, "position").length, 0);
  if (!total) return null;
  const position = new Float32Array(total), normal = new Float32Array(total);
  let o = 0;
  for (const g of parts) {
    const p = arr(g, "position");
    position.set(p, o); normal.set(arr(g, "normal"), o);
    o += p.length;
  }
  return { position, normal };
}

/** Parse STL / OBJ / 3MF bytes. Resolves null when the file holds no geometry. */
export async function parseMesh(ext: string, bytes: ArrayBuffer): Promise<ParsedMesh | null> {
  if (ext === "3mf") return parse3MF(new Uint8Array(bytes));
  if (ext === "stl") {
    const g = new STLLoader().parse(bytes);
    const pos = g.getAttribute("position");
    if (!pos?.count) return null;
    // STLLoader already gives per-face normals; only fill them in if absent.
    if (!g.getAttribute("normal")) g.computeVertexNormals();
    return { position: arr(g, "position"), normal: arr(g, "normal") };
  }
  if (ext === "obj") return flatten(new OBJLoader().parse(new TextDecoder().decode(bytes)));
  throw new Error(`unsupported mesh type: ${ext}`);
}
