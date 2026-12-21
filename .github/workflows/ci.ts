#!/usr/bin/env -S deno run -A
import {
  conditions,
  defineMatrix,
  expr,
  fromJSON,
  job,
  step,
  workflow,
} from "jsr:@david/gagen@^0.8.0";

enum OperatingSystem {
  Macx86 = "macos-15-intel",
  MacArm = "macos-latest",
  Windows = "windows-latest",
  Linux = "ubuntu-22.04",
}

interface ProfileData {
  os: OperatingSystem;
  target: string;
  cross?: boolean;
  runTests?: boolean;
  /** Also build this target on PRs. Every other target only builds on main, releases, and PRs with the full CI label. */
  runOnPr?: boolean;
  /**
   * Build by running cargo directly inside this Docker image. Used for targets
   * cross doesn't provide an image for (e.g. riscv64gc/powerpc64le musl), where the image
   * already bundles the toolchain.
   */
  muslCrossImage?: string;
  /**
   * Build the release binary with cargo-zigbuild targeting this glibc version
   * so the published binary runs on older distros regardless of the runner's
   * glibc (dprint/dprint#796).
   */
  zigbuildGlibc?: string;
}

const profileDataItems: ProfileData[] = [{
  os: OperatingSystem.Macx86,
  target: "x86_64-apple-darwin",
  runTests: true,
}, {
  os: OperatingSystem.MacArm,
  target: "aarch64-apple-darwin",
  runTests: true,
  runOnPr: true,
}, {
  os: OperatingSystem.Windows,
  target: "x86_64-pc-windows-msvc",
  runTests: true,
  runOnPr: true,
}, {
  // windows arm: cross-compiled on the x64 windows runner, which ships the
  // MSVC ARM64 cross tools. can't execute on the x64 runner, so no tests.
  os: OperatingSystem.Windows,
  target: "aarch64-pc-windows-msvc",
}, {
  os: OperatingSystem.Linux,
  target: "x86_64-unknown-linux-gnu",
  runTests: true,
  runOnPr: true,
  // glibc 2.17 matches Rust's own minimum for this target (CentOS 7+)
  zigbuildGlibc: "2.17",
}, {
  os: OperatingSystem.Linux,
  target: "x86_64-unknown-linux-musl",
}, {
  os: OperatingSystem.Linux,
  target: "aarch64-unknown-linux-gnu",
  zigbuildGlibc: "2.17",
}, {
  os: OperatingSystem.Linux,
  target: "aarch64-unknown-linux-musl",
}, {
  os: OperatingSystem.Linux,
  cross: true,
  target: "riscv64gc-unknown-linux-gnu",
}, {
  // cross has no riscv64gc musl image, so build directly in the prebuilt
  // rust-musl-cross toolchain image instead (see the "Build musl image" steps).
  os: OperatingSystem.Linux,
  target: "riscv64gc-unknown-linux-musl",
  muslCrossImage: "ghcr.io/rust-cross/rust-musl-cross:riscv64gc-musl",
}, {
  os: OperatingSystem.Linux,
  cross: true,
  target: "loongarch64-unknown-linux-gnu",
}, {
  os: OperatingSystem.Linux,
  cross: true,
  target: "loongarch64-unknown-linux-musl",
}, {
  // ppc64le: built with cross, which provides an image for this target.
  os: OperatingSystem.Linux,
  cross: true,
  target: "powerpc64le-unknown-linux-gnu",
}, {
  // cross has no powerpc64le musl image, so build directly in the prebuilt
  // rust-musl-cross toolchain image instead (see the "Build musl image" steps).
  os: OperatingSystem.Linux,
  target: "powerpc64le-unknown-linux-musl",
  muslCrossImage: "ghcr.io/rust-cross/rust-musl-cross:powerpc64le-musl",
}, {
  // android (Termux): built with cross using its built-in NDK image. bionic
  // libc, so there's only the one variant per arch (no gnu/musl split).
  os: OperatingSystem.Linux,
  cross: true,
  target: "aarch64-linux-android",
}, {
  os: OperatingSystem.Linux,
  cross: true,
  target: "x86_64-linux-android",
}, {
  // s390x (IBM Z): built with cross, which provides an image for this target.
  os: OperatingSystem.Linux,
  cross: true,
  target: "s390x-unknown-linux-gnu",
}, {
  // freebsd: built with cross against its FreeBSD 13 sysroot.
  os: OperatingSystem.Linux,
  cross: true,
  target: "x86_64-unknown-freebsd",
}, {
  // aarch64 freebsd is a tier 3 Rust target with no prebuilt std, so cross
  // builds std from source (see the build-std setup step).
  os: OperatingSystem.Linux,
  cross: true,
  target: "aarch64-unknown-freebsd",
}];

