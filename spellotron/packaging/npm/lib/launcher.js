"use strict";

const fs = require("node:fs");
const { spawnSync } = require("node:child_process");

const release = require("./release");

// The version of the release to fetch is this package's own version, so the npm
// package and the GitHub release always move together.
function packageVersion() {
  // eslint-disable-next-line global-require
  return require("../package.json").version;
}

async function ensureBinary(version, env = process.env, checksums = release.embeddedChecksums()) {
  const { target, extension } = release.resolveTarget();
  const cached = release.cachedBinary(version, target, env);
  try {
    fs.accessSync(cached, fs.constants.X_OK);
    return cached;
  } catch {
    // Not cached yet; fall through to download it once.
  }

  const expected = release.expectedDigest(checksums, version, target);
  const archiveBuffer = await release.download(release.releaseUrl(version, target, extension));
  release.verifyChecksum(archiveBuffer, expected);

  return release.installAtomically(archiveBuffer, version, target, extension, env);
}

// `spellotron` reserves exit code 1 for spelling findings; a launcher that cannot run the
// checker reports 2, as the checker itself does when it cannot run.
const CANNOT_RUN = 2;

async function main(argv = process.argv.slice(2), { ensure = ensureBinary, spawn = spawnSync } = {}) {
  let binary;
  try {
    binary = await ensure(packageVersion());
  } catch (error) {
    process.stderr.write(`spellotron: ${error.message}\n`);
    return CANNOT_RUN;
  }

  const result = spawn(binary, argv, { stdio: "inherit" });
  if (result.error) {
    process.stderr.write(`spellotron: ${result.error.message}\n`);
    return CANNOT_RUN;
  }
  if (typeof result.status === "number") {
    return result.status;
  }
  // Terminated by a signal: mirror the shell convention of 128 + signal number.
  if (result.signal) {
    return signalExitCode(result.signal);
  }
  return CANNOT_RUN;
}

function signalExitCode(signal) {
  const signals = require("node:os").constants.signals;
  const num = signals[signal];
  return num !== undefined ? 128 + num : 128;
}

module.exports = { ensureBinary, main, packageVersion, signalExitCode };
