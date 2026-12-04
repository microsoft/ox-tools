"use strict";

// Everything the launcher does apart from spawning the binary lives here, as
// small pure functions the offline tests drive directly: target resolution, URL
// construction, verification against the embedded digests, the cache path, and a
// safe extraction that shells out to the system `tar` the same way the GitHub
// Action does. The download itself is bounded, retried, and never routed
// through a shell.

const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawnSync } = require("node:child_process");

// The eight targets the release workflow builds. A wrapper never invents a name:
// it selects one of these and asks GitHub for the matching archive. Linux hosts
// always take the static musl build, exactly as the GitHub Action does, so the
// two "gnu" targets are published but never selected here.
const RELEASE_TARGETS = {
  "x86_64-unknown-linux-gnu": "tar.gz",
  "x86_64-unknown-linux-musl": "tar.gz",
  "aarch64-unknown-linux-gnu": "tar.gz",
  "aarch64-unknown-linux-musl": "tar.gz",
  "x86_64-apple-darwin": "tar.gz",
  "aarch64-apple-darwin": "tar.gz",
  "x86_64-pc-windows-msvc": "zip",
  "aarch64-pc-windows-msvc": "zip",
};

// Node's `process.platform`/`process.arch` to the target a wrapper downloads.
const HOST_TARGETS = {
  "linux/x64": "x86_64-unknown-linux-musl",
  "linux/arm64": "aarch64-unknown-linux-musl",
  "darwin/x64": "x86_64-apple-darwin",
  "darwin/arm64": "aarch64-apple-darwin",
  "win32/x64": "x86_64-pc-windows-msvc",
  "win32/arm64": "aarch64-pc-windows-msvc",
};

const RELEASE_BASE_URL = "https://github.com/microsoft/ox-tools/releases/download";

// A release archive is a binary and a couple of small text files; this ceiling is
// far above that and refuses a hostile or truncated response.
const MAX_ARCHIVE_BYTES = 100 * 1024 * 1024;
const DOWNLOAD_TIMEOUT_MS = 120_000;
const DOWNLOAD_ATTEMPTS = 3;

class ReleaseError extends Error {}

function resolveTarget(platform = process.platform, arch = process.arch) {
  const target = HOST_TARGETS[`${platform}/${arch}`];
  if (target === undefined) {
    throw new ReleaseError(`spellotron publishes no binary for ${platform}/${arch}`);
  }
  return { target, extension: RELEASE_TARGETS[target] };
}

function executableName(target) {
  return target.endsWith("-pc-windows-msvc") ? "spellotron.exe" : "spellotron";
}

function archiveName(target, extension) {
  return `spellotron-${target}.${extension}`;
}

function releaseUrl(version, target, extension) {
  return `${RELEASE_BASE_URL}/cargo-spellotron-v${version}/${archiveName(target, extension)}`;
}

// The release workflow embeds `checksums.json` when it publishes this package,
// from the archives whose attestations it has just verified. The launcher trusts
// only those digests, never a sidecar fetched from the release page beside the
// archive it describes. A checkout of the source has no such file.
function embeddedChecksums() {
  try {
    // eslint-disable-next-line global-require
    return require("./checksums.json");
  } catch (error) {
    if (error.code === "MODULE_NOT_FOUND") {
      return null;
    }
    throw error;
  }
}

function expectedDigest(checksums, version, target) {
  if (!checksums) {
    throw new ReleaseError("this package carries no release checksums; install it from the npm registry");
  }
  if (checksums.version !== version) {
    throw new ReleaseError(
      `this package carries checksums for release ${checksums.version}, not ${version}`,
    );
  }
  const archives = checksums.archives || {};
  const digest = Object.prototype.hasOwnProperty.call(archives, target) ? archives[target] : undefined;
  if (typeof digest !== "string" || !/^[0-9a-f]{64}$/.test(digest)) {
    throw new ReleaseError(`this package carries no checksum for ${target}`);
  }
  return digest;
}

