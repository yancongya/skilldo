#!/usr/bin/env node
"use strict";

/**
 * SkillDo npm wrapper — proxies all arguments to the native Rust binary.
 * The actual binary is downloaded during `npm install` via postinstall.
 */

const { execFileSync } = require("child_process");
const path = require("path");
const fs = require("fs");

const { releaseTarget } = require('./release-target.js');

let BINARY;
try {
  BINARY = path.join(__dirname, releaseTarget(process.platform, process.arch).binary);
} catch (error) {
  console.error(error.message);
  process.exit(1);
}

if (!fs.existsSync(BINARY)) {
  console.error(
    `Error: SkillDo binary not found at ${BINARY}\n` +
    `Reinstall the same SkillDo npm package with lifecycle scripts enabled.`
  );
  process.exit(1);
}

try {
  execFileSync(BINARY, process.argv.slice(2), { stdio: "inherit" });
} catch (err) {
  if (err.status !== undefined) {
    process.exit(err.status);
  }
  throw err;
}
