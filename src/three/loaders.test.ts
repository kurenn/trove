import { describe, it, expect, afterEach, vi } from "vitest";
import * as THREE from "three";
import { fallbackTag, hasGeometry, loadMesh, MAX_3MF_BYTES } from "./loaders";

describe("hasGeometry", () => {
  it("is false for an empty scene — what a sliced print job parses to", () => {
    expect(hasGeometry(new THREE.Group())).toBe(false);
    const g = new THREE.Group();
    g.add(new THREE.Group(), new THREE.Mesh(new THREE.BufferGeometry()));
    expect(hasGeometry(g)).toBe(false); // a mesh with no vertices is still nothing to show
  });
  it("is true once any mesh in the tree has vertices", () => {
    const geo = new THREE.BufferGeometry();
    geo.setAttribute("position", new THREE.Float32BufferAttribute([0, 0, 0, 1, 0, 0, 0, 1, 0], 3));
    const g = new THREE.Group();
    const inner = new THREE.Group();
    inner.add(new THREE.Mesh(geo));
    g.add(inner);
    expect(hasGeometry(g)).toBe(true);
  });
});

describe("loadMesh", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });
  it("rejects a file that parses to no geometry instead of resolving an empty scene", async () => {
    const zeroFaceStl = new ArrayBuffer(84); // 80-byte header + uint32 triangle count 0
    vi.stubGlobal("fetch", async () => new Response(zeroFaceStl));
    await expect(loadMesh({ url: "mem://zero.stl", ext: "stl" }, "#fff")).rejects.toThrow(/no 3D model/);
  });
  it("reports a missing OBJ as unavailable rather than empty", async () => {
    vi.stubGlobal("fetch", async () => new Response("<!doctype html><title>404</title>", { status: 404 }));
    const result = loadMesh({ url: "mem://missing.obj", ext: "obj" }, "#fff");
    await expect(result).rejects.toThrow(/404/);
    const err = await result.catch((error: Error) => error);
    expect(err).toBeInstanceOf(Error);
    expect(fallbackTag((err as Error).message)).toBe("preview image · 3D not available");
  });
});

describe("fallbackTag", () => {
  it("names a cause only for the empty-parse error; every other error keeps the base copy", () => {
    expect(fallbackTag("no 3D model in this file")).toBe("preview image · no 3D model in this file");
    for (const msg of ["fetch zero.stl: 404", "STEP parse failed", undefined]) {
      expect(fallbackTag(msg)).toBe("preview image · 3D not available");
    }
  });
});

describe("loadMesh 3MF guards", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });
  it("skips a sliced .gcode.3mf without reading it", async () => {
    const fetchSpy = vi.fn();
    vi.stubGlobal("fetch", fetchSpy);
    await expect(loadMesh({ url: "mem://x", name: "/lib/Benchy.gcode.3mf", ext: "3mf" }, "#fff")).rejects.toThrow(/no 3D model/);
    expect(fetchSpy).not.toHaveBeenCalled();
  });
  it("skips an oversized 3MF without reading it, and says why", async () => {
    const fetchSpy = vi.fn();
    vi.stubGlobal("fetch", fetchSpy);
    const err = await loadMesh({ url: "mem://x", name: "big.3mf", ext: "3mf", size: MAX_3MF_BYTES + 1 }, "#fff").catch((e: Error) => e);
    expect(fetchSpy).not.toHaveBeenCalled();
    expect(fallbackTag((err as Error).message)).toBe("preview image · file too large to preview in 3D");
  });
});

describe("loadMesh STL/OBJ", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });
  it("loads an ASCII STL and keeps its normals", async () => {
    const stl = "solid t\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 10 0 0\nvertex 0 20 0\nendloop\nendfacet\nendsolid t\n";
    vi.stubGlobal("fetch", async () => new Response(stl));
    const g = await loadMesh({ url: "mem://t.stl", ext: "stl" }, "#fff");
    expect(g.userData.dims.x).toBeCloseTo(10);
    expect(g.userData.dims.y).toBeCloseTo(20);
  });
  it("loads every object in an OBJ, not just the first", async () => {
    const obj = "o a\nv 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\no b\nv 5 0 0\nv 6 0 0\nv 5 1 0\nf 4 5 6\n";
    vi.stubGlobal("fetch", async () => new Response(obj));
    const g = await loadMesh({ url: "mem://t.obj", ext: "obj" }, "#fff");
    expect(g.userData.dims.x).toBeCloseTo(6);
  });
});
