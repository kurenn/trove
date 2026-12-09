import { describe, it, expect } from "vitest";
import { strToU8, zipSync } from "fflate";
import { parse3MF, parseModelXml, TOO_LARGE } from "./threemf";

const NS = `xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02" xmlns:p="http://schemas.microsoft.com/3dmanufacturing/production/2015/06"`;
const TRI = `<mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices>
  <triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh>`;

const zip = (files: Record<string, string>) =>
  zipSync(Object.fromEntries(Object.entries(files).map(([k, v]) => [k, strToU8(v)])));

describe("parseModelXml", () => {
  it("reads objects, components and build items, namespaced or not", () => {
    const p = parseModelXml(`<model ${NS}><resources>
      <object id="1" type="model">${TRI}</object>
      <object id="2"><components><component p:path="/3D/Objects/a.model" objectid="7" transform="1 0 0 0 1 0 0 0 1 5 0 0"/></components></object>
      </resources><build><item objectid="2" transform="1 0 0 0 1 0 0 0 1 0 0 3"/></build></model>`);
    expect(p.objects.get("1")!.vertices).toHaveLength(9);
    expect(p.objects.get("2")!.components[0]).toMatchObject({ objectId: "7", path: "3D/Objects/a.model" });
    expect(p.items).toEqual([{ objectId: "2", path: undefined, transform: [1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 3] }]);
  });
});

describe("parse3MF", () => {
  it("applies the build item transform", () => {
    const mesh = parse3MF(zip({ "3D/3dmodel.model": `<model ${NS}><resources><object id="1">${TRI}</object></resources>
      <build><item objectid="1" transform="1 0 0 0 1 0 0 0 1 10 20 30"/></build></model>` }))!;
    expect(Array.from(mesh.position.slice(0, 3))).toEqual([10, 20, 30]);
    expect(Array.from(mesh.index)).toEqual([0, 1, 2]);
    expect(Array.from(mesh.normal.slice(0, 3))).toEqual([0, 0, 1]);
  });

  it("follows production-extension components into other model files (Bambu/Orca layout)", () => {
    const mesh = parse3MF(zip({
      "3D/3dmodel.model": `<model ${NS}><resources><object id="2"><components>
        <component p:path="/3D/Objects/object_1.model" objectid="1" transform="1 0 0 0 1 0 0 0 1 5 0 0"/>
        </components></object></resources><build><item objectid="2" transform="2 0 0 0 2 0 0 0 2 0 0 1"/></build></model>`,
      "3D/Objects/object_1.model": `<model ${NS}><resources><object id="1">${TRI}</object></resources></model>`,
      "Metadata/plate_1.gcode": "G1 X0 Y0\n".repeat(100),
    }))!;
    // vertex (1,0,0): component shifts x by 5 → (6,0,0); item scales ×2, lifts z by 1 → (12,0,1)
    expect(Array.from(mesh.position.slice(3, 6))).toEqual([12, 0, 1]);
  });

  it("returns null for a print job with no mesh", () => {
    expect(parse3MF(zip({
      "3D/3dmodel.model": `<model ${NS}><resources/><build/></model>`,
      "Metadata/plate_1.gcode": "G28\n",
    }))).toBeNull();
  });

  it("refuses model XML over the size cap before inflating it", () => {
    const bytes = zip({ "3D/3dmodel.model": `<model ${NS}><resources><object id="1">${TRI}</object></resources></model>` });
    expect(() => parse3MF(bytes, 100)).toThrow(TOO_LARGE);
  });
});