function verifyChecksum(buffer, expected) {
  const actual = crypto.createHash("sha256").update(buffer).digest("hex");
  if (actual !== expected) {
    throw new ReleaseError(
      `release archive failed checksum verification: expected ${expected}, got ${actual}`,
    );
  }
}

function cacheRoot(env = process.env, platform = process.platform) {
  if (env.SPELLOTRON_CACHE_DIR) {
    return env.SPELLOTRON_CACHE_DIR;
  }
  if (platform === "win32") {
    const base = env.LOCALAPPDATA || path.join(os.homedir(), "AppData", "Local");
    return path.join(base, "spellotron", "cache");
  }
  const xdg = env.XDG_CACHE_HOME;
  if (xdg) {
    return path.join(xdg, "spellotron");
  }
  return path.join(os.homedir(), ".cache", "spellotron");
}

function cachedBinary(version, target, env = process.env, platform = process.platform) {
  return path.join(cacheRoot(env, platform), version, target, executableName(target));
}

// The archive is one of our own release artifacts, already pinned by the checksum
// the caller verified. Extraction still lists the members and rejects any with a
// traversal path, a backslash, or a link before writing a single byte, the same
// rules the release archive validator enforces. Only the expected binary is
// extracted.
function safeMember(name) {
  if (!name || name.includes("\\")) {
    return false;
  }
  if (name.startsWith("/") || /^[A-Za-z]:/.test(name)) {
    return false;
  }
  return !name.split("/").includes("..");
}

// On Windows, a bare program name is resolved in the current directory before
// `PATH`, so a `tar.exe` committed to the user's repository would run instead of
// the system one. Windows ships bsdtar at a fixed location; use it by absolute
// path. Elsewhere `tar` is looked up on `PATH` only.
function tarCommand(platform = process.platform, env = process.env) {
  if (platform === "win32") {
    const systemRoot = env.SystemRoot || env.SYSTEMROOT || "C:\\Windows";
    return path.win32.join(systemRoot, "System32", "tar.exe");
  }
  return "tar";
}

function extractBinary(
  archivePath,
  target,
  destination,
  { spawn = spawnSync, platform = process.platform, env = process.env } = {},
) {
  fs.mkdirSync(destination, { recursive: true });
  const wanted = executableName(target);
  const archive = path.resolve(archivePath);
  const tar = tarCommand(platform, env);
  // Every `tar` runs from the archive's private staging directory, never from
  // the user's working directory.
  const cwd = path.dirname(archive);

  // `tar` reads both formats: GNU tar for `.tar.gz`, bsdtar for `.zip` on the
  // Windows and macOS runners. Arguments are passed as an array, never a shell
  // string, so nothing in a path can be interpreted as a command.
  const listing = spawn(tar, ["-tf", archive], {
    cwd,
    stdio: ["ignore", "pipe", "pipe"],
  });
  if (listing.status !== 0) {
    const stderr = listing.stderr ? listing.stderr.toString() : "";
    throw new ReleaseError(`could not read ${path.basename(archive)}: ${stderr.trim()}`);
  }
  const members = listing.stdout
    .toString()
    .split("\n")
    .map((entry) => entry.trim())
    .filter(Boolean);
  for (const member of members) {
    if (!safeMember(member)) {
      throw new ReleaseError(`unsafe archive member: ${member}`);
    }
  }
  if (!members.includes(wanted)) {
    throw new ReleaseError(`archive did not contain ${wanted}`);
  }

  const verboseListing = spawn(tar, ["-tvf", archive], {
    cwd,
    env: { ...env, LC_ALL: "C" },
    stdio: ["ignore", "pipe", "pipe"],
  });
  if (verboseListing.status !== 0) {
    const stderr = verboseListing.stderr ? verboseListing.stderr.toString() : "";
    throw new ReleaseError(`could not inspect ${path.basename(archive)}: ${stderr.trim()}`);
  }
  const unsafeType = verboseListing.stdout
    .toString()
    .split("\n")
    .filter(Boolean)
    .find((entry) => !entry.startsWith("-") && !entry.startsWith("d"));
  if (unsafeType) {
    throw new ReleaseError(`archive links and special files are not permitted: ${unsafeType}`);
  }

  const result = spawn(tar, ["-xf", archive, "-C", path.resolve(destination), wanted], {
    cwd,
    stdio: ["ignore", "ignore", "pipe"],
  });
  if (result.status !== 0) {
    const stderr = result.stderr ? result.stderr.toString() : "";
    throw new ReleaseError(`could not extract ${path.basename(archive)}: ${stderr.trim()}`);
  }
  const output = path.join(destination, wanted);
  fs.chmodSync(output, 0o755);
  return output;
}

