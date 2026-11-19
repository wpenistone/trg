import { describe, expect, test } from "bun:test";
import { applyThreadQos, PolicyPreset, QosTier, TrgHost } from "./index";

describe("TRG Bun FFI", () => {
  test("controls focus yield, policy presets, thread sizing, spans, and QoS", () => {
    const host = new TrgHost(true);
    try {
      expect(host.setPolicy(PolicyPreset.Interactive)).toBe(true);
      expect(host.shouldYield()).toBe(false);

      const yieldedDuringFocus = host.withFocus(() => host.shouldYield());
      expect(yieldedDuringFocus).toBe(true);
      expect(host.shouldYield()).toBe(false);

      const threads = host.decideThreads("search", "fuzzy", {
        interactive: true,
        units: 4000,
        sloMs: 16,
      });
      expect(threads).toBeGreaterThanOrEqual(1);

      const { result, wallNs } = host.span("search", "fuzzy", 4000, threads, () => 42);
      expect(result).toBe(42);
      expect(wallNs).toBeGreaterThanOrEqual(0);

      expect(typeof applyThreadQos(QosTier.Normal)).toBe("boolean");
    } finally {
      host.close();
    }
  });
});
