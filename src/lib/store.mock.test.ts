import { describe, it, expect, beforeEach, vi } from "vitest";
import type { Model } from "../data/types";
import { MOCK_DATASET } from "../data/mock";

// Browser/mock mode: a separate file because vi.mock is per file and
// store.test.ts pins isTauri: true. Here the store must patch MODELS itself.
vi.mock("./tauri", () => ({
  isTauri: false,
  api: {},
  loadConvert: async () => (p: string) => p,
}));

import { useApp } from "./store";

const statusOf = (id: string) => useApp.getState().data.MODELS.find((m) => m.id === id)?.printStatus;

beforeEach(() => {
  useApp.setState({ data: MOCK_DATASET, details: {} });
});

describe("setPrintStatus — browser branch", () => {
  it("sets a status on the model and clears it with \"\"", async () => {
    expect(statusOf("m3")).toBeUndefined(); // fixture has no status for m3
    await useApp.getState().setPrintStatus("m3", "queued");
    expect(statusOf("m3")).toBe("queued");
    await useApp.getState().setPrintStatus("m3", "");
    expect(statusOf("m3")).toBe("");
  });

  it("leaves the other models as they were", async () => {
    await useApp.getState().setPrintStatus("m3", "printed");
    expect(statusOf("m1")).toBe("queued");
    expect(statusOf("m2")).toBe("printed");
  });

  it("patches an existing details[id] and keeps its parts reference", async () => {
    const full = { ...MOCK_DATASET.MODELS.find((m) => m.id === "m3")!, printStatus: "" } as Model;
    const parts = full.parts;
    useApp.setState({ details: { m3: full } });

    await useApp.getState().setPrintStatus("m3", "printed");

    const d = useApp.getState().details["m3"];
    expect(d.printStatus).toBe("printed");
    expect(d.parts).toBe(parts);
  });
});
