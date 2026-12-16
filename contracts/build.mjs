// Compile contracts/src/*.sol with solc-js (npm package "solc", works offline once installed).
// Writes contracts/artifacts/<Name>.json = { abi, bytecode } where bytecode is the creation code as an
// array of 64-character hex lines (hex without 0x), so no single line is a huge blob.
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const solc = require("solc");
const here = path.dirname(fileURLToPath(import.meta.url));
const srcDir = path.join(here, "src");
const outDir = path.join(here, "artifacts");

const sources = {};
for (const f of fs.readdirSync(srcDir).filter((f) => f.endsWith(".sol"))) {
  sources[f] = { content: fs.readFileSync(path.join(srcDir, f), "utf8") };
}
const input = {
  language: "Solidity",
  sources,
  settings: {
    evmVersion: "cancun",
    viaIR: true,
    optimizer: { enabled: true, runs: 200 },
    outputSelection: { "*": { "*": ["abi", "evm.bytecode.object", "evm.deployedBytecode.object"] } },
  },
};
const out = JSON.parse(solc.compile(JSON.stringify(input)));
let failed = false;
for (const e of out.errors ?? []) {
  console.error(e.formattedMessage);
  if (e.severity === "error") failed = true;
}
if (failed) process.exit(1);

fs.mkdirSync(outDir, { recursive: true });
for (const [file, contracts] of Object.entries(out.contracts)) {
  for (const [name, c] of Object.entries(contracts)) {
    if (!c.evm.bytecode.object) continue; // interfaces have no code
    const hex = c.evm.bytecode.object;
    const art = { abi: c.abi, bytecode: hex.match(/.{1,64}/g) };
    fs.writeFileSync(path.join(outDir, `${name}.json`), JSON.stringify(art, null, 1) + "\n");
    console.log(`${file}:${name}  creation code ${hex.length / 2} bytes`);
  }
}
console.log("solc", solc.version());
