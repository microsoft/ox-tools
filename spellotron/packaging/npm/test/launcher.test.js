"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const zlib = require("node:zlib");

const release = require("../lib/release");
const launcher = require("../lib/launcher");

function sha256(data) {
  return require("node:crypto").createHash("sha256").update(data).digest("hex");
}

function scratch() {
  return fs.mkdtempSync(path.join(os.tmpdir(), "spellotron-npm-test-"));
}


// Archive fixtures are built in-process, so a hostile member name or type does
// not depend on what the platform's `tar` can be persuaded to write.
function tarHeader(name, size, type, linkname = "") {
  const header = Buffer.alloc(512);
  const field = (value, offset, length) => header.write(value, offset, length, "utf8");
  const octal = (value, offset, length) =>
    field(`${value.toString(8).padStart(length - 1, "0")}\0`, offset, length);
  field(name, 0, 100);
  octal(type === "5" ? 0o755 : 0o644, 100, 8);
  octal(0, 108, 8);
  octal(0, 116, 8);
  octal(size, 124, 12);
  octal(0, 136, 12);
  field("        ", 148, 8);
  field(type, 156, 1);
  field(linkname, 157, 100);
  field("ustar\0", 257, 6);
  field("00", 263, 2);
  let sum = 0;
  for (const byte of header) {
    sum += byte;
  }
  field(`${sum.toString(8).padStart(6, "0")}\0 `, 148, 8);
  return header;
}

function makeTar(dir, name, contents) {
  return writeTarGz(
    path.join(dir, name),
    Object.entries(contents).map(([file, data]) => ({ name: file, data })),
  );
}

function writeTarGz(file, members) {
  const blocks = [];
  for (const { name, data = "", type = "0", linkname } of members) {
    const body = Buffer.from(data);
    blocks.push(tarHeader(name, body.length, type, linkname));
    blocks.push(body, Buffer.alloc((512 - (body.length % 512)) % 512));
  }
  blocks.push(Buffer.alloc(1024));
  fs.writeFileSync(file, zlib.gzipSync(Buffer.concat(blocks)));
  return file;
}

const CRC_TABLE = Array.from({ length: 256 }, (_, n) => {
  let c = n;
  for (let k = 0; k < 8; k += 1) {
    c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
  }
  return c >>> 0;
});

