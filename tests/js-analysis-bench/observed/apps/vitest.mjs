// Run only inside the networkless recorder sandbox. Vite compiles the
// instrumented copy, leaving both the input and installed modules untouched.
import { execFileSync } from "node:child_process";
import fs from "node:fs";

const root = process.env.BENCH_ROOT;
fs.cpSync("/input", root, { recursive: true });
process.chdir(root);
fs.mkdirSync("node_modules");
for (const name of fs.readdirSync("/modules/node_modules")) {
  fs.symlinkSync(`/modules/node_modules/${name}`, `node_modules/${name}`);
}
await import("/recorder/recorder.mjs");

const config = fs.existsSync("vitest.config.ts") ? "vitest.config.ts" : "vite.config.ts";
fs.writeFileSync("bench.config.mjs", `
import source from "./${config}";
export default async (env) => {
  const config = typeof source === "function" ? await source(env) : source;
  config.cacheDir = "/tmp/vite-cache";
  config.test.include = ["src/**/*.{test,spec}.{ts,tsx}", "tests/**/*.{test,spec}.{ts,tsx}"];
  config.test.setupFiles = ["./bench.setup.mjs"].concat(config.test.setupFiles ?? []);
  config.test.sequence = { ...config.test.sequence, setupFiles: "list" };
  return config;
};
`);
// Each isolated fork gets a separate recorder. Write once per suite so
// the collector can reject missing workers, including suites with no calls.
fs.writeFileSync("bench.setup.mjs", `
import { afterAll } from "vitest";
import { writeCalls } from "/recorder/recorder.mjs";
afterAll(() => writeCalls());
`);
execFileSync(process.execPath, [
  "node_modules/vitest/vitest.mjs", "run", "--config", "bench.config.mjs",
  "--pool=forks", "--maxWorkers=2", "--reporter=json", "--outputFile=/out/tests.json",
], { stdio: "inherit" });
