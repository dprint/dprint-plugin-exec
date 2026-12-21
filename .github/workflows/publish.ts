#!/usr/bin/env -S deno run -A
import { defineMatrix, expr, job, step, workflow } from "jsr:@david/gagen@^0.8.0";

// Builds, verifies, and publishes the version on main. This is started by the
// Release workflow (release.ts) after it pushes the version bump commit, so
// this run's commit (github.sha) is the commit being released, which is what
// npm provenance names. Everything is verified before anything is tagged or
// published:
//
// 1. prepare: reads the version and fails if it was already tagged
// 2. ci: runs the CI workflow on this commit, which tests it, builds the
//    release artifacts, and drafts the GitHub release
// 3. build-npm, test-npm: build the npm packages from the release artifacts
//    and test installing them against a local Verdaccio registry
// 4. publish: waits for approval in the "release" environment, then publishes
//    the GitHub release (which creates the tag) and the npm packages, in that
//    order
//
// If it fails before publishing, merge the fix and run this workflow on main
// to release the same version again. If publishing fails partway, use "Re-run
// failed jobs", which skips whatever was already published.
//
// npm trusted publishing is configured for publish.generated.yml in the
// "release" environment.

const isExecRepo = "github.repository == 'dprint/dprint-plugin-exec'";
const isMain = "github.ref == 'refs/heads/main'";

// === prepare job ===

const prepareStep = step({
  name: "Resolve version",
  id: "prepare",
  run: [
    `version="$(sed -n 's/^version = "\\(.*\\)"$/\\1/p' Cargo.toml | head -n 1)"`,
    `if [ -z "$version" ]; then`,
    `  echo "::error::Could not find the version in Cargo.toml"`,
    `  exit 1`,
    `fi`,
    `if [ -n "$(git ls-remote --tags origin "refs/tags/$version")" ]; then`,
    `  echo "::error::$version is already tagged. Run the Release workflow to release a new version, or use \\"Re-run failed jobs\\" to finish publishing $version."`,
    `  exit 1`,
    `fi`,
    `echo "Releasing $version from $GITHUB_SHA"`,
    `echo "version=$version" >> "$GITHUB_OUTPUT"`,
    `echo "sha=$GITHUB_SHA" >> "$GITHUB_OUTPUT"`,
  ],
  outputs: ["version", "sha"] as const,
});

const prepareJob = job("prepare", {
  runsOn: "ubuntu-latest",
  if: `${isExecRepo} && ${isMain}`,
  timeoutMinutes: 5,
  permissions: { contents: "read" },
  steps: step(
    { name: "Checkout", uses: "actions/checkout@v6", with: { "persist-credentials": false } },
    prepareStep,
  ),
  outputs: {
    version: prepareStep.outputs.version,
    sha: prepareStep.outputs.sha,
  },
});

const version = prepareJob.outputs.version;
const releaseSha = prepareJob.outputs.sha;
const checkoutRelease = {
  name: "Checkout",
  uses: "actions/checkout@v6",
  with: { ref: releaseSha, "persist-credentials": false },
};

// === ci job ===

const ciJob = job("ci", {
  needs: [prepareJob],
  uses: "./.github/workflows/ci.generated.yml",
  with: {
    release: true,
    ref: releaseSha,
    version,
  },
  secrets: {
    APPLE_CERTIFICATE_BASE64: expr("secrets.APPLE_CERTIFICATE_BASE64"),
    APPLE_CERTIFICATE_PASSWORD: expr("secrets.APPLE_CERTIFICATE_PASSWORD"),
    APPLE_API_KEY_BASE64: expr("secrets.APPLE_API_KEY_BASE64"),
    APPLE_API_KEY_ID: expr("secrets.APPLE_API_KEY_ID"),
    APPLE_API_ISSUER_ID: expr("secrets.APPLE_API_ISSUER_ID"),
  },
  // the most any job in the CI workflow needs (see its draft_release job)
  permissions: {
    contents: "write",
  },
});

// === build-npm job ===

