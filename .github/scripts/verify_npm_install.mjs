// verifies an installed @dprint/exec package: checks plugin.json metadata,
// confirms every platform entry's sha256 matches the packed sub-package
// tarball in NPM_DIST_DIR, and confirms the current platform's binary was
// installed via optionalDependencies.
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";

const version = requireEnv("VERSION");
const npmDistDir = requireEnv("NPM_DIST_DIR");

const pluginJson = JSON.parse(
  fs.readFileSync(path.join("node_modules", "@dprint", "exec", "plugin.json"), "utf8"),
);
if (pluginJson.name !== "dprint-plugin-exec" || pluginJson.version !== version) {
  throw new Error(`Unexpected plugin.json metadata: ${JSON.stringify(pluginJson)}`);
}

const manifest = JSON.parse(
  fs.readFileSync(path.join(npmDistDir, "publish-manifest.json"), "utf8"),
);
const tarballsByName = new Map(manifest.subPackages.map((p) => [p.name, p.tarball]));

let checkedEntries = 0;
for (const [key, value] of Object.entries(pluginJson)) {
  if (typeof value !== "object" || value === null) {
    continue;
  }
  const match = /^npm:(@[^@]+)@([^/]+)\/(.+)$/.exec(value.reference);
  if (match == null) {
    throw new Error(`Unexpected reference for ${key}: ${value.reference}`);
  }
  const [, pkgName, refVersion] = match;
  if (refVersion !== version) {
    throw new Error(`Version mismatch for ${key}: expected ${version}, got ${refVersion}`);
  }
  const tarball = tarballsByName.get(pkgName);
  if (tarball == null) {
    throw new Error(`Missing tarball in manifest for ${pkgName}`);
  }
  const actualHash = crypto
    .createHash("sha256")
    .update(fs.readFileSync(path.join(npmDistDir, tarball)))
    .digest("hex");
  if (actualHash !== value.checksum) {
    throw new Error(
      `Checksum mismatch for ${pkgName}: expected ${value.checksum}, got ${actualHash}`,
    );
  }
  checkedEntries++;
}

if (checkedEntries !== manifest.subPackages.length) {
  throw new Error(
    `Expected ${manifest.subPackages.length} platform entries in plugin.json, got ${checkedEntries}`,
  );
}

const subPkg = getCurrentSubPackageName();
const binName = process.platform === "win32" ? "dprint-plugin-exec.exe" : "dprint-plugin-exec";
const binPath = path.join("node_modules", "@dprint", subPkg, binName);
if (!fs.existsSync(binPath)) {
  throw new Error(`Expected platform binary at ${binPath}`);
}
if (process.platform !== "win32") {
  fs.accessSync(binPath, fs.constants.X_OK);
}

console.log(`Verified @dprint/exec@${version} (${checkedEntries} platforms, binary at ${binPath})`);

function getCurrentSubPackageName() {
  if (process.platform === "win32") {
    return `exec-win32-${process.arch}`;
  }
  if (process.platform === "darwin") {
    return `exec-darwin-${process.arch}`;
  }
  if (process.platform === "linux") {
    return `exec-linux-${process.arch}-glibc`;
  }
  throw new Error(`Unsupported test platform: ${process.platform}-${process.arch}`);
}

function requireEnv(name) {
  const value = process.env[name];
  if (!value) {
    throw new Error(`Missing required environment variable: ${name}`);
  }
  return value;
}
