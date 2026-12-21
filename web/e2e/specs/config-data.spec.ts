import { test, expect } from "@playwright/test";
import {
  getPath,
  setPath,
  removePath,
  mergeConfig,
} from "../../src/utils/configData";
import { isEqual } from "../../src/utils/isEqual";

test.describe("Configuration data @mobile", () => {
  test("literal keys, array indices and numeric profile names stay distinct", () => {
    const data = {};
    setPath(data, ["logs", "frigate.video"], "debug");
    setPath(data, "inputs[0].roles", ["detect"]);
    setPath(data, ["profiles", "1", "enabled"], true, true);
    expect(getPath(data, ["logs", "frigate.video"])).toBe("debug");
    expect(getPath(data, "inputs.0.roles")).toEqual(["detect"]);
    removePath(data, "inputs.0.roles");
    expect(data).toEqual({
      logs: { "frigate.video": "debug" },
      inputs: [{}],
      profiles: { "1": { enabled: true } },
    });
  });

  test("paths cannot mutate inherited properties", () => {
    const inherited = { settings: { enabled: true } };
    const data = Object.create(inherited);
    expect(getPath(data, "settings.enabled")).toBeUndefined();
    removePath(data, "settings.enabled");
    setPath(data, "settings.enabled", false);
    expect(inherited.settings.enabled).toBe(true);
    expect(getPath(data, "settings.enabled")).toBe(false);
  });

  test("profile overrides replace arrays and camera payloads merge by index", () => {
    const base = { inputs: [{ name: "front", roles: ["detect"] }] };
    expect(mergeConfig(structuredClone(base), { inputs: [] })).toEqual({
      inputs: [],
    });
    const merged = mergeConfig(
      structuredClone(base),
      { inputs: [{ path: "stream" }] },
      true,
    );
    expect(merged.inputs).toEqual([
      { name: "front", roles: ["detect"], path: "stream" },
    ]);
    expect(isEqual({ a: 1, b: [2, 3] }, { b: [2, 3], a: 1 })).toBe(true);
    expect(isEqual([1, 2], [2, 1])).toBe(false);
  });
});