const profiles = profileDataItems.map((profile) => {
  return {
    ...profile,
    artifactsName: `${profile.target}-artifacts`,
    zipFileName: `dprint-plugin-exec-${profile.target}.zip`,
    zipChecksumEnvVarName: `ZIP_CHECKSUM_${profile.target.toUpperCase().replaceAll("-", "_")}`,
  };
});

// set when the release workflow (publish.ts) calls this workflow to build and
// test the release commit before anything is tagged or published
const isRelease = expr("inputs.release").equals(true);
const isNotRelease = isRelease.not();
// the commit to build, which for a release is the version bump commit pushed
// after the release workflow started. Empty otherwise, which checks out the
// commit that triggered the run.
const checkoutRef = expr("inputs.ref");
const releaseVersion = expr("inputs.version");
// adding this label to a PR runs everything that runs on main
const fullCiLabel = "ci:full";
const isFullCi = conditions.isPr().not().or(conditions.hasPrLabel(fullCiLabel));

const matrixConfigs = profiles.map((profile) => ({
  os: profile.os,
  run_tests: (profile.runTests ?? false).toString(),
  target: profile.target,
  cross: (profile.cross ?? false).toString(),
  musl_image: profile.muslCrossImage ?? "",
  zigbuild_glibc: profile.zigbuildGlibc ?? "",
  // build and test through cargo-zigbuild for zigbuild targets so the test
  // suite links (and runs) binaries the same way as the published ones
  cargo: profile.zigbuildGlibc != null ? "cargo-zigbuild" : "cargo",
  cargo_target: profile.zigbuildGlibc != null
    ? `${profile.target}.${profile.zigbuildGlibc}`
    : profile.target,
}));
const prMatrixConfigs = matrixConfigs.filter((_, i) => profiles[i].runOnPr);

const matrix = defineMatrix({
  // only build the main windows, linux, and mac targets on PRs to keep them fast
  config: fromJSON(
    isFullCi
      .then(JSON.stringify(matrixConfigs))
      .else(JSON.stringify(prMatrixConfigs)),
  ),
});

const target = expr("matrix.config.target");
const os = expr("matrix.config.os");
const cross = expr("matrix.config.cross");
const muslImage = expr("matrix.config.musl_image");
const runTests = expr("matrix.config.run_tests");

const isCross = cross.equals("true");
const isNotCross = cross.notEquals("true");
const isMuslImage = muslImage.notEquals("");
const isNotMuslImage = muslImage.equals("");
const zigbuildGlibc = expr("matrix.config.zigbuild_glibc");
const isZigbuild = zigbuildGlibc.notEquals("");
const isMac = os.equals(OperatingSystem.MacArm).or(os.equals(OperatingSystem.Macx86));

// Verifies the binary only requires symbols up to the targeted glibc version
// so a too-new requirement never makes it into a release (dprint/dprint#796).
// readelf is used instead of objdump because it works on foreign-arch ELF
// files (the aarch64 binary is checked on the x86_64 runner).
function glibcCheckRun(profileDir: "debug" | "release"): string[] {
  return [
    `max_glibc=$(readelf -W --dyn-syms target/${target}/${profileDir}/dprint-plugin-exec | grep -oE 'GLIBC_[0-9]+\\.[0-9]+' | sed 's/GLIBC_//' | sort -uV | tail -1)`,
    `echo "Binary requires glibc $max_glibc (max allowed: ${zigbuildGlibc})"`,
    `test "$(printf '%s\\n%s\\n' "$max_glibc" "${zigbuildGlibc}" | sort -V | tail -1)" = "${zigbuildGlibc}"`,
  ];
}

const preReleaseSteps = profiles.map((profile) => {
  function getRunSteps() {
    switch (profile.os) {
      case OperatingSystem.MacArm:
      case OperatingSystem.Macx86:
      case OperatingSystem.Linux:
        return [
          `cd target/${profile.target}/release`,
          `zip -r ${profile.zipFileName} dprint-plugin-exec`,
          `echo "ZIP_CHECKSUM=$(shasum -a 256 ${profile.zipFileName} | awk '{print $1}')" >> "$GITHUB_OUTPUT"`,
        ];
      case OperatingSystem.Windows:
        return [
          `Compress-Archive -CompressionLevel Optimal -Force -Path target/${profile.target}/release/dprint-plugin-exec.exe -DestinationPath target/${profile.target}/release/${profile.zipFileName}`,
          `echo "ZIP_CHECKSUM=$(shasum -a 256 target/${profile.target}/release/${profile.zipFileName} | awk '{print $1}')" >> "$GITHUB_OUTPUT"`,
        ];
    }
  }
  return step({
    id: `pre_release_${profile.target.replaceAll("-", "_")}`,
    name: `Pre-release (${profile.target})`,
    if: target.equals(profile.target).and(isRelease),
    outputs: ["ZIP_CHECKSUM"],
    run: getRunSteps(),
  });
});

