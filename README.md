# dprint-plugin-exec

[![npm version](https://img.shields.io/npm/v/@dprint/exec.svg)](https://www.npmjs.com/package/@dprint/exec)

Plugin that formats code via mostly any formatting CLI found on the host machine.

This plugin executes CLI commands to format code via stdin (recommended) or via a file path.

## Install

1. Install [dprint](https://dprint.dev/install/)
2. `dprint init`
3. `dprint add exec`

## Configuration

1. Add general configuration if desired (shown below).
1. Add binaries similar to what's shown below and specify what file extensions they match via a `exts` property.

```jsonc
{
  // ...etc...
  "exec": {
    // lets the plugin know the cwd, see https://dprint.dev/config/#configuration-variables
    "cwd": "${configDir}",

    // general config (optional -- shown are the defaults)
    "lineWidth": 120,
    "indentWidth": 2,
    "useTabs": false,
    "cacheKey": "1",
    "timeout": 30,

    // now define your commands, for example...
    "commands": [{
      "command": "rustfmt",
      "exts": ["rs"],
    }, {
      "command": "java -jar formatter.jar {{file_path}}",
      "exts": ["java"],
    }, {
      "command": "yapf",
      "exts": ["py"],
    }],
  },
  "plugins": [
    // run `dprint add exec` to add the latest exec plugin's url here
  ],
}
```

General config:

- `cacheKey` - Optional value used to bust dprint's incremental cache (ex. provide `"1"`). This is useful if you want to force formatting to occur because the underlying command's code has changed.
  - If you want to automatically calculate the cache key, consider using `command.cacheKeyFiles`.
- `timeout` - Number of seconds to allow an executable format to occur before a timeout error occurs (default: `30`).
- `cwd` - Recommend setting this to `${configDir}` to force it to use the cwd of the current config file.

Command config:

- `command` - Command to execute.
- `exts` - Array of file extensions to format with this command.
- `fileNames` - Array of file names to format with this command (useful for files without extensions).
- `associations` - File patterns to format with this command. If specified, then you MUST specify associations on this plugin's config as well.
  - You may have associations match multiple binaries in order to format a file with multiple binaries instead of just one. The order in the config file will dictate the order the formatting occurs in.
- `stdin` - If the text should be provided via stdin (default: `true`)
- `cwd` - Current working directory to use when launching this command (default: dprint's cwd or the root `cwd` setting if set)
- `cacheKeyFiles` - A list of paths (relative to `cwd`) to files used to automatically compute a `cacheKey`. This allows automatic invalidation of dprint's incremental cache when any of these files are changed.
- `setupCommand` - Command to run a single time before this command formats its first file. It runs to completion before any formatting starts, which is useful for one-time setup that would otherwise race when formatting in parallel (ex. installing a toolchain). It is only run when a file actually matches this command, runs in the command's `cwd` and is not subject to the `timeout`. If formatting is cancelled while it runs, it keeps running, and the next file that matches this command waits for it rather than running it again. If it fails, the files waiting for it all get that failure, and it runs again for the next file. It's stopped if dprint exits while it runs. It does not support command templates.

Command templates (ex. see the prettier example below):

- `{{file_path}}` - File path being formatted. For a file dprint matched by its [shebang](https://dprint.dev/config/#shebangs), this is the path of the file on disk and not the path with the extension that dprint provides to plugins.
- `{{file_path_with_ext}}` - File path being formatted as dprint provides it. This is the same as `{{file_path}}` except for a file dprint matched by its [shebang](https://dprint.dev/config/#shebangs), where it has `.dprint-ext-added.<ext>` added to it (ex. `build.dprint-ext-added.sh` for a file named `build`). That path doesn't exist on disk, so only use it for telling a command the kind of file (ex. `--stdin-filepath {{file_path_with_ext}}`).
- `{{ext}}` - Extension of the file being formatted without a leading period (ex. `sh`), or an empty string when it has none. For a file dprint matched by its [shebang](https://dprint.dev/config/#shebangs), this is the extension the shebang maps to, which is useful for telling a command the kind of file since `{{file_path}}` doesn't have that extension (ex. `--stdin-filepath file.{{ext}}`).
- `{{line_width}}` - Configured line width.
- `{{use_tabs}}` - Whether tabs should be used.
- `{{indent_width}}` - Configured indent width.
- `{{cwd}}` - Current working directory.
- `{{timeout}}` - Specified timeout in seconds.

### Example - yapf

```jsonc
{
  // ...etc...
  "exec": {
    "cwd": "${configDir}",
    "commands": [{
      "command": "yapf",
      "exts": ["py"],
    }],
  },
  "plugins": [
    // run `dprint add exec` to add the latest exec plugin's url here
  ],
}
```

### Example - java

```jsonc
{
  // ...etc...
  "exec": {
    "cwd": "${configDir}",
    "commands": [{
      "command": "java -jar formatter.jar {{file_path}}",
      "exts": ["java"],
    }],
  },
  "plugins": [
    // run `dprint add exec` to add the latest exec plugin's url here
  ],
}
```

### Example - rustfmt

Use the `rustfmt` binary so you can format stdin.

```jsonc
{
  // ...etc...
  "exec": {
    "cwd": "${configDir}",
    "commands": [{
      "command": "rustfmt --edition 2024",
      "exts": ["rs"],
      // add the config files for automatic cache invalidation when the rust version or rustfmt config changes
      "cacheKeyFiles": [
        "rustfmt.toml",
        "rust-toolchain.toml",
      ],
    }],
  },
  "plugins": [
    // run `dprint add exec` to add the latest exec plugin's url here
  ],
}
```

### Example - prettier

Consider using [dprint-plugin-prettier](https://dprint.dev/plugins/prettier/) instead as it will be much faster.

```jsonc
{
  // ...etc...
  "exec": {
    "cwd": "${configDir}",
    "commands": [{
      "command": "prettier --stdin-filepath {{file_path}} --tab-width {{indent_width}} --print-width {{line_width}}",
      // add more extensions that prettier should format
      "exts": ["js", "ts", "html"],
      // add the config files for automatic cache invalidation when the prettier config config changes
      "cacheKeyFiles": [
        ".prettierrc.json",
      ],
    }],
  },
  "plugins": [
    // run `dprint add exec` to add the latest exec plugin's url here
  ],
}
```
