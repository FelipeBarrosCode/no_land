import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { loadConfigFromFile } from "vite";

const configPath = fileURLToPath(new URL("../vite.config.ts", import.meta.url));

test("FastStore is available only on the Vite dev server", async () => {
  for (const [environment, expected] of [
    [{ command: "serve", mode: "development" }, true],
    [{ command: "serve", mode: "development", isPreview: true }, false],
    [{ command: "build", mode: "development" }, false],
    [{ command: "build", mode: "production" }, false],
  ]) {
    const { config } = await loadConfigFromFile(environment, configPath);
    assert.equal(config.define["import.meta.env.NOLAND_FASTSTORE_ENABLED"], expected, JSON.stringify(environment));
  }
});