const buildJob = job("build", {
  name: target,
  runsOn: os,
  timeoutMinutes: 60,
  permissions: { contents: "read" },
  strategy: { matrix },
  outputs: Object.fromEntries(
    profiles.map((profile, i) => [
      profile.zipChecksumEnvVarName,
      preReleaseSteps[i].outputs.ZIP_CHECKSUM,
    ]),
  ),
  env: {
    // disabled to reduce ./target size and generally it's slower enabled
    CARGO_INCREMENTAL: 0,
    RUST_BACKTRACE: "full",
  },
  steps: [
    {
      name: "Prepare git",
      run: [
        "git config --global core.autocrlf false",
        "git config --global core.eol lf",
      ],
    },
    {
      name: "Checkout",
      uses: "actions/checkout@v6",
      with: { ref: checkoutRef, "persist-credentials": false },
    },
    { uses: "dsherret/rust-toolchain-file@v1" },
    {
      name: "Cache cargo",
      if: isNotRelease,
      uses: "Swatinem/rust-cache@v2",
      with: { key: target },
    },
    { uses: "denoland/setup-deno@v2" },
    {
      name: "Setup (Linux x86_64-musl)",
      if: target.equals("x86_64-unknown-linux-musl"),
      run: [
        "sudo apt update",
        "sudo apt install musl musl-dev musl-tools",
        "rustup target add x86_64-unknown-linux-musl",
      ],
    },
    {
      // no cross gcc needed -- zigbuild provides the cross linker
      name: "Setup (Linux aarch64)",
      if: target.equals("aarch64-unknown-linux-gnu"),
      run: ["rustup target add aarch64-unknown-linux-gnu"],
    },
    {
      name: "Setup (Linux aarch64-musl)",
      if: target.equals("aarch64-unknown-linux-musl"),
      run: [
        "sudo apt update",
        "sudo apt install gcc-aarch64-linux-gnu musl musl-dev musl-tools",
        "rustup target add aarch64-unknown-linux-musl",
      ],
    },
    {
      name: "Setup (Windows aarch64)",
      if: target.equals("aarch64-pc-windows-msvc"),
      run: ["rustup target add aarch64-pc-windows-msvc"],
    },
    {
      name: "Setup cross",
      if: isCross,
      run:
        "cargo install cross --git https://github.com/cross-rs/cross --rev 4090beca3cfffa44371a5bba524de3a578aa46c3",
    },
    {
      // aarch64 freebsd has no prebuilt std, so have cross build it from source.
      // -Zbuild-std is nightly only, so RUSTC_BOOTSTRAP allows it on the pinned
      // stable toolchain in order to build with the same compiler as every other
      // target. cross refuses build-std on a non-nightly rustup toolchain, so
      // it's told the toolchain is custom, which means it won't install
      // rust-src itself.
      name: "Setup build-std (aarch64 FreeBSD)",
      if: target.equals("aarch64-unknown-freebsd"),
      run: [
        "rustup component add rust-src",
        `echo "RUSTC_BOOTSTRAP=1" >> "$GITHUB_ENV"`,
        `echo "CROSS_CUSTOM_TOOLCHAIN=1" >> "$GITHUB_ENV"`,
        // panic_abort is needed because the release profile uses panic = "abort"
        `echo "CROSS_BUILD_STD=std,panic_abort" >> "$GITHUB_ENV"`,
        `echo "CROSS_BUILD_ENV_PASSTHROUGH=RUSTC_BOOTSTRAP" >> "$GITHUB_ENV"`,
      ],
    },
    {
      name: "Setup zig",
      if: isZigbuild,
      uses: "mlugg/setup-zig@v2",
      with: { version: "0.15.1" },
    },
    {
      name: "Setup cargo-zigbuild",
      if: isZigbuild,
      run: "cargo install cargo-zigbuild --locked --version 0.23.0",
    },
    {
      name: "Build (Debug)",
      if: isNotCross.and(isNotMuslImage).and(isNotRelease),
      run:
        "${{matrix.config.cargo}} build --locked --all-targets --target ${{matrix.config.cargo_target}}",
    },
    {
      name: "Check glibc requirement (Debug)",
      if: isZigbuild.and(isNotRelease),
      run: glibcCheckRun("debug"),
    },
    {
      name: "Build release",
      if: isNotCross.and(isNotMuslImage).and(isRelease),
      run:
        "${{matrix.config.cargo}} build --locked --all-targets --target ${{matrix.config.cargo_target}} --release",
    },
    {
      name: "Build cross (Debug)",
      if: isCross.and(isNotRelease),
      run: "cross build --locked --target ${{matrix.config.target}}",
    },
    {
      name: "Build cross (Release)",
      if: isCross.and(isRelease),
      run: "cross build --locked --target ${{matrix.config.target}} --release",
    },
    {
      // build inside the rust-musl-cross image, which bundles the musl
      // toolchain and runs as root, so it can install the pinned toolchain into
      // its own /root/.rustup -- the reason this can't go through cross, which
      // runs as the non-root host user. `rustup target add` is required because
      // rust-toolchain.toml pins a channel that rustup installs fresh, without
      // the target's std (only the image's default toolchain has it baked in).
      // The output is chown'd back so later steps can read and zip it.
      name: "Build musl image (Debug)",
      if: isMuslImage.and(isNotRelease),
      run: [
        `docker run --rm -v "$GITHUB_WORKSPACE":/home/rust/src -w /home/rust/src \${{matrix.config.musl_image}} bash -c "rustup target add \${{matrix.config.target}} && cargo build --locked --target \${{matrix.config.target}}"`,
        `sudo chown -R "$(id -u):$(id -g)" "$GITHUB_WORKSPACE/target"`,
      ],
    },
    {
      name: "Build musl image (Release)",
      if: isMuslImage.and(isRelease),
      run: [
        `docker run --rm -v "$GITHUB_WORKSPACE":/home/rust/src -w /home/rust/src \${{matrix.config.musl_image}} bash -c "rustup target add \${{matrix.config.target}} && cargo build --locked --target \${{matrix.config.target}} --release"`,
        `sudo chown -R "$(id -u):$(id -g)" "$GITHUB_WORKSPACE/target"`,
      ],
    },
    {
      name: "Lint",
      if: target.equals("x86_64-unknown-linux-gnu"),
      run: "cargo clippy",
    },
    {
      name: "Lint workflow generation",
      if: target.equals("x86_64-unknown-linux-gnu"),
      run: [
        "./.github/workflows/ci.ts --lint",
        "./.github/workflows/publish.ts --lint",
        "./.github/workflows/release.ts --lint",
      ],
    },
    {
      name: "Test (Debug)",
      if: runTests.equals("true").and(isNotRelease),
      run:
        "${{matrix.config.cargo}} test --locked --target ${{matrix.config.cargo_target}} --all-features",
    },
    {
      name: "Test (Release)",
      if: runTests.equals("true").and(isRelease),
      run:
        "${{matrix.config.cargo}} test --locked --target ${{matrix.config.cargo_target}} --all-features --release",
    },
    {
      // runs after the tests so this checks the exact binary that gets zipped,
      // even if a test step rebuilds it
      name: "Check glibc requirement (Release)",
      if: isZigbuild.and(isRelease),
      run: glibcCheckRun("release"),
    },
    {
      name: "Sign and notarize (macOS)",
      if: isMac.and(isRelease),
      env: {
        APPLE_CERTIFICATE_BASE64: expr("secrets.APPLE_CERTIFICATE_BASE64"),
        APPLE_CERTIFICATE_PASSWORD: expr("secrets.APPLE_CERTIFICATE_PASSWORD"),
        APPLE_API_KEY_BASE64: expr("secrets.APPLE_API_KEY_BASE64"),
        APPLE_API_KEY_ID: expr("secrets.APPLE_API_KEY_ID"),
        APPLE_API_ISSUER_ID: expr("secrets.APPLE_API_ISSUER_ID"),
      },
      run:
        `./.github/scripts/sign_and_notarize_macos.sh target/${target}/release/dprint-plugin-exec`,
    },
    ...preReleaseSteps,
    ...profiles.map((profile) => ({
      name: `Upload artifacts (${profile.target})`,
      if: target.equals(profile.target).and(isRelease),
      uses: "actions/upload-artifact@v7",
      with: {
        name: profile.artifactsName,
        path: `target/${profile.target}/release/${profile.zipFileName}`,
      },
    })),
  ],
});