const buildNpmJob = job("build-npm", {
  name: "npm build",
  needs: [prepareJob, ciJob],
  runsOn: "ubuntu-latest",
  timeoutMinutes: 30,
  permissions: { contents: "read" },
  steps: step(
    checkoutRelease,
    { uses: "denoland/setup-deno@v2" },
    {
      name: "Install Node",
      uses: "actions/setup-node@v6",
      with: { "node-version": "24.x" },
    },
    {
      name: "Download release artifacts",
      uses: "actions/download-artifact@v8",
      with: { pattern: "*-artifacts", path: "release-zips", "merge-multiple": true },
    },
    {
      name: "Build npm packages",
      run:
        "deno run --minimum-dependency-age=0 -A scripts/create_npm_packages.ts --zips-dir release-zips",
    },
    {
      name: "Tar npm dist",
      run: "tar cf npm-dist.tar npm-dist/*.tgz npm-dist/publish-manifest.json",
    },
    {
      // kept around long enough to approve the release
      name: "Upload npm dist",
      uses: "actions/upload-artifact@v7",
      with: {
        name: "npm-dist",
        path: "npm-dist.tar",
        "retention-days": 7,
        "if-no-files-found": "error",
      },
    },
  ),
});

// === test-npm job ===

const testMatrix = defineMatrix({
  runner: ["ubuntu-latest", "macos-latest", "windows-latest"],
});

const testNpmJob = job("test-npm", {
  name: `npm test (${testMatrix.runner})`,
  needs: [prepareJob, buildNpmJob],
  runsOn: testMatrix.runner,
  timeoutMinutes: 15,
  permissions: { contents: "read" },
  strategy: { matrix: testMatrix, failFast: false },
  defaults: { run: { shell: "bash" } },
  steps: step(
    checkoutRelease,
    { name: "Install Node", uses: "actions/setup-node@v6", with: { "node-version": "24.x" } },
    {
      name: "Download npm dist",
      uses: "actions/download-artifact@v8",
      with: { name: "npm-dist" },
    },
    { name: "Extract npm dist", run: "tar xf npm-dist.tar" },
    {
      name: "Write Verdaccio config",
      run: `mkdir -p "${expr("runner.temp")}/verdaccio/storage"
cat > "${expr("runner.temp")}/verdaccio/config.yaml" << 'HEREDOC'
storage: ./storage
uplinks: {}
packages:
  '@dprint/*':
    access: $all
    publish: $all
  '**':
    access: $all
    publish: $all
max_body_size: 200mb
log: { type: stdout, format: pretty, level: warn }
HEREDOC`,
    },
    {
      // install separately so package download/extraction (slow on Windows)
      // doesn't eat into the startup readiness timeout
      name: "Install Verdaccio",
      run: "npm install --global verdaccio@6",
    },
    {
      name: "Start Verdaccio",
      run: `verdaccio \\
  --config "${expr("runner.temp")}/verdaccio/config.yaml" --listen 4873 \\
  > "${expr("runner.temp")}/verdaccio/verdaccio.log" 2>&1 &
ready=false
for i in $(seq 1 60); do
  if curl -s http://localhost:4873/-/ping > /dev/null 2>&1; then
    echo "Verdaccio is ready"
    ready=true
    break
  fi
  sleep 1
done
if [ "$ready" != "true" ]; then
  echo "::error::Verdaccio failed to start"
  cat "${expr("runner.temp")}/verdaccio/verdaccio.log" || true
  exit 1
fi`,
    },
    {
      name: "Configure npm to use Verdaccio",
      run: [
        "npm config set registry http://localhost:4873/",
        "npm config set //localhost:4873/:_authToken dummy-token",
      ],
    },
    {
      name: "Publish packages to Verdaccio",
      run: [
        `node -e 'const m = require("./npm-dist/publish-manifest.json"); for (const p of [...m.subPackages, m.mainPackage]) console.log(p.tarball);' | tr -d '\\r' | while IFS= read -r tgz; do`,
        `  echo "Publishing $tgz to Verdaccio..."`,
        // leading "./" prevents npm from treating "npm-dist/<file>" as a GitHub repo shorthand
        `  npm publish --registry http://localhost:4873/ "./npm-dist/$tgz"`,
        `done`,
      ],
    },
    {
      name: "Test npm install @dprint/exec",
      env: {
        VERSION: version,
        NPM_DIST_DIR: `${expr("github.workspace")}/npm-dist`,
      },
      run: [
        `TEST_DIR="${expr("runner.temp")}/npm-test"`,
        `mkdir -p "$TEST_DIR"`,
        `cd "$TEST_DIR"`,
        `npm init -y`,
        `npm install "@dprint/exec@${version}"`,
        `node "$GITHUB_WORKSPACE/.github/scripts/verify_npm_install.mjs"`,
      ],
    },
  ),
});

