#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const HERDR_HOME = resolve(ROOT, "..");
const MODS_DIR = existsSync(join(HERDR_HOME, "herdr.d.ts"))
  ? join(HERDR_HOME, "mods")
  : join(ROOT, "dist");

function findCachedBin(name) {
  const npxDir = join(homedir(), ".npm", "_npx");
  try {
    for (const entry of readdirSync(npxDir)) {
      const bin = join(npxDir, entry, "node_modules", ".bin", name);
      if (existsSync(bin)) return bin;
    }
  } catch { /* no cache */ }
  return name;
}

const esbuild = findCachedBin("esbuild");

const TARGETS = [
  { name: "teamproxy-hud", entry: join(ROOT, "src/hud.ts"), modJson: { place: "none" } },
  { name: "teamproxy-workers", entry: join(ROOT, "src/workers.ts"), modJson: { place: "none" } },
];

for (const target of TARGETS) {
  const outDir = join(MODS_DIR, target.name);
  mkdirSync(outDir, { recursive: true });
  const outfile = join(outDir, "main.js");
  execFileSync(
    esbuild,
    [
      target.entry,
      "--bundle",
      "--format=esm",
      "--target=es2022",
      "--external:gpui-kit",
      "--external:gpui-base",
      "--external:herdr",
      `--outfile=${outfile}`,
    ],
    { stdio: "inherit" },
  );
  writeFileSync(join(outDir, "mod.json"), JSON.stringify(target.modJson, null, 2) + "\n");
  console.log(`Built ${target.name} -> ${outfile}`);
}
