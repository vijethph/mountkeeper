import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, expect, it } from "vitest";
import { discover, planMove, scan } from "../index.js";

describe("mountkeeper node binding", () => {
  it("discover returns an array", async () => {
    const mounts = await discover();
    expect(Array.isArray(mounts)).toBe(true);
  });

  it("scan reports bigint totals", async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "mk-node-"));
    fs.mkdirSync(path.join(dir, "sub"));
    fs.writeFileSync(path.join(dir, "sub", "f.bin"), Buffer.alloc(5000));
    const report = await scan(dir, { timeoutMs: 30000 });
    expect(report.status).toBe("complete");
    expect(typeof report.totalAlloc).toBe("bigint");
    expect(report.totalAlloc).toBeGreaterThanOrEqual(5000n);
    expect(report.root.children.some((c) => c.name === "sub")).toBe(true);
  });

  it("planMove warns and apply moves", async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "mk-node-move-"));
    const src = path.join(dir, "data");
    fs.mkdirSync(src);
    fs.writeFileSync(path.join(src, "f.txt"), "payload");
    const ws = path.join(dir, "ws");
    fs.mkdirSync(ws);
    const oldCache = process.env.XDG_CACHE_HOME;
    const oldState = process.env.XDG_STATE_HOME;
    process.env.XDG_CACHE_HOME = path.join(dir, "cache");
    process.env.XDG_STATE_HOME = path.join(dir, "state");
    try {
      const plan = await planMove([src], ws);
      expect(plan.warnings.length).toBeGreaterThan(0);
      await plan.apply();
      expect(fs.readFileSync(path.join(ws, "data", "f.txt"), "utf8")).toBe("payload");
      expect(fs.existsSync(src)).toBe(false);
    } finally {
      if (oldCache === undefined) delete process.env.XDG_CACHE_HOME;
      else process.env.XDG_CACHE_HOME = oldCache;
      if (oldState === undefined) delete process.env.XDG_STATE_HOME;
      else process.env.XDG_STATE_HOME = oldState;
    }
  });
});