const draftReleaseJob = job("draft_release", {
  name: "draft_release",
  if: isRelease,
  needs: [buildJob],
  runsOn: "ubuntu-latest",
  timeoutMinutes: 35,
  permissions: { contents: "write" },
  steps: [
    {
      // full history so the release notes script can reach the previous tag
      name: "Checkout",
      uses: "actions/checkout@v6",
      with: { ref: checkoutRef, "fetch-depth": 0, "persist-credentials": false },
    },
    {
      name: "Download artifacts",
      uses: "actions/download-artifact@v8",
      with: { pattern: "*-artifacts" },
    },
    { uses: "denoland/setup-deno@v2" },
    {
      name: "Move downloaded artifacts to root directory",
      run: profiles.map((profile) => `mv ${profile.artifactsName}/${profile.zipFileName} .`),
    },
    {
      name: "Output checksums",
      run: profiles.map((profile) =>
        `echo "${profile.zipFileName}: ${buildJob.outputs[profile.zipChecksumEnvVarName]}"`
      ),
    },
    {
      name: "Create plugin file",
      run:
        "deno run --minimum-dependency-age=0 --allow-read=. --allow-write=. scripts/create_plugin_file.ts",
    },
    {
      name: "Update Config Schema",
      run: [
        "# set the version of the config schema and add the overview of the plugin's page on dprint.dev",
        `deno run -A --minimum-dependency-age=0 jsr:@dprint/automation@0.16.0/tasks/release-schema deployment/schema.json ${releaseVersion} --npm @dprint/exec`,
      ],
    },
    {
      name: "Create release notes",
      run:
        "deno run -A ./scripts/generate_release_notes.ts > ${{ github.workspace }}-CHANGELOG.txt",
    },
    {
      // a draft left over from an earlier attempt at releasing this version
      // would otherwise stick around next to the new one
      name: "Delete previous draft release",
      env: {
        GH_TOKEN: expr("secrets.GITHUB_TOKEN"),
        VERSION: releaseVersion,
      },
      run: [
        `is_draft="$(gh release view "$VERSION" --repo "$GITHUB_REPOSITORY" --json isDraft --jq .isDraft 2>/dev/null || true)"`,
        `if [ "$is_draft" = "true" ]; then`,
        `  gh release delete "$VERSION" --repo "$GITHUB_REPOSITORY" --yes`,
        `fi`,
      ],
    },
    {
      // the tag doesn't exist yet. Publishing the draft at the end of the
      // release workflow creates it on this commit, and uploading to a draft
      // first is also what immutable releases require.
      name: "Draft release",
      env: {
        GH_TOKEN: expr("secrets.GITHUB_TOKEN"),
        VERSION: releaseVersion,
        RELEASE_SHA: checkoutRef,
      },
      run: [
        `gh release create "$VERSION" --repo "$GITHUB_REPOSITORY" --draft --target "$RELEASE_SHA" --title "$VERSION"`,
        "--notes-file ${{ github.workspace }}-CHANGELOG.txt",
        ...profiles.map((profile) => profile.zipFileName),
        "plugin.json",
        "deployment/schema.json",
      ].join(" \\\n  "),
    },
  ],
});

