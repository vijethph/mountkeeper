import { readFileSync, writeFileSync, readdirSync } from "node:fs";

const pkg = JSON.parse(readFileSync("package.json", "utf8"));
pkg.optionalDependencies = {};
for (const d of readdirSync("npm")) {
  const q = JSON.parse(readFileSync(`npm/${d}/package.json`, "utf8"));
  pkg.optionalDependencies[q.name] = q.version;
}
writeFileSync("package.json", JSON.stringify(pkg, null, 2) + "\n");
