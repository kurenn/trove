import { beforeEach, describe, expect, it, vi } from "vitest";
import { mockSeedFrom, mockReset, mockSlicerStatus, mockSetSlicer, mockProgramChoice, mockPickProgram, mockClearProgram, mockSetDefer, mockOpen, mockFixtureModel, MOCK_DATASET, mockState, mockSetFailure } from "./mock";
import { slicerFile, SLICERS } from "./dataset";

const seed = (s: string) => mockSeedFrom(new URLSearchParams(s));
const old = { role: "cad", name: "Old", path: "/Old.app", found: true, reason: null };
const picked = { role: "cad", name: "New", path: "/New.app", found: true, reason: null };

beforeEach(() => { mockSetDefer(); seed(""); });

describe("mockState", () => {
  it("seeds saved choices once and pickResult separately", async () => {
    seed("programs=cad:Old:/Old.app:1&pickResult=cad:New:/New.app");
    expect(await mockProgramChoice("cad")).toEqual(old);
    expect(await mockPickProgram("cad")).toEqual(picked);
    expect(await mockProgramChoice("cad")).toEqual(picked);
    expect(await mockPickProgram("cad")).toBeNull();
  });
  it("cancel returns null and leaves state", async () => {
    seed("programs=cad:Old:/Old.app:1&pick=cancel&pickResult=cad:New:/New.app");
    const before = await mockProgramChoice("cad");
    expect(await mockPickProgram("cad")).toBeNull();
    expect(await mockProgramChoice("cad")).toEqual(before);
  });
  it("clear persists across reads", async () => {
    seed("programs=cad:Old:/Old.app:1");
    await mockClearProgram("cad");
    expect(await mockProgramChoice("cad")).toBeNull();
  });
  it("failed write does not mutate", async () => {
    seed("mockFail=setSlicer");
    await expect(mockSetSlicer("orca")).rejects.toBe("Mock failure: setSlicer");
    expect((await mockSlicerStatus()).app).toBe("bambu");
  });
  it("delayed reads resolve in controlled order", async () => {
    seed("mockDelay=10");
    const releases: (() => void)[] = [];
    mockSetDefer(() => new Promise<void>((resolve) => releases.push(resolve)));
    const order: string[] = [];
    const a = mockSlicerStatus().then(() => { order.push("first"); });
    const b = mockProgramChoice("cad").then(() => { order.push("second"); });
    releases[1]();
    await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
    releases[0](); await Promise.all([a, b]);
    expect(order).toEqual(["second", "first"]);
  });
  it("reset returns to URL seed", async () => {
    seed("programs=cad:Old:/Old.app:1");
    await mockClearProgram("cad"); mockReset();
    expect(await mockProgramChoice("cad")).toEqual(old);
  });
  it("renders an incompatible model without editing its fixture", () => {
    seed("nomodelproject=1&nosliceable=1");
    const original = MOCK_DATASET.MODELS.find((m) => m.id === "m4")!;
    const model = mockFixtureModel(original);
    expect(slicerFile(model, model.parts[0].files, false)).toBeNull();
    expect(original.files.length).toBeGreaterThan(0);
  });
  it("launch failures use the filename and app", async () => {
    seed("launch=fail");
    await expect(mockOpen("dice.3mf", "Bambu Studio")).rejects.toBe("Couldn't open dice.3mf in Bambu Studio.");
  });
});