function crc32(buffer) {
  let crc = 0xffffffff;
  for (const byte of buffer) {
    crc = CRC_TABLE[(crc ^ byte) & 0xff] ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

// A stored (uncompressed) zip whose entries carry an optional Unix mode, which is
// how a zip records a symbolic link.
function writeZip(file, members) {
  const locals = [];
  const centrals = [];
  let offset = 0;
  for (const { name, data = "", mode = 0 } of members) {
    const nameBytes = Buffer.from(name, "utf8");
    const body = Buffer.from(data);
    const crc = crc32(body);
    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(10, 4);
    local.writeUInt32LE(crc, 14);
    local.writeUInt32LE(body.length, 18);
    local.writeUInt32LE(body.length, 22);
    local.writeUInt16LE(nameBytes.length, 26);
    const central = Buffer.alloc(46);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE(mode ? 0x031e : 0x0014, 4);
    central.writeUInt16LE(10, 6);
    central.writeUInt32LE(crc, 16);
    central.writeUInt32LE(body.length, 20);
    central.writeUInt32LE(body.length, 24);
    central.writeUInt16LE(nameBytes.length, 28);
    central.writeUInt32LE((mode << 16) >>> 0, 38);
    central.writeUInt32LE(offset, 42);
    locals.push(local, nameBytes, body);
    centrals.push(central, nameBytes);
    offset += local.length + nameBytes.length + body.length;
  }
  const directory = Buffer.concat(centrals);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(members.length, 8);
  end.writeUInt16LE(members.length, 10);
  end.writeUInt32LE(directory.length, 12);
  end.writeUInt32LE(offset, 16);
  fs.writeFileSync(file, Buffer.concat([...locals, directory, end]));
  return file;
}

// The launcher only ever extracts zips on Windows and macOS, whose bsdtar reads
// them; GNU tar on Linux cannot, so the zip cases run where zips are shipped.
const zipSkip = process.platform === "linux" ? "GNU tar does not read zip archives" : false;
const WINDOWS_TARGET = "x86_64-pc-windows-msvc";

test("every host maps to a published target", () => {
  for (const [key, target] of Object.entries(release.HOST_TARGETS)) {
    const [platform, arch] = key.split("/");
    const resolved = release.resolveTarget(platform, arch);
    assert.equal(resolved.target, target);
    assert.equal(resolved.extension, release.RELEASE_TARGETS[target]);
  }
});

test("all eight release targets are known with the right extension", () => {
  assert.equal(Object.keys(release.RELEASE_TARGETS).length, 8);
  for (const [target, extension] of Object.entries(release.RELEASE_TARGETS)) {
    const expected = target.endsWith("windows-msvc") ? "zip" : "tar.gz";
    assert.equal(extension, expected);
  }
});

test("an unsupported platform is reported by name", () => {
  assert.throws(() => release.resolveTarget("sunos", "sparc"), release.ReleaseError);
});

test("executable name and urls follow the published scheme", () => {
  assert.equal(release.executableName("x86_64-pc-windows-msvc"), "spellotron.exe");
  assert.equal(release.executableName("aarch64-apple-darwin"), "spellotron");
  const archive = release.releaseUrl("1.2.3", "aarch64-apple-darwin", "tar.gz");
  assert.ok(archive.endsWith("/cargo-spellotron-v1.2.3/spellotron-aarch64-apple-darwin.tar.gz"));
});

test("the expected digest comes only from checksums for this release and target", () => {
  const digest = "a".repeat(64);
  const checksums = { version: "1.0.0", archives: { "aarch64-apple-darwin": digest } };
  assert.equal(release.expectedDigest(checksums, "1.0.0", "aarch64-apple-darwin"), digest);
  assert.throws(() => release.expectedDigest(null, "1.0.0", "aarch64-apple-darwin"), /no release checksums/);
  assert.throws(() => release.expectedDigest(checksums, "1.0.1", "aarch64-apple-darwin"), /for release 1.0.0, not 1.0.1/);
  assert.throws(() => release.expectedDigest(checksums, "1.0.0", "x86_64-apple-darwin"), /no checksum for x86_64-apple-darwin/);
  const malformed = { version: "1.0.0", archives: { "aarch64-apple-darwin": "Z".repeat(64) } };
  assert.throws(() => release.expectedDigest(malformed, "1.0.0", "aarch64-apple-darwin"), /no checksum/);
});

test("checksum verification accepts a match and rejects tampering", () => {
  const data = Buffer.from("a release archive");
  const digest = sha256(data);
  release.verifyChecksum(data, digest);
  assert.throws(() => release.verifyChecksum(Buffer.from("tampered"), digest), release.ReleaseError);
});

test("cache path honors the override", () => {
  const env = { SPELLOTRON_CACHE_DIR: path.join(path.sep, "custom", "cache") };
  const binary = release.cachedBinary("1.0.0", "x86_64-apple-darwin", env, "darwin");
  assert.equal(
    binary,
    path.join(path.sep, "custom", "cache", "1.0.0", "x86_64-apple-darwin", "spellotron"),
  );
});

test("extraction pulls only the binary and marks it executable", () => {
  const dir = scratch();
  try {
    const archive = makeTar(dir, "spellotron-x86_64-unknown-linux-musl.tar.gz", {
      spellotron: "binary",
      "README.md": "docs",
      LICENSE: "mit",
    });
    const out = release.extractBinary(archive, "x86_64-unknown-linux-musl", path.join(dir, "dest"));
    assert.equal(fs.readFileSync(out, "utf8"), "binary");
    fs.accessSync(out, fs.constants.X_OK);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("safeMember rejects traversal, absolute, and backslash paths", () => {
  assert.equal(release.safeMember("spellotron"), true);
  assert.equal(release.safeMember("dir/spellotron"), true);
  assert.equal(release.safeMember("../escape"), false);
  assert.equal(release.safeMember("/etc/passwd"), false);
  assert.equal(release.safeMember("C:\\evil"), false);
  assert.equal(release.safeMember("a\\b"), false);
  assert.equal(release.safeMember(""), false);
});

test("extraction rejects an archive member that escapes the destination", () => {
  const dir = scratch();
  try {
    const archive = writeTarGz(path.join(dir, "evil.tar.gz"), [
      { name: "spellotron", data: "binary" },
      { name: "../escape", data: "x" },
    ]);
    assert.throws(
      () => release.extractBinary(archive, "x86_64-unknown-linux-musl", path.join(dir, "dest")),
      /unsafe archive member: \.\.\/escape/,
    );
    assert.equal(fs.existsSync(path.join(dir, "escape")), false);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("extraction rejects a tar symbolic link built without the platform tar", () => {
  const dir = scratch();
  try {
    const archive = writeTarGz(path.join(dir, "link.tar.gz"), [
      { name: "spellotron", type: "2", linkname: "../../outside" },
    ]);
    assert.throws(
      () => release.extractBinary(archive, "x86_64-unknown-linux-musl", path.join(dir, "dest")),
      /links and special files are not permitted/,
    );
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("zip extraction pulls the Windows binary", { skip: zipSkip }, () => {
  const dir = scratch();
  try {
    const archive = writeZip(path.join(dir, `spellotron-${WINDOWS_TARGET}.zip`), [
      { name: "spellotron.exe", data: "binary" },
      { name: "README.md", data: "docs" },
    ]);
    const out = release.extractBinary(archive, WINDOWS_TARGET, path.join(dir, "dest"));
    assert.equal(fs.readFileSync(out, "utf8"), "binary");
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("zip extraction rejects a member that escapes the destination", { skip: zipSkip }, () => {
  const dir = scratch();
  try {
    const archive = writeZip(path.join(dir, "evil.zip"), [
      { name: "spellotron.exe", data: "binary" },
      { name: "../escape", data: "x" },
    ]);
    assert.throws(
      () => release.extractBinary(archive, WINDOWS_TARGET, path.join(dir, "dest")),
      /unsafe archive member: \.\.\/escape/,
    );
    assert.equal(fs.existsSync(path.join(dir, "escape")), false);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("zip extraction rejects a symbolic link member", { skip: zipSkip }, () => {
  const dir = scratch();
  try {
    const archive = writeZip(path.join(dir, "link.zip"), [
      { name: "spellotron.exe", data: "../../outside", mode: 0o120777 },
    ]);
    assert.throws(
      () => release.extractBinary(archive, WINDOWS_TARGET, path.join(dir, "dest")),
      /links and special files are not permitted/,
    );
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("Windows runs the system tar by absolute path and never from the working directory", () => {
  const dir = scratch();
  try {
    const calls = [];
    const outputs = [
      "spellotron.exe\n",
      "-rw-r--r--  0 0      0           6 Jan  1  2025 spellotron.exe\n",
      "",
    ];
    const spawn = (command, args, options) => {
      calls.push({ command, args, options });
      if (calls.length === 3) {
        fs.writeFileSync(path.join(dir, "dest", "spellotron.exe"), "binary");
      }
      return { status: 0, stdout: Buffer.from(outputs[calls.length - 1]), stderr: Buffer.alloc(0) };
    };
    const archive = path.join(dir, "staging", `spellotron-${WINDOWS_TARGET}.zip`);
    release.extractBinary(archive, WINDOWS_TARGET, path.join(dir, "dest"), {
      spawn,
      platform: "win32",
      env: { SystemRoot: "D:\\Windows" },
    });

    assert.equal(calls.length, 3);
    for (const { command, args, options } of calls) {
      assert.equal(command, "D:\\Windows\\System32\\tar.exe");
      assert.ok(path.win32.isAbsolute(command));
      assert.equal(options.cwd, path.dirname(archive));
      assert.notEqual(path.resolve(options.cwd), process.cwd());
      assert.ok(args.includes(archive));
    }
    assert.deepEqual(
      calls.map(({ args }) => args[0]),
      ["-tf", "-tvf", "-xf"],
    );
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("tar resolves to the system copy on Windows and to PATH elsewhere", () => {
  assert.equal(release.tarCommand("win32", { SystemRoot: "C:\\Windows" }), "C:\\Windows\\System32\\tar.exe");
  assert.equal(release.tarCommand("win32", {}), "C:\\Windows\\System32\\tar.exe");
  assert.equal(release.tarCommand("linux", { SystemRoot: "C:\\Windows" }), "tar");
  assert.equal(release.tarCommand("darwin", {}), "tar");
});

test("extraction rejects symbolic and hard links", () => {
  for (const linkType of ["symbolic", "hard"]) {
    const dir = scratch();
    try {
      const archive = writeTarGz(path.join(dir, `${linkType}.tar.gz`), [
        { name: "target", data: "outside" },
        { name: "spellotron", type: linkType === "symbolic" ? "2" : "1", linkname: "target" },
      ]);

      assert.throws(
        () => release.extractBinary(archive, "x86_64-unknown-linux-musl", path.join(dir, "dest")),
        release.ReleaseError,
      );
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  }
});

test("a missing binary in the archive is reported", () => {
  const dir = scratch();
  try {
    const archive = makeTar(dir, "empty.tar.gz", { "README.md": "docs" });
    assert.throws(
      () => release.extractBinary(archive, "x86_64-unknown-linux-musl", path.join(dir, "dest")),
      release.ReleaseError,
    );
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("install is atomic, executable, and leaves no staging behind", () => {
  const dir = scratch();
  try {
    const archive = makeTar(dir, "src.tar.gz", { spellotron: "payload" });
    const buffer = fs.readFileSync(archive);
    const env = { SPELLOTRON_CACHE_DIR: path.join(dir, "cache") };
    const installed = release.installAtomically(
      buffer,
      "2.0.0",
      "x86_64-unknown-linux-musl",
      "tar.gz",
      env,
      "linux",
    );
    assert.equal(fs.readFileSync(installed, "utf8"), "payload");
    fs.accessSync(installed, fs.constants.X_OK);
    const leftovers = fs
      .readdirSync(path.dirname(installed))
      .filter((entry) => entry.startsWith(".spellotron-"));
    assert.deepEqual(leftovers, []);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

function fakeStream(data) {
  const buf = Buffer.isBuffer(data) ? data : Buffer.from(data);
  let done = false;
  return {
    getReader() {
      return {
        async read() {
          if (done) return { done: true, value: undefined };
          done = true;
          return { done: false, value: buf };
        },
        releaseLock() {},
        cancel() {},
      };
    },
  };
}

test("download refuses an oversized declared length", async () => {
  const fakeFetch = async () => ({
    ok: true,
    headers: { get: (key) => (key === "content-length" ? String(release.MAX_ARCHIVE_BYTES + 1) : null) },
    body: fakeStream(""),
  });
  await assert.rejects(() => release.download("https://example/archive", fakeFetch), release.ReleaseError);
});

test("download retries a transient failure then succeeds", async () => {
  const payload = Buffer.from("the archive bytes");
  let calls = 0;
  const fakeFetch = async () => {
    calls += 1;
    if (calls < 2) {
      throw new Error("transient network error");
    }
    return {
      ok: true,
      headers: { get: () => String(payload.length) },
      body: fakeStream(payload),
    };
  };
  const data = await release.download("https://example/archive", fakeFetch);
  assert.equal(Buffer.from(data).toString("utf8"), "the archive bytes");
  assert.equal(calls, 2);
});

test("download aborts a streaming body that exceeds the limit without Content-Length", async () => {
  let producerCancelled = false;
  const oversizeChunk = Buffer.alloc(release.MAX_ARCHIVE_BYTES + 1);
  const fakeFetch = async () => ({
    ok: true,
    headers: { get: () => null },
    body: {
      getReader() {
        let sent = false;
        return {
          async read() {
            if (sent) return { done: true, value: undefined };
            sent = true;
            return { done: false, value: oversizeChunk };
          },
          releaseLock() {},
          cancel() {
            producerCancelled = true;
          },
        };
      },
    },
  });
  await assert.rejects(() => release.download("https://example/archive", fakeFetch), release.ReleaseError);
  assert.ok(producerCancelled, "the producer must be cancelled without delivering the full response");
});

// Serves `archive` and, at the sidecar URL, a sidecar that matches whatever
// archive is served, as an attacker who replaced both on the release page would.
async function withFakeRelease(archive, run) {
  const dir = scratch();
  const originalDownload = release.download;
  const env = { SPELLOTRON_CACHE_DIR: path.join(dir, "cache") };
  const fetched = [];
  release.download = async (url) => {
    fetched.push(url);
    return url.endsWith(".sha256") ? Buffer.from(`${sha256(archive)}  archive\n`) : archive;
  };
  try {
    await run({ env, fetched });
  } finally {
    release.download = originalDownload;
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function hostArchive(contents) {
  const dir = scratch();
  try {
    const { target } = release.resolveTarget();
    const archive = makeTar(dir, "release-archive", { [release.executableName(target)]: contents });
    return fs.readFileSync(archive);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function checksumsFor(version, archive) {
  return { version, archives: { [release.resolveTarget().target]: sha256(archive) } };
}

test("ensureBinary installs an archive matching the embedded checksum once, then serves the cache", async () => {
  const archive = hostArchive("#!/bin/true\n");
  await withFakeRelease(archive, async ({ env, fetched }) => {
    const checksums = checksumsFor("3.1.4", archive);
    const first = await launcher.ensureBinary("3.1.4", env, checksums);
    assert.ok(fs.existsSync(first));
    assert.equal(fetched.length, 1);
    assert.ok(!fetched[0].endsWith(".sha256"), "the release-page sidecar is not consulted");
    const second = await launcher.ensureBinary("3.1.4", env, checksums);
    assert.equal(first, second);
    assert.equal(fetched.length, 1);
  });
});

test("ensureBinary refuses an archive replaced together with its sidecar", async () => {
  const genuine = hostArchive("#!/bin/true\n");
  const replaced = hostArchive("#!/bin/false\n");
  await withFakeRelease(replaced, async ({ env }) => {
    await assert.rejects(
      () => launcher.ensureBinary("3.1.4", env, checksumsFor("3.1.4", genuine)),
      /failed checksum verification/,
    );
    const { target } = release.resolveTarget();
    assert.equal(fs.existsSync(release.cachedBinary("3.1.4", target, env)), false);
  });
});

test("ensureBinary refuses a host target the embedded checksums do not list", async () => {
  const archive = hostArchive("#!/bin/true\n");
  await withFakeRelease(archive, async ({ env, fetched }) => {
    const checksums = { version: "3.1.4", archives: { "sparc-sun-solaris": sha256(archive) } };
    await assert.rejects(() => launcher.ensureBinary("3.1.4", env, checksums), /no checksum for/);
    assert.deepEqual(fetched, []);
  });
});

test("SIGINT produces exit code 130", () => {
  assert.equal(launcher.signalExitCode("SIGINT"), 130);
});

test("SIGTERM produces exit code 143", () => {
  assert.equal(launcher.signalExitCode("SIGTERM"), 143);
});

test("SIGKILL produces exit code 137", () => {
  assert.equal(launcher.signalExitCode("SIGKILL"), 137);
});

test("an unknown signal falls back to 128", () => {
  assert.equal(launcher.signalExitCode("SIGUNKNOWN"), 128);
});

test("launcher failures exit 2 while the checker's own status passes through", async () => {
  const resolved = async () => "spellotron";
  const failing = async () => {
    throw new Error("checksum mismatch");
  };

  assert.equal(await launcher.main([], { ensure: failing, spawn: () => assert.fail("not spawned") }), 2);
  assert.equal(await launcher.main([], { ensure: resolved, spawn: () => ({ error: new Error("ENOENT") }) }), 2);
  assert.equal(await launcher.main([], { ensure: resolved, spawn: () => ({ status: null, signal: null }) }), 2);
  assert.equal(await launcher.main([], { ensure: resolved, spawn: () => ({ status: 1 }) }), 1);
});
