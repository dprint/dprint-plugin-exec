import $ from "jsr:@david/dax@^0.47.0";

interface PackageEntry {
  name: string;
  tarball: string;
}

interface PublishManifest {
  version: string;
  subPackages: PackageEntry[];
  mainPackage: PackageEntry;
}

const distDir = $.path(import.meta.dirname!).join("../npm-dist").resolve();
const manifest = JSON.parse(
  await distDir.join("publish-manifest.json").readText(),
) as PublishManifest;

// publish the per-platform sub-package tarballs first so the main package's
// `optionalDependencies` resolve. Publishing the tarballs directly (rather
// than the directories) guarantees npm uploads the exact bytes whose
// sha256 dprint will verify against the checksum in plugin.json.
for (const pkg of manifest.subPackages) {
  await publishTarball(pkg, manifest.version);
}
await publishTarball(manifest.mainPackage, manifest.version);

async function publishTarball(pkg: PackageEntry, version: string) {
  const tgz = distDir.join(pkg.tarball).toString();
  $.logStep(`Publishing ${pkg.name}@${version}`, tgz);
  if (await isPackagePublished(pkg.name, version)) {
    $.logLight("  Already published.");
    return;
  }
  await $`npm publish --access public --provenance ${tgz}`;
}

async function isPackagePublished(pkgName: string, version: string): Promise<boolean> {
  const result = await new Deno.Command("npm", {
    args: ["info", `${pkgName}@${version}`, "version"],
    stdout: "piped",
    stderr: "null",
  }).output();
  return result.success && new TextDecoder().decode(result.stdout).trim() === version;
}