describe("repair R1", () => {
  it("rejects only the selected API without changing state, and permits retry", async () => {
    const operations: Record<string, () => Promise<unknown>> = {
      slicerStatus: () => mockSlicerStatus(), setSlicer: () => mockSetSlicer("orca"),
      programChoice: () => mockProgramChoice("cad"), pickProgram: () => mockPickProgram("cad"),
      clearProgram: () => mockClearProgram("cad"),
      openInSlicer: () => mockOpen("x.stl", "App"),
      openInCad: () => mockOpen("x.stl", "App", "openInCad"),
    };
    const base = "programs=cad:Old:/Old.app:1&pickResult=cad:New:/New.app";
    for (const [name, op] of Object.entries(operations)) {
      seed(`${base}&mockFail=${name}`);
      const { calls: _beforeCalls, ...before } = mockState();
      await expect(op(), name).rejects.toBe(`Mock failure: ${name}`);
      const { calls, ...after } = mockState();
      expect(JSON.stringify(after), name).toBe(JSON.stringify(before));
      expect(calls[name], name).toBe(1);
      mockSetFailure(null);
      if (name === "pickProgram") expect(await op()).toEqual(picked);
      for (const [other, otherOp] of Object.entries(operations)) {
        if (other === name) continue;
        seed(`${base}&mockFail=${name}`);
        await expect(otherOp(), `${name} must not fail ${other}`).resolves.not.toThrow();
      }
    }
  });

  it("pins standard, missing, unavailable and saved missing statuses and successful set", async () => {
    expect(await mockSlicerStatus()).toEqual({ app: "bambu", name: "Bambu Studio", found: true, reason: null });
    seed("slicer=missing");
    expect(await mockSlicerStatus()).toEqual({ app: "orca", name: "OrcaSlicer", found: false, reason: "OrcaSlicer wasn't found in the usual install locations. Choose another slicer in Settings → Libraries." });
    seed("slicer=unavailable");
    expect(await mockSlicerStatus()).toEqual({ app: "orca", name: "OrcaSlicer", found: false, reason: "OrcaSlicer couldn't be checked right now." });
    seed("programs=cad:X:/p:0");
    expect(await mockProgramChoice("cad")).toEqual({ role: "cad", name: "X", path: "/p", found: false, reason: "X isn't where it was when you chose it. Choose it again in Settings → Libraries." });
    expect((await mockSetSlicer("orca")).app).toBe("orca");
    expect((await mockSlicerStatus()).app).toBe("orca");
  });

  it("uses a slicer entry's programRole for missing and saved choices", async () => {
    SLICERS.push({ id: "x", label: "X", programRole: "slicer" });
    try {
      seed("slicer=x");
      expect(await mockSlicerStatus()).toEqual({ app: "x", name: "your slicer", found: false, reason: "No slicer program is chosen. Pick one in Settings → Libraries." });
      seed("slicer=x&programs=slicer:X:/p:1");
      expect(await mockSlicerStatus()).toEqual({ app: "x", name: "X", found: true, reason: null });
    } finally { SLICERS.splice(SLICERS.findIndex((s) => s.id === "x"), 1); }
  });

  it("returns snapshots of both reads from before later writes", async () => {
    seed("mockDelay=1&programs=cad:Old:/Old.app:1");
    const release: (() => void)[] = [];
    mockSetDefer(() => new Promise<void>((resolve) => release.push(resolve)));
    const readSlicer = mockSlicerStatus();
    const readProgram = mockProgramChoice("cad");
    const writeSlicer = mockSetSlicer("orca");
    const writeProgram = mockClearProgram("cad");
    release[2](); release[3](); await Promise.all([writeSlicer, writeProgram]);
    release[0](); release[1]();
    expect((await readSlicer).app).toBe("bambu");
    expect(await readProgram).toEqual(old);
    expect(mockState().slicerApp).toBe("orca");
    expect(mockState().programs.cad).toBeNull();
  });

  it("reset restores all seed fields including consumed pick and probe", async () => {
    seed("slicer=missing&programs=cad:Old:/Old.app:1&pickResult=cad:New:/New.app");
    const initial = mockState();
    await mockSetSlicer("bambu"); await mockPickProgram("cad"); await mockClearProgram("cad");
    mockReset();
    expect(mockState()).toEqual(initial);
    expect(await mockPickProgram("cad")).toEqual(picked);
  });

  it("counts calls including failures and exposes a detached dev snapshot", async () => {
    vi.stubGlobal("window", { location: { search: "" } });
    try {
      seed("mockFail=openInCad");
      await expect(mockOpen("x", "A", "openInCad")).rejects.toBe("Mock failure: openInCad");
      await mockOpen("x", "A");
      await mockSetSlicer("orca");
      const exposed = (window as unknown as { __troveMock: { state: typeof mockState } }).__troveMock;
      const snapshot = exposed.state();
      expect(snapshot.calls).toEqual({ openInCad: 1, openInSlicer: 1, setSlicer: 1 });
      (snapshot.calls as Record<string, number>).setSlicer = 99;
      expect(mockState().calls.setSlicer).toBe(1);
    } finally { vi.unstubAllGlobals(); }
  });

  it("rejects an unknown slicer without modifying choice", async () => {
    await expect(mockSetSlicer("unknown")).rejects.toBe("Unknown slicer");
    expect((await mockSlicerStatus()).app).toBe("bambu");
  });

  it("restricts R5 overlay to m4, leaving other models untouched", () => {
    seed("nomodelproject=1&nosliceable=1");
    const m4 = MOCK_DATASET.MODELS.find((m) => m.id === "m4")!;
    const other = MOCK_DATASET.MODELS.find((m) => m.id !== "m4")!;
    expect(mockFixtureModel(other)).toBe(other);
    expect(mockFixtureModel(m4)).not.toBe(m4);
  });
});
