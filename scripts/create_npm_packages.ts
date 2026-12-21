import { $, CargoToml, getChecksum, processPlugin } from "jsr:@dprint/automation@0.12.4";

const pluginName = "dprint-plugin-exec";
const mainPackageName = "@dprint/exec";
const outDir = "npm-dist";
// where the platform zips are extracted before being repacked as npm sub-packages.
const extractDir = "npm-binaries";

const platforms: processPlugin.Platform[] = [
  "darwin-aarch64",
  "darwin-x86_64",
  "linux-aarch64",
  "linux-aarch64-musl",
  "linux-x86_64",
  "linux-x86_64-musl",
  "linux-riscv64",
  "linux-riscv64-musl",
  "linux-loongarch64",
  "linux-loongarch64-musl",
  "linux-powerpc64",
  "linux-powerpc64-musl",
  "linux-s390x",
  "android-aarch64",
  "android-x86_64",
  "freebsd-aarch64",
  "freebsd-x86_64",
  "windows-x86_64",
  "windows-aarch64",
];

const zipsDirArg = parseZipsDir(Deno.args);
const rootDir = $.path(import.meta.dirname!).join("..");
const zipsRoot = zipsDirArg != null ? $.path(zipsDirArg).resolve() : rootDir;
const outRoot = rootDir.join(outDir);
const extractRoot = rootDir.join(extractDir);
const version = new CargoToml(rootDir.join("Cargo.toml")).version();

await removeIfExists(outRoot.toString());
await removeIfExists(extractRoot.toString());
extractRoot.mkdirSync({ recursive: true });

const platformInputs = await Promise.all(platforms.map(async (platform) => {
  const zipPath = zipsRoot.join(
    processPlugin.getStandardZipFileName(pluginName, platform),
  );
  const platformDir = extractRoot.join(platform);
  platformDir.mkdirSync({ recursive: true });
  await $`unzip -o ${zipPath.toString()} -d ${platformDir.toString()}`.quiet();
  const binaryName = platform.startsWith("windows-") ? `${pluginName}.exe` : pluginName;
  return {
    platform,
    binaryPath: platformDir.join(binaryName).toString(),
  };
}));

const result = await processPlugin.createDprintOrgNpmPackages({
  pluginName,
  mainPackageName,
  version,
  outDir: outRoot.toString(),
  platforms: platformInputs,
  packageJsonExtra: {
    description: "Execute a CLI as a dprint plugin to format code.",
    license: "MIT",
    repository: {
      type: "git",
      url: "git+https://github.com/dprint/dprint-plugin-exec.git",
    },
    homepage: "https://github.com/dprint/dprint-plugin-exec",
  },
});

// hash the main tarball so callers can inspect the exact bytes dprint verifies
const mainPackageChecksum = await getChecksum(await Deno.readFile(result.mainPackageTarball));

// store filenames relative to npm-dist so the manifest stays portable across
// jobs and runners when npm-dist is passed via workflow artifacts
const subPackages = await Promise.all(
  result.subPackageDirs.map(async (dir, i) => {
    const pkgJson = JSON.parse(await Deno.readTextFile(`${dir}/package.json`)) as {
      name: string;
    };
    return {
      name: pkgJson.name,
      tarball: $.path(result.subPackageTarballs[i]).basename(),
    };
  }),
);
const mainPackage = {
  name: mainPackageName,
  tarball: $.path(result.mainPackageTarball).basename(),
};

// emit a manifest so publish_npm_packages.ts knows the order, package names,
// and tarballs to publish without having to re-derive them from the directory.
await Deno.writeTextFile(
  outRoot.join("publish-manifest.json").toString(),
  JSON.stringify(
    {
      mainPackageName,
      version,
      subPackages,
      mainPackage,
      mainPackageChecksum,
    },
    undefined,
    2,
  ) + "\n",
);

console.log("Main package tarball:", result.mainPackageTarball);
console.log("Sub-package tarballs:");
for (const tgz of result.subPackageTarballs) {
  console.log("  " + tgz);
}

function parseZipsDir(args: string[]): string | undefined {
  let zipsDir: string | undefined;
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === "--zips-dir") {
      const value = args[++i];
      if (value == null) {
        throw new Error("Expected a directory path after --zips-dir.");
      }
      zipsDir = value;
    } else {
      throw new Error(`Unexpected argument: ${arg}`);
    }
  }
  return zipsDir;
}

async function removeIfExists(path: string) {
  try {
    await Deno.remove(path, { recursive: true });
  } catch (err) {
    if (!(err instanceof Deno.errors.NotFound)) {
      throw err;
    }
  }
}
