const IGNORED_COMMIT_PREFIX = /^(bench|build|chore|ci|cleanup|docs|refactor|test)(\([^)]*\))?!?: /;
const VERSION_COMMIT = /^v?[0-9]+\.[0-9]+\.[0-9]+/;

const targetRef = Deno.args[0] ?? "HEAD";
const changelog = await generateChangeLog(targetRef);
const text = `## Changes

${changelog}

## Install

Dependencies:

- Install dprint's CLI >= 0.40.0
- Run \`dprint init\` to create a config file.

Then:

1. Run \`dprint add exec\`, which will add the plugin to your dprint configuration file.
2. Follow the configuration setup instructions found at https://github.com/dprint/dprint-plugin-exec#configuration
`;

console.log(text);

async function generateChangeLog(ref: string): Promise<string> {
  // use `${ref}^` so a tag on `ref` itself doesn't hide the previous release
  const previousTag = await tryGit(["describe", "--tags", "--abbrev=0", `${ref}^`]);
  const range = previousTag != null && previousTag.length > 0 ? `${previousTag}..${ref}` : ref;
  const output = await runGit(["log", "--format=%s", range]);
  return output
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) =>
      line.length > 0
      && !VERSION_COMMIT.test(line)
      && !IGNORED_COMMIT_PREFIX.test(line)
    )
    .map((line) => `- ${line}`)
    .sort()
    .join("\n");
}

async function runGit(args: string[]): Promise<string> {
  const result = await new Deno.Command("git", {
    args,
    stdout: "piped",
    stderr: "piped",
  }).output();
  if (!result.success) {
    throw new Error(
      `git ${args.join(" ")} failed:\n${new TextDecoder().decode(result.stderr)}`,
    );
  }
  return new TextDecoder().decode(result.stdout).trim();
}

async function tryGit(args: string[]): Promise<string | undefined> {
  const result = await new Deno.Command("git", {
    args,
    stdout: "piped",
    stderr: "piped",
  }).output();
  if (!result.success) {
    return undefined;
  }
  return new TextDecoder().decode(result.stdout).trim();
}
