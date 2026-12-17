import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkgRoot = path.resolve(__dirname, "..");
const pkgJson = JSON.parse(fs.readFileSync(path.join(pkgRoot, "package.json"), "utf8"));

const REPO = "F1nnD3v/squishdb";

function resolveTarget() {
  const key = `${process.platform}:${process.arch}`;
  const table = {
    "linux:x64": { target: "x86_64-unknown-linux-gnu", ext: "tar.gz", exe: "squishdb" },
    "darwin:arm64": { target: "aarch64-apple-darwin", ext: "tar.gz", exe: "squishdb" },
    "darwin:x64": { target: "x86_64-apple-darwin", ext: "tar.gz", exe: "squishdb" },
    "win32:x64": { target: "x86_64-pc-windows-msvc", ext: "zip", exe: "squishdb.exe" },
  };
  return table[key] ?? null;
}

async function fetchBuffer(url) {
  const res = await fetch(url, {
    redirect: "follow",
    headers: { "User-Agent": `squishdb-npm/${pkgJson.version}` },
  });
  if (!res.ok) {
    throw new Error(`HTTP ${res.status} downloading ${url}`);
  }
  return Buffer.from(await res.arrayBuffer());
}

function parseChecksum(text, filename) {
  for (const line of text.split(/\r?\n/)) {
    const m = line.match(/^([0-9a-fA-F]{64})\s+\*?(.+)$/);
    if (m && m[2].trim() === filename) {
      return m[1].toLowerCase();
    }
  }
  return null;
}

async function main() {
  if (process.env.SQUISHDB_SKIP_DOWNLOAD === "1") {
    return;
  }

  const spec = resolveTarget();
  if (!spec) {
    console.warn(
      `[squishdb] No prebuilt binary for ${process.platform}/${process.arch}. Build from source or set SQUISHDB_BIN.`,
    );
    return;
  }

  // Skip download inside a local repository checkout that already has a compiled binary.
  const repoTarget = path.resolve(pkgRoot, "..", "..", "target", "release", spec.exe);
  if (fs.existsSync(repoTarget)) {
    return;
  }

  const versionTag = process.env.SQUISHDB_VERSION || `v${pkgJson.version}`;
  const archive = `squishdb-${versionTag}-${spec.target}.${spec.ext}`;
  const baseUrl = `https://github.com/${REPO}/releases/download/${versionTag}`;

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "squishdb-npm-"));
  try {
    const [archiveBuf, sumsBuf] = await Promise.all([
      fetchBuffer(`${baseUrl}/${archive}`),
      fetchBuffer(`${baseUrl}/SHA256SUMS.txt`),
    ]);

    const expected = parseChecksum(sumsBuf.toString("utf8"), archive);
    if (!expected) {
      throw new Error(`Checksum for ${archive} not found in SHA256SUMS.txt`);
    }
    const actual = crypto.createHash("sha256").update(archiveBuf).digest("hex");
    if (actual !== expected) {
      throw new Error(`SHA-256 mismatch for ${archive}: expected ${expected}, got ${actual}`);
    }

    const archivePath = path.join(tmpDir, archive);
    fs.writeFileSync(archivePath, archiveBuf);

    if (spec.ext === "tar.gz") {
      execFileSync("tar", ["-xzf", archivePath, "-C", tmpDir], { stdio: "ignore" });
    } else {
      execFileSync(
        "powershell",
        [
          "-NoProfile",
          "-NonInteractive",
          "-Command",
          `Expand-Archive -Path '${archivePath.replace(/'/g, "''")}' -DestinationPath '${tmpDir.replace(/'/g, "''")}' -Force`,
        ],
        { stdio: "ignore" },
      );
    }

    const extractedBin = path.join(tmpDir, `squishdb-${versionTag}-${spec.target}`, spec.exe);
    if (!fs.existsSync(extractedBin)) {
      throw new Error(`Extracted binary missing at ${extractedBin}`);
    }

    const destDir = path.join(pkgRoot, "bin");
    fs.mkdirSync(destDir, { recursive: true });
    const destBin = path.join(destDir, spec.exe);
    fs.copyFileSync(extractedBin, destBin);
    if (process.platform !== "win32") {
      fs.chmodSync(destBin, 0o755);
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.warn(
    `[squishdb] Postinstall binary download skipped (${err.message}). Set SQUISHDB_BIN or install the CLI manually.`,
  );
});
