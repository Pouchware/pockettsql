#!/usr/bin/env node
const { spawn } = require("node:child_process");
const { join } = require("node:path");
const { existsSync } = require("node:fs");

const os = { darwin: "osx", linux: "linux", win32: "win" }[process.platform];
const name = os === "win" ? "pockettsql-server.exe" : "pockettsql-server";
const file = join(__dirname, "native", os + "-" + process.arch, name);
if (!existsSync(file)) {
  console.error("Unsupported PocketTSQL platform", process.platform, process.arch);
  process.exit(1);
}
const server = spawn(file, process.argv.slice(2), { stdio: "inherit" });
for (const signal of ["SIGINT", "SIGTERM"]) {
  process.on(signal, () => server.kill(signal));
}
server.on("error", (err) => { console.error(err.message); process.exitCode = 1; });
server.on("exit", (code, signal) => { process.exitCode = code ?? (signal === "SIGINT" ? 130 : 1); });