workflow({
  name: "CI",
  on: {
    pull_request: {
      branches: ["main"],
      // labeled so that adding the full CI label starts a run
      types: ["opened", "synchronize", "reopened", "labeled"],
    },
    push: { branches: ["main"] },
    // called by the release workflow (publish.ts)
    workflow_call: {
      inputs: {
        release: {
          type: "boolean",
          description: "Build the release artifacts and draft the GitHub release",
          default: false,
        },
        ref: { type: "string", description: "Commit to build", default: "" },
        version: { type: "string", description: "Version being released", default: "" },
      },
      secrets: {
        APPLE_CERTIFICATE_BASE64: {
          description: "Base64-encoded Developer ID Application .p12 certificate",
          required: true,
        },
        APPLE_CERTIFICATE_PASSWORD: {
          description: "Password for the Developer ID Application .p12 certificate",
          required: true,
        },
        APPLE_API_KEY_BASE64: {
          description: "Base64-encoded App Store Connect API .p8 private key",
          required: true,
        },
        APPLE_API_KEY_ID: {
          description: "App Store Connect API key ID",
          required: true,
        },
        APPLE_API_ISSUER_ID: {
          description: "App Store Connect API issuer ID",
          required: true,
        },
      },
    },
  },
  permissions: {},
  concurrency: {
    // https://stackoverflow.com/a/72408109/188246
    group: "${{ github.workflow }}-${{ github.event.pull_request.number || github.ref }}",
    cancelInProgress: true,
  },
  jobs: [buildJob, draftReleaseJob],
}).writeOrLint({
  filePath: new URL("./ci.generated.yml", import.meta.url),
  header: "# GENERATED BY ./ci.ts -- DO NOT DIRECTLY EDIT",
  pinDeps: true,
});
