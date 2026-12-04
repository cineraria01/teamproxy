#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import { existsSync, readdirSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function findTsc() {
  const npxDir = join(homedir(), ".npm", "_npx");
  try {
    for (const entry of readdirSync(npxDir)) {
      const pkg = join(npxDir, entry, "node_modules", "typescript", "bin", "tsc");
      if (existsSync(pkg)) return pkg;
    }
  } catch { /* no cache */ }
  return "tsc";
}

const tsc = findTsc();
execFileSync(tsc, ["-p", resolve(ROOT, "tsconfig.json"), "--noEmit"], { stdio: "inherit" });
console.log("TypeScript check passed with 0 errors.");
