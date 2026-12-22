#!/usr/bin/env node
/**
 * Automated Terraform module contract tests (#499).
 * Verifies every module under terraform/modules/* defines valid entrypoints,
 * outputs, and avoids hardcoded credentials.
 */
import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import path from "node:path";

const modulesDir = path.resolve("terraform", "modules");
if (!existsSync(modulesDir)) {
  console.error("Missing terraform/modules directory");
  process.exit(1);
}

const moduleNames = readdirSync(modulesDir).filter((name) =>
  statSync(path.join(modulesDir, name)).isDirectory(),
);

if (moduleNames.length === 0) {
  console.error("No Terraform modules found");
  process.exit(1);
}

const errors = [];
const secretPattern = /(AKIA[0-9A-Z]{16}|-----BEGIN (RSA|EC|OPENSSH) PRIVATE KEY-----)/;

for (const mod of moduleNames) {
  const modDir = path.join(modulesDir, mod);
  const mainTf = path.join(modDir, "main.tf");
  if (!existsSync(mainTf)) {
    errors.push(`Module '${mod}' is missing main.tf`);
    continue;
  }

  const tfFiles = readdirSync(modDir).filter((f) => f.endsWith(".tf"));
  const combined = tfFiles
    .map((f) => readFileSync(path.join(modDir, f), "utf8"))
    .join("\n");

  if (!/resource\s+"[^"]+"\s+"[^"]+"/.test(combined)) {
    errors.push(`Module '${mod}' defines no Terraform resources`);
  }

  if (!/output\s+"[^"]+"/.test(combined)) {
    errors.push(`Module '${mod}' defines no outputs`);
  }

  if (secretPattern.test(combined)) {
    errors.push(`Module '${mod}' contains a hardcoded secret pattern`);
  }
}

if (errors.length > 0) {
  for (const err of errors) {
    console.error(`ERROR: ${err}`);
  }
  process.exit(1);
}

console.log(`Verified Terraform module contracts for ${moduleNames.length} modules.`);
