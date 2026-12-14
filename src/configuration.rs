use dprint_core::configuration::ConfigKeyMap;
use dprint_core::configuration::ConfigKeyValue;
use dprint_core::configuration::ConfigurationDiagnostic;
use dprint_core::configuration::GlobalConfiguration;
use dprint_core::configuration::RECOMMENDED_GLOBAL_CONFIGURATION;
use dprint_core::configuration::ResolveConfigurationResult;
use dprint_core::configuration::get_nullable_value;
use dprint_core::configuration::get_nullable_vec;
use dprint_core::configuration::get_unknown_property_diagnostics;
use dprint_core::configuration::get_value;
use globset::GlobMatcher;
use serde::Serialize;
use serde::Serializer;
use sha2::Digest;
use sha2::Sha256;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;

use crate::handler::TemplateVariables;
use crate::handler::create_handlebars;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Configuration {
  /// Doesn't allow formatting unless the configuration had no diagnostics.
  pub is_valid: bool,
  pub cache_key: String,
  pub line_width: u32,
  pub use_tabs: bool,
  pub indent_width: u8,
  /// Formatting commands to run
  pub commands: Vec<CommandConfiguration>,
  pub timeout: u32,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandConfiguration {
  pub executable: String,
  /// Executable arguments to add
  pub args: Vec<String>,
  pub cwd: PathBuf,
  pub stdin: bool,
  #[serde(serialize_with = "serialize_glob")]
  pub associations: Option<GlobMatcher>,
  pub file_extensions: Vec<String>,
  pub file_names: Vec<String>,
  pub cache_key_files_hash: Option<String>,
  /// Command to run once before this command formats its first file.
  pub setup_command: Option<SetupCommand>,
}

/// A command run a single time before formatting begins (ex. to install a
/// toolchain so that parallel formatting doesn't race installing it).
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupCommand {
  pub executable: String,
  /// Executable arguments to add
  pub args: Vec<String>,
  /// The setup command with the cwd it runs in, so that the commands with the
  /// same ones share a run of it.
  #[serde(skip)]
  pub(crate) key: String,
}

impl CommandConfiguration {
  pub fn matches_exts_or_filenames(&self, path: &Path) -> bool {
    if let Some(filename) = path.file_name() {
      // match case insensitively, which is what dprint does
      let filename = filename.to_string_lossy();
      self
        .file_extensions
        .iter()
        .any(|ext| ends_with_ignore_case(&filename, ext))
        || self
          .file_names
          .iter()
          .any(|name| eq_ignore_case(&filename, name))
    } else {
      false
    }
  }
}

fn serialize_glob<S: Serializer>(value: &Option<GlobMatcher>, s: S) -> Result<S::Ok, S::Error> {
  match value {
    Some(value) => s.serialize_str(value.glob().glob()),
    None => s.serialize_none(),
  }
}

impl Configuration {
  /// Resolves configuration from a collection of key value strings.
  ///
  /// # Example
  ///
  /// ```
  /// use dprint_core::configuration::ConfigKeyMap;
  /// use dprint_core::configuration::resolve_global_config;
  /// use dprint_plugin_exec::configuration::Configuration;
  ///
  /// let mut config_map = ConfigKeyMap::new(); // get a collection of key value pairs from somewhere
  /// let global_config_result = resolve_global_config(&mut config_map);
  ///
  /// // check global_config_result.diagnostics here...
  ///
  /// let exec_config_map = ConfigKeyMap::new(); // get a collection of k/v pairs from somewhere
  /// let config_result = Configuration::resolve(
  ///     exec_config_map,
  ///     &global_config_result.config
  /// );
  ///
  /// // check config_result.diagnostics here and use config_result.config
  /// ```
  pub fn resolve(
    config: ConfigKeyMap,
    global_config: &GlobalConfiguration,
  ) -> ResolveConfigurationResult<Configuration> {
    let mut diagnostics = vec![];
    let mut config = config;

    let mut resolved_config = Configuration {
      is_valid: true,
      cache_key: "0".to_string(),
      line_width: get_value(
        &mut config,
        "lineWidth",
        global_config
          .line_width
          .unwrap_or(RECOMMENDED_GLOBAL_CONFIGURATION.line_width),
        &mut diagnostics,
      ),
      use_tabs: get_value(
        &mut config,
        "useTabs",
        global_config
          .use_tabs
          .unwrap_or(RECOMMENDED_GLOBAL_CONFIGURATION.use_tabs),
        &mut diagnostics,
      ),
      indent_width: get_value(
        &mut config,
        "indentWidth",
        global_config
          .indent_width
          .unwrap_or(RECOMMENDED_GLOBAL_CONFIGURATION.indent_width),
        &mut diagnostics,
      ),
      commands: Vec::new(),
      timeout: get_value(&mut config, "timeout", 30, &mut diagnostics),
    };

    let root_cache_key = get_nullable_value::<String>(&mut config, "cacheKey", &mut diagnostics);
    let mut cache_key_file_hashes = Vec::new();

    let root_cwd = get_nullable_value(&mut config, "cwd", &mut diagnostics);

    if let Some(commands) = config.swap_remove("commands").and_then(|c| c.into_array()) {
      for (i, element) in commands.into_iter().enumerate() {
        let Some(command_obj) = element.into_object() else {
          diagnostics.push(ConfigurationDiagnostic {
            property_name: "commands".to_string(),
            message: "Expected to find only objects in the array.".to_string(),
          });
          continue;
        };
        let result = parse_command_obj(command_obj, root_cwd.as_ref());
        diagnostics.extend(result.1.into_iter().map(|mut diagnostic| {
          diagnostic.property_name = format!("commands[{}].{}", i, diagnostic.property_name);
          diagnostic
        }));
        if let Some(mut command_config) = result.0 {
          if let Some(cache_key_files_hash) = command_config.cache_key_files_hash.take() {
            cache_key_file_hashes.push(cache_key_files_hash);
          }

          resolved_config.commands.push(command_config);
        }
      }
    } else {
      diagnostics.push(ConfigurationDiagnostic {
        property_name: "commands".to_string(),
        message: "Expected to find a \"commands\" array property (see https://github.com/dprint/dprint-plugin-exec for instructions)".to_string(),
      });
    }

    diagnostics.extend(get_unknown_property_diagnostics(config));

    if let Some(cache_key) = compute_cache_key(root_cache_key, &cache_key_file_hashes) {
      resolved_config.cache_key = cache_key;
    }

    resolved_config.is_valid = diagnostics.is_empty();

    ResolveConfigurationResult {
      config: resolved_config,
      diagnostics,
    }
  }
}

fn parse_command_obj(
  mut command_obj: ConfigKeyMap,
  root_cwd: Option<&String>,
) -> (Option<CommandConfiguration>, Vec<ConfigurationDiagnostic>) {
  let mut diagnostics = Vec::new();
  let mut command = splitty::split_unquoted_whitespace(&get_value(
    &mut command_obj,
    "command",
    String::default(),
    &mut diagnostics,
  ))
  .unwrap_quotes(true)
  .filter(|p| !p.is_empty())
  .map(String::from)
  .collect::<Vec<_>>();
  if command.is_empty() {
    diagnostics.push(ConfigurationDiagnostic {
      property_name: "command".to_string(),
      message: "Expected to find a command name.".to_string(),
    });
    return (None, diagnostics);
  }

  {
    // render with placeholder values so unknown variables are reported here
    // rather than failing every format
    let handlebars = create_handlebars();
    let vars = TemplateVariables::default();
    for arg in command.iter().skip(1) {
      if let Err(e) = handlebars.render_template(arg, &vars) {
        diagnostics.push(ConfigurationDiagnostic {
          property_name: "command".to_string(),
          message: format!("Invalid template: {}", e),
        });
      }
    }
  }

  let cwd = get_cwd(
    get_nullable_value(&mut command_obj, "cwd", &mut diagnostics)
      .or_else(|| root_cwd.map(ToOwned::to_owned)),
  );

  let cache_key_files = get_nullable_vec(
    &mut command_obj,
    "cacheKeyFiles",
    |value, i, diagnostics| match value {
      ConfigKeyValue::String(value) => Some(cwd.join(value)),
      _ => {
        diagnostics.push(ConfigurationDiagnostic {
          property_name: format!("cacheKeyFiles[{}]", i),
          message: "Expected string element.".to_string(),
        });
        None
      }
    },
    &mut diagnostics,
  );

  // compute the hash separately from the config read so we don't do the disk ops if the config is invalid.
  let cache_key_files_hash = {
    if let Some(cache_key_files) = cache_key_files {
      let mut hasher = Sha256::new();
      for file in cache_key_files {
        // streamed into the hasher rather than read into memory, since these may be
        // large binary files (ex. the formatter's executable)
        if let Err(err) =
          File::open(&file).and_then(|mut reader| std::io::copy(&mut reader, &mut hasher))
        {
          diagnostics.push(ConfigurationDiagnostic {
            property_name: "cacheKeyFiles".to_string(),
            message: format!("Unable to read file '{}': {}.", file.display(), err),
          });
          return (None, diagnostics);
        }
      }
      Some(format!("{:x}", hasher.finalize()))
    } else {
      None
    }
  };

  let setup_command = parse_setup_command(&mut command_obj, &cwd, &mut diagnostics);

  let config = CommandConfiguration {
    executable: command.remove(0),
    args: command,
    setup_command,
    associations: {
      let maybe_value = command_obj.swap_remove("associations").and_then(|value| match value {
        ConfigKeyValue::String(value) => Some(value),
        ConfigKeyValue::Array(mut value) => match value.len() {
          0 => None,
          1 => match value.remove(0) {
            ConfigKeyValue::String(value) => Some(value),
            _ => {
              diagnostics.push(ConfigurationDiagnostic {
                property_name: "associations".to_string(),
                message: "Expected string value in array.".to_string(),
              });
              None
            }
          },
          _ => {
            diagnostics.push(ConfigurationDiagnostic {
              property_name: "associations".to_string(),
              message: "Unfortunately multiple globs haven't been implemented yet. Please provide a single glob or consider contributing this feature."
                .to_string(),
            });
            None
          }
        },
        _ => {
          diagnostics.push(ConfigurationDiagnostic {
            property_name: "associations".to_string(),
            message: "Expected string or array value.".to_string(),
          });
          None
        }
      });

      maybe_value.and_then(|value| {
        let mut builder = globset::GlobBuilder::new(&value);
        builder.case_insensitive(cfg!(windows));
        match builder.build() {
          Ok(glob) => Some(glob.compile_matcher()),
          Err(err) => {
            diagnostics.push(ConfigurationDiagnostic {
              message: format!("Error parsing associations glob: {:#}", err),
              property_name: "associations".to_string(),
            });
            None
          }
        }
      })
    },
    cwd,
    stdin: get_value(&mut command_obj, "stdin", true, &mut diagnostics),
    file_extensions: take_string_or_string_vec(&mut command_obj, "exts", &mut diagnostics)
      .into_iter()
      .map(|ext| {
        if ext.starts_with('.') {
          ext
        } else {
          format!(".{}", ext)
        }
      })
      .collect::<Vec<_>>(),
    file_names: take_string_or_string_vec(&mut command_obj, "fileNames", &mut diagnostics),
    cache_key_files_hash,
  };
  diagnostics.extend(get_unknown_property_diagnostics(command_obj));

  if diagnostics.is_empty()
    && config.file_names.is_empty()
    && config.file_extensions.is_empty()
    && config.associations.is_none()
  {
    diagnostics.push(ConfigurationDiagnostic {
      property_name: "exts".to_string(),
      message: "You must specify either: exts (recommended), fileNames, or associations"
        .to_string(),
    })
  }

  (Some(config), diagnostics)
}

fn parse_setup_command(
  command_obj: &mut ConfigKeyMap,
  cwd: &Path,
  diagnostics: &mut Vec<ConfigurationDiagnostic>,
) -> Option<SetupCommand> {
  let raw = get_nullable_value::<String>(command_obj, "setupCommand", diagnostics)?;
  let mut parts = splitty::split_unquoted_whitespace(&raw)
    .unwrap_quotes(true)
    .filter(|p| !p.is_empty())
    .map(String::from)
    .collect::<Vec<_>>();
  if parts.is_empty() {
    diagnostics.push(ConfigurationDiagnostic {
      property_name: "setupCommand".to_string(),
      message: "Expected to find a command name.".to_string(),
    });
    return None;
  }
  let executable = parts.remove(0);
  // the cwd is part of the key because the same command run in different
  // directories may produce different results
  let key = format!("{}\0{} {}", cwd.display(), executable, parts.join(" "));
  Some(SetupCommand {
    executable,
    args: parts,
    key,
  })
}

fn take_string_or_string_vec(
  command_obj: &mut ConfigKeyMap,
  key: &str,
  diagnostics: &mut Vec<ConfigurationDiagnostic>,
) -> Vec<String> {
  command_obj
    .swap_remove(key)
    .map(|values| match values {
      ConfigKeyValue::String(value) => vec![value],
      ConfigKeyValue::Array(elements) => {
        let mut values = Vec::with_capacity(elements.len());
        for (i, element) in elements.into_iter().enumerate() {
          match element {
            ConfigKeyValue::String(value) => {
              values.push(value);
            }
            _ => diagnostics.push(ConfigurationDiagnostic {
              property_name: format!("{}[{}]", key, i),
              message: "Expected string element.".to_string(),
            }),
          }
        }
        values
      }
      _ => {
        diagnostics.push(ConfigurationDiagnostic {
          property_name: key.to_string(),
          message: "Expected string or array value.".to_string(),
        });
        vec![]
      }
    })
    .unwrap_or_default()
}

fn get_cwd(dir: Option<String>) -> PathBuf {
  match dir {
    Some(dir) => PathBuf::from(dir),
    None => std::env::current_dir().expect("should get cwd"),
  }
}

fn compute_cache_key(
  root_cache_key: Option<String>,
  cache_key_file_hashes: &[String],
) -> Option<String> {
  match (
    root_cache_key,
    compute_cache_key_files_hash(cache_key_file_hashes),
  ) {
    (Some(root), Some(files)) => Some(format!("{}{}", root, files)),
    (Some(root), None) => Some(root),
    (None, Some(files)) => Some(files),
    (None, None) => None,
  }
}

fn compute_cache_key_files_hash(cache_key_file_hashes: &[String]) -> Option<String> {
  if cache_key_file_hashes.is_empty() {
    return None;
  }

  let mut hasher = Sha256::new();
  for file_hash in cache_key_file_hashes {
    hasher.update(file_hash);
  }
  Some(format!("{:x}", hasher.finalize()))
}

fn eq_ignore_case(a: &str, b: &str) -> bool {
  a.chars()
    .flat_map(char::to_lowercase)
    .eq(b.chars().flat_map(char::to_lowercase))
}

fn ends_with_ignore_case(text: &str, suffix: &str) -> bool {
  let mut text_chars = text.chars().rev().flat_map(|c| c.to_lowercase().rev());
  suffix
    .chars()
    .rev()
    .flat_map(|c| c.to_lowercase().rev())
    .all(|c| text_chars.next() == Some(c))
}

#[cfg(test)]
mod tests {
  use super::*;
  use dprint_core::configuration::ConfigKeyValue;
  use dprint_core::configuration::resolve_global_config;
  use pretty_assertions::assert_eq;
  use serde_json::json;

  #[test]
  fn matches_exts_and_file_names_case_insensitively() {
    let unresolved_config = r#"{
      "commands": [{
        "command": "command",
        "exts": ["PS1", "sh"],
        "fileNames": ["Makefile", "justfile"]
      }]
    }"#;
    let unresolved_config = serde_json::from_str(unresolved_config).unwrap();
    let result = Configuration::resolve(unresolved_config, &Default::default());
    assert!(result.diagnostics.is_empty());
    let command = &result.config.commands[0];
    for path in [
      "/dir/file.ps1",
      "/dir/file.PS1",
      "/dir/file.sh",
      "/dir/file.SH",
      "/dir/Makefile",
      "/dir/makefile",
      "/dir/justfile",
      "/dir/Justfile",
    ] {
      assert!(
        command.matches_exts_or_filenames(Path::new(path)),
        "{}",
        path
      );
    }
    for path in [
      "/dir/file.txt",
      "/dir/other",
      "/dir/makefile.txt",
      "/dir/sh",
      "/dir/s1",
      "/dir/akefile",
      "/dir/amakefile",
    ] {
      assert!(
        !command.matches_exts_or_filenames(Path::new(path)),
        "{}",
        path
      );
    }
  }

  #[test]
  fn ignore_case_comparisons() {
    assert!(eq_ignore_case("Makefile", "makefile"));
    assert!(eq_ignore_case("\u{00c9}t\u{00e9}", "\u{00e9}T\u{00c9}"));
    assert!(eq_ignore_case("", ""));
    assert!(!eq_ignore_case("makefile", "makefil"));
    assert!(!eq_ignore_case("makefile", "makefiles"));

    assert!(ends_with_ignore_case("file.PS1", ".ps1"));
    assert!(ends_with_ignore_case("file.\u{00c9}", ".\u{00e9}"));
    assert!(ends_with_ignore_case(".ps1", ".PS1"));
    assert!(ends_with_ignore_case("file", ""));
    assert!(!ends_with_ignore_case("ps1", ".ps1"));
    assert!(!ends_with_ignore_case("file.ps1x", ".ps1"));
  }

  #[test]
  fn handle_global_config() {
    let mut global_config = ConfigKeyMap::from([
      ("lineWidth".to_string(), ConfigKeyValue::from_i32(80)),
      ("indentWidth".to_string(), ConfigKeyValue::from_i32(8)),
      ("useTabs".to_string(), ConfigKeyValue::from_bool(true)),
    ]);
    let global_config = resolve_global_config(&mut global_config).config;
    let config = Configuration::resolve(ConfigKeyMap::new(), &global_config).config;
    assert_eq!(config.line_width, 80);
    assert_eq!(config.indent_width, 8);
    assert!(config.use_tabs);
  }

  #[test]
  fn general_test() {
    let unresolved_config = parse_config(json!({
      "cacheKey": "2",
      "timeout": 5
    }));
    let result = Configuration::resolve(unresolved_config, &Default::default());
    let config = result.config;
    assert_eq!(config.line_width, 120);
    assert_eq!(config.indent_width, 2);
    assert!(!config.use_tabs);
    assert_eq!(config.cache_key, "2");
    assert_eq!(config.timeout, 5);
    assert_eq!(result.diagnostics, vec![ConfigurationDiagnostic {
      property_name: "commands".to_string(),
      message: "Expected to find a \"commands\" array property (see https://github.com/dprint/dprint-plugin-exec for instructions)".to_string(),
    }]);
  }

  #[test]
  fn empty_command_name() {
    let config = parse_config(json!({
      "commands": [{
        "command": "",
      }],
    }));
    run_diagnostics_test(
      config,
      vec![ConfigurationDiagnostic {
        property_name: "commands[0].command".to_string(),
        message: "Expected to find a command name.".to_string(),
      }],
    )
  }

  #[test]
  fn cwd_test() {
    let unresolved_config = parse_config(json!({
      "cwd": "test-cwd",
      "commands": [{
        "command": "1"
      }, {
        "cwd": "test-cwd2",
        "command": "1"
      }]
    }));
    let result = Configuration::resolve(unresolved_config, &Default::default());
    let config = result.config;
    assert_eq!(config.commands[0].cwd, PathBuf::from("test-cwd"));
    assert_eq!(config.commands[1].cwd, PathBuf::from("test-cwd2"));
  }

  #[test]
  fn handle_associations_value() {
    let unresolved_config = parse_config(json!({
      "commands": [{
        "command": "command",
        "associations": ["**/*.rs"]
      }],
    }));
    let mut config = Configuration::resolve(unresolved_config, &Default::default()).config;
    assert!(config.commands.remove(0).associations.is_some());

    let unresolved_config = parse_config(json!({
      "commands": [{
        "command": "command",
        "associations": []
      }],
    }));
    let mut config = Configuration::resolve(unresolved_config, &Default::default()).config;
    assert!(config.commands.remove(0).associations.is_none());

    let unresolved_config = parse_config(json!({
      "commands": [{
        "command": "command",
        "associations": [
          "**/*.rs",
          "**/*.json",
        ]
      }],
    }));
    run_diagnostics_test(
      unresolved_config,
      vec![ConfigurationDiagnostic {
        property_name: "commands[0].associations".to_string(),
        message: "Unfortunately multiple globs haven't been implemented yet. Please provide a single glob or consider contributing this feature.".to_string(),
      }],
    );

    let unresolved_config = parse_config(json!({
      "commands": [{
        "command": "command",
        "associations": [true]
      }],
    }));
    run_diagnostics_test(
      unresolved_config,
      vec![ConfigurationDiagnostic {
        property_name: "commands[0].associations".to_string(),
        message: "Expected string value in array.".to_string(),
      }],
    );

    let unresolved_config = parse_config(json!({
      "commands": [{
        "command": "command",
        "associations": true
      }],
    }));
    run_diagnostics_test(
      unresolved_config,
      vec![ConfigurationDiagnostic {
        property_name: "commands[0].associations".to_string(),
        message: "Expected string or array value.".to_string(),
      }],
    );
  }

  #[test]
  fn setup_command() {
    let unresolved_config = parse_config(json!({
      "commands": [{
        "command": "command",
        "exts": ["txt"],
        "setupCommand": "rustup toolchain install nightly-2025-09-01",
      }],
    }));
    let result = Configuration::resolve(unresolved_config, &Default::default());
    assert!(result.diagnostics.is_empty());
    let setup = result.config.commands[0].setup_command.as_ref().unwrap();
    assert_eq!(setup.executable, "rustup");
    assert_eq!(
      setup.args,
      vec!["toolchain", "install", "nightly-2025-09-01"]
    );
  }

  #[test]
  fn setup_command_empty() {
    let unresolved_config = parse_config(json!({
      "commands": [{
        "command": "command",
        "exts": ["txt"],
        "setupCommand": "",
      }],
    }));
    run_diagnostics_test(
      unresolved_config,
      vec![ConfigurationDiagnostic {
        property_name: "commands[0].setupCommand".to_string(),
        message: "Expected to find a command name.".to_string(),
      }],
    );
  }

  #[test]
  fn unknown_template_variable() {
    let unresolved_config = parse_config(json!({
      "commands": [{
        "command": "formatter {{filepath}}",
        "exts": ["txt"],
      }],
    }));
    let result = Configuration::resolve(unresolved_config, &Default::default());
    assert_eq!(result.diagnostics.len(), 1);
    assert_eq!(result.diagnostics[0].property_name, "commands[0].command");
    assert!(
      result.diagnostics[0]
        .message
        .starts_with("Invalid template: "),
      "{}",
      result.diagnostics[0].message
    );
    assert!(!result.config.is_valid);
  }

  #[test]
  fn known_template_variables() {
    let unresolved_config = parse_config(json!({
      "commands": [{
        "command": "formatter {{file_path}} {{file_path_with_ext}} {{ext}} {{line_width}} --tabs={{use_tabs}} {{indent_width}} {{cwd}} {{timeout}}",
        "exts": ["txt"],
      }],
    }));
    let result = Configuration::resolve(unresolved_config, &Default::default());
    assert_eq!(result.diagnostics, vec![]);
  }

  #[track_caller]
  fn run_diagnostics_test(
    config: ConfigKeyMap,
    expected_diagnostics: Vec<ConfigurationDiagnostic>,
  ) {
    let result = Configuration::resolve(config, &Default::default());
    assert_eq!(result.diagnostics, expected_diagnostics);
    assert!(!result.config.is_valid);
  }

  fn parse_config(value: serde_json::Value) -> ConfigKeyMap {
    serde_json::from_value(value).unwrap()
  }

  mod cache_key {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn default_cache_key() {
      let unresolved_config = parse_config(json!({
        "commands": [{
          "exts": ["txt"],
          "command": "1"
        }],
      }));
      let result = Configuration::resolve(unresolved_config, &Default::default());
      let config = result.config;
      assert!(result.diagnostics.is_empty());
      assert_eq!(config.cache_key, "0");
    }

    #[test]
    fn top_level_cache_key() {
      let unresolved_config = parse_config(json!({
        "cacheKey": "99",
        "commands": [{
          "exts": ["txt"],
          "command": "1"
        }],
      }));
      let result = Configuration::resolve(unresolved_config, &Default::default());
      assert!(result.diagnostics.is_empty());
      let config = result.config;
      assert_eq!(config.cache_key, "99");
    }

    #[test]
    fn top_level_cache_key_plus_command_cache_key_is_allowed() {
      let unresolved_config = parse_config(json!({
        "cacheKey": "99",
        "commands": [{
          "exts": ["txt"],
          "command": "1",
          "cacheKeyFiles": ["./tests/resources/one-line.txt"]
        }],
      }));
      let result = Configuration::resolve(unresolved_config, &Default::default());
      assert!(result.config.is_valid);
      assert_eq!(result.diagnostics, vec![]);
      assert_eq!(
        result.config.cache_key,
        "99c7b3af761ad02238e72bf5a60c94be2f41eec6637ec3ec1bfa853a3a1fb91225"
      );
    }

    #[test]
    fn command_cache_key_fails_if_file_does_not_exist() {
      let unresolved_config = parse_config(json!({
        "commands": [{
          "exts": ["txt"],
          "command": "1",
          "cacheKeyFiles": ["path/to/missing/file"]
        }],
      }));
      let result = Configuration::resolve(unresolved_config, &Default::default());
      assert!(!result.config.is_valid);
      assert_eq!(result.diagnostics.len(), 1);
      assert_eq!(
        result.diagnostics[0].property_name,
        "commands[0].cacheKeyFiles"
      );
      assert!(
        result.diagnostics[0]
          .message
          .starts_with("Unable to read file")
      );
    }

    #[test]
    fn command_cache_key_one_command_one_file() {
      let unresolved_config = parse_config(json!({
        "commands": [{
          "exts": ["txt"],
          "command": "1",
          "cacheKeyFiles": [
            "./tests/resources/one-line.txt"
          ]
        }],
      }));
      let result = Configuration::resolve(unresolved_config, &Default::default());
      assert!(result.diagnostics.is_empty());
      let config = result.config;
      assert_eq!(
        config.cache_key,
        "c7b3af761ad02238e72bf5a60c94be2f41eec6637ec3ec1bfa853a3a1fb91225"
      );
    }

    #[test]
    fn command_cache_key_file_not_utf8() {
      // ex. the formatter's executable or jar
      let unresolved_config = parse_config(json!({
        "commands": [{
          "exts": ["txt"],
          "command": "1",
          "cacheKeyFiles": [
            "./tests/resources/binary.bin"
          ]
        }],
      }));
      let result = Configuration::resolve(unresolved_config, &Default::default());
      assert_eq!(result.diagnostics, vec![]);
      assert_eq!(
        result.config.cache_key,
        "b65360d77887fb0e58ca28454666097a5b6dc2d486fd4f924a5ae5917c67a6cd"
      );
    }

    #[test]
    fn command_cache_key_one_command_multiple_files() {
      let unresolved_config = parse_config(json!({
        "commands": [{
          "exts": ["txt"],
          "command": "1",
          "cacheKeyFiles": [
            "./tests/resources/one-line.txt",
            "./tests/resources/multi-line.txt",
          ]
        }],
      }));
      let result = Configuration::resolve(unresolved_config, &Default::default());
      assert!(result.diagnostics.is_empty());
      let config = result.config;
      assert_eq!(
        config.cache_key,
        "4321f2e747210582553e6ad8ef5b866d87c357a039cd09cdbdab6ebe33517c1a"
      );
    }

    #[test]
    fn command_cache_key_multiple_commands() {
      let unresolved_config = parse_config(json!({
        "commands": [
          {
            "exts": ["txt"],
            "command": "1",
            "cacheKeyFiles": [
              "./tests/resources/one-line.txt",
              "./tests/resources/multi-line.txt",
            ]
          },
          {
            "exts": ["txt"],
            "command": "2",
            "cacheKeyFiles": [
              "./tests/resources/one-line.txt",
              "./tests/resources/multi-line.txt",
            ]
          },
        ],
      }));
      let result = Configuration::resolve(unresolved_config, &Default::default());
      assert!(result.diagnostics.is_empty());
      let config = result.config;
      assert_eq!(
        config.cache_key,
        "51eaf161463bb6ba4957327330e27a80d039b7d2c0c27590ebdf844e7eca954a"
      );
    }
  }
}