async function download(url, fetchImpl = fetch) {
  let last;
  for (let attempt = 0; attempt < DOWNLOAD_ATTEMPTS; attempt += 1) {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), DOWNLOAD_TIMEOUT_MS);
    try {
      const response = await fetchImpl(url, {
        signal: controller.signal,
        headers: { "User-Agent": "spellotron-npm" },
        redirect: "follow",
      });
      if (!response.ok) {
        throw new ReleaseError(`request for ${url} failed with status ${response.status}`);
      }
      const declared = response.headers.get("content-length");
      if (declared !== null && Number(declared) > MAX_ARCHIVE_BYTES) {
        throw new ReleaseError(`release archive at ${url} is larger than allowed`);
      }
      const chunks = [];
      let received = 0;
      const reader = response.body.getReader();
      try {
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          received += value.length;
          if (received > MAX_ARCHIVE_BYTES) {
            reader.cancel();
            throw new ReleaseError(`release archive at ${url} is larger than allowed`);
          }
          chunks.push(value);
        }
      } finally {
        reader.releaseLock();
      }
      return Buffer.concat(chunks, received);
    } catch (error) {
      last = error;
      if (error instanceof ReleaseError && /is larger than allowed/.test(error.message)) {
        throw error;
      }
      if (attempt + 1 < DOWNLOAD_ATTEMPTS) {
        await new Promise((resolve) => setTimeout(resolve, 2000 * (attempt + 1)));
      }
    } finally {
      clearTimeout(timer);
    }
  }
  throw new ReleaseError(`could not download ${url}: ${last}`);
}

// Verify already-downloaded bytes, extract, and publish to the cache atomically:
// the binary lands in a private staging directory beside its slot and is renamed
// into place, so a run that dies mid-install leaves no half-written binary and a
// concurrent run sees either the old state or the finished one.
function installAtomically(archiveBuffer, version, target, extension, env = process.env, platform = process.platform) {
  const final = cachedBinary(version, target, env, platform);
  fs.mkdirSync(path.dirname(final), { recursive: true });

  const staging = fs.mkdtempSync(path.join(path.dirname(final), ".spellotron-"));
  try {
    const archivePath = path.join(staging, archiveName(target, extension));
    fs.writeFileSync(archivePath, archiveBuffer);
    const extracted = extractBinary(archivePath, target, staging);
    fs.renameSync(extracted, final);
    fs.chmodSync(final, 0o755);
    return final;
  } finally {
    fs.rmSync(staging, { recursive: true, force: true });
  }
}

module.exports = {
  RELEASE_TARGETS,
  HOST_TARGETS,
  RELEASE_BASE_URL,
  MAX_ARCHIVE_BYTES,
  ReleaseError,
  resolveTarget,
  executableName,
  archiveName,
  releaseUrl,
  embeddedChecksums,
  expectedDigest,
  verifyChecksum,
  cacheRoot,
  cachedBinary,
  safeMember,
  tarCommand,
  extractBinary,
  download,
  installAtomically,
};