// === publish job ===

// Everything has been built and verified at this point. The job runs in the
// "release" environment, which requires approval, so nothing is published or
// tagged until the release is approved, and npm trusted publishing can be
// restricted to this environment. Rejecting it leaves the version untagged and
// unpublished.
//
// It's a single job so one approval covers everything. Each step skips what
// was already published so a failed run can be re-run. The GitHub release goes
// first so that once anything is published the version is tagged, which stops
// it from being released again from a different commit.
const publishJob = job("publish", {
  name: "publish",
  needs: [prepareJob, ciJob, buildNpmJob, testNpmJob],
  runsOn: "ubuntu-latest",
  timeoutMinutes: 30,
  environment: "release",
  // contents: publishing the draft GitHub release (which creates the tag).
  // actions: reading the environment's protection rules.
  // id-token: npm trusted publishing (--provenance).
  permissions: { contents: "write", actions: "read", "id-token": "write" },
  steps: step(
    {
      // GitHub creates a missing environment without any protection rules, so
      // this fails closed when nothing required an approval
      name: "Ensure the release was approved",
      env: { GH_TOKEN: expr("secrets.GITHUB_TOKEN") },
      run: [
        `rules="$(gh api "repos/$GITHUB_REPOSITORY/environments/release" --jq '[.protection_rules[].type] | join(",")')"`,
        `echo "release environment protection rules: $rules"`,
        `case ",$rules," in`,
        `  *,required_reviewers,*) echo "Publishing ${version}" ;;`,
        `  *) echo "The release environment must require reviewers."; exit 1 ;;`,
        `esac`,
      ],
    },
    {
      name: "Publish GitHub release",
      env: { GH_TOKEN: expr("secrets.GITHUB_TOKEN"), VERSION: version },
      run: [
        `is_draft="$(gh release view "$VERSION" --repo "$GITHUB_REPOSITORY" --json isDraft --jq .isDraft)"`,
        `if [ "$is_draft" = "true" ]; then`,
        `  gh release edit "$VERSION" --repo "$GITHUB_REPOSITORY" --draft=false`,
        `else`,
        `  echo "Already published."`,
        `fi`,
      ],
    },
    checkoutRelease,
    { uses: "denoland/setup-deno@v2" },
    {
      name: "Install Node",
      uses: "actions/setup-node@v6",
      with: { "node-version": "24.x", "registry-url": "https://registry.npmjs.org" },
    },
    {
      name: "Download npm dist",
      uses: "actions/download-artifact@v8",
      with: { name: "npm-dist" },
    },
    { name: "Extract npm dist", run: "tar xf npm-dist.tar" },
    { name: "Publish npm packages", run: "deno run -A scripts/publish_npm_packages.ts" },
  ),
});

// === generate ===

workflow({
  name: "Release build and publish",
  on: {
    // started by the Release workflow (release.ts), or directly on main to
    // release the current version again after a failed attempt
    workflow_dispatch: {},
  },
  permissions: {},
  // one release at a time. Not cancelled so a release waiting for approval
  // isn't replaced by a new run.
  concurrency: { group: "release", cancelInProgress: false },
  jobs: [
    prepareJob,
    ciJob,
    buildNpmJob,
    testNpmJob,
    publishJob,
  ],
}).writeOrLint({
  filePath: new URL("./publish.generated.yml", import.meta.url),
  header: "# GENERATED BY ./publish.ts -- DO NOT DIRECTLY EDIT",
  pinDeps: true,
});
