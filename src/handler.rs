use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::ops::Deref;
use std::ops::DerefMut;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use dprint_core::async_runtime::FutureExt;
use dprint_core::async_runtime::LocalBoxFuture;
use dprint_core::async_runtime::async_trait;
use dprint_core::async_runtime::future::Shared;
use dprint_core::configuration::ConfigKeyMap;
use dprint_core::configuration::GlobalConfiguration;
use dprint_core::plugins::AsyncPluginHandler;
use dprint_core::plugins::CancellationToken;
use dprint_core::plugins::FileMatchingInfo;
use dprint_core::plugins::FormatError;
use dprint_core::plugins::FormatRequest;
use dprint_core::plugins::FormatResult;
use dprint_core::plugins::HostFormatRequest;
use dprint_core::plugins::PluginInfo;
use dprint_core::plugins::PluginResolveConfigurationResult;
use dprint_core::plugins::ProcessPluginInfo;
use handlebars::Handlebars;
use serde::Serialize;
use tokio::sync::oneshot;
use tokio::sync::oneshot::Receiver;
use tokio::sync::oneshot::Sender;

use crate::configuration::CommandConfiguration;
use crate::configuration::Configuration;
use crate::configuration::SetupCommand;

/// A child process that's killed when it's dropped before it exits.
struct ChildKillOnDrop(Option<std::process::Child>);

impl ChildKillOnDrop {
  fn new(child: std::process::Child) -> Self {
    Self(Some(child))
  }
}

impl Drop for ChildKillOnDrop {
  fn drop(&mut self) {
    let Some(mut child) = self.0.take() else {
      return;
    };
    // it was already waited on (the usual case), or it has exited and this
    // waits on it
    if let Ok(Some(_)) = child.try_wait() {
      return;
    }
    let _ignore = child.kill();
    // A killed process has to be waited on, or it stays a zombie until the
    // plugin exits. That's done on a thread of its own rather than here,
    // which is usually the runtime's thread, since the process may take a
    // while to exit (ex. in uninterruptible I/O), and not in a blocking task
    // of the runtime, since the runtime waits for those when it shuts down. A
    // process that can't be killed keeps its thread for as long as it's
    // stuck, like it kept running before. Windows has no zombies, so dropping
    // the child is enough there.
    #[cfg(unix)]
    {
      let _ignore = std::thread::Builder::new().spawn(move || {
        let _ignore = child.wait();
      });
    }
  }
}

impl Deref for ChildKillOnDrop {
  type Target = std::process::Child;

  fn deref(&self) -> &Self::Target {
    // only taken when dropped
    self.0.as_ref().unwrap()
  }
}

impl DerefMut for ChildKillOnDrop {
  fn deref_mut(&mut self) -> &mut Self::Target {
    self.0.as_mut().unwrap()
  }
}

#[derive(Default)]
pub struct ExecHandler {
  /// Tracks setup commands that have already run so they only run once
  /// for the lifetime of the process, even while formatting in parallel.
  setup_state: SetupState,
}

#[async_trait(?Send)]
impl AsyncPluginHandler for ExecHandler {
  type Configuration = Configuration;

  fn plugin_info(&self) -> ProcessPluginInfo {
    let name = env!("CARGO_PKG_NAME").to_string();
    let version = env!("CARGO_PKG_VERSION").to_string();
    ProcessPluginInfo {
      info: PluginInfo {
        name: name.clone(),
        version: version.clone(),
        config_key: "exec".to_string(),
        help_url: "https://dprint.dev/plugins/exec".to_string(),
        config_schema_url: format!(
          "https://plugins.dprint.dev/dprint/{}/{}/schema.json",
          name, version
        ),
        update_url: Some(format!(
          "https://plugins.dprint.dev/dprint/{}/latest.json",
          name
        )),
        supports_range_formatting: false,
        // the commands could format differently each time
        skip_stable_format: false,
      },
      // the configuration has the commands to run, so other plugins can't change it
      allow_plugin_override_config: false,
    }
  }

  fn license_text(&self) -> String {
    include_str!("../LICENSE").to_string()
  }

  async fn resolve_config(
    &self,
    config: ConfigKeyMap,
    global_config: GlobalConfiguration,
  ) -> PluginResolveConfigurationResult<Configuration> {
    let result = Configuration::resolve(config, &global_config);
    let config = result.config;
    PluginResolveConfigurationResult {
      file_matching: FileMatchingInfo {
        file_extensions: config
          .commands
          .iter()
          .flat_map(|c| c.file_extensions.iter())
          .map(|s| s.trim_start_matches('.').to_string())
          .collect(),
        file_names: config
          .commands
          .iter()
          .flat_map(|c| c.file_names.iter())
          .map(|s| s.to_string())
          .collect(),
        additive: false,
      },
      config,
      diagnostics: result.diagnostics,
    }
  }

  async fn format(
    &self,
    request: FormatRequest<Self::Configuration>,
    _format_with_host: impl FnMut(HostFormatRequest) -> LocalBoxFuture<'static, FormatResult> + 'static,
  ) -> FormatResult {
    if request.range.is_some() {
      // we don't support range formatting for this plugin
      return Ok(None);
    }

    format_bytes(
      request.file_path,
      request.file_bytes,
      request.config,
      request.token.clone(),
      &self.setup_state,
    )
    .await
  }
}

pub async fn format_bytes(
  file_path: PathBuf,
  original_file_bytes: Vec<u8>,
  config: Arc<Configuration>,
  token: Arc<dyn CancellationToken>,
  setup_state: &SetupState,
) -> FormatResult {
  fn trim_bytes_len(bytes: &[u8]) -> usize {
    let mut start = 0;
    let mut end = bytes.len();

    while start < end && bytes[start].is_ascii_whitespace() {
      start += 1;
    }

    if start == end {
      return 0;
    }

    while end > start && bytes[end - 1].is_ascii_whitespace() {
      end -= 1;
    }

    if end < start { 0 } else { end - start }
  }

  // dprint gives the file path with an extension for an extensionless file
  // it matched by its shebang, so use that for selecting the commands by
  // extension and the path of the file on disk for everything else
  let real_file_path = get_real_file_path(&file_path);
  let mut file_bytes: Cow<Vec<u8>> = Cow::Borrowed(&original_file_bytes);
  for command in select_commands(&config, &file_path, &real_file_path)? {
    // run the command's setup once before formatting with it for the first time
    if let Some(setup_command) = &command.setup_command {
      match setup_state
        .run_once(&command.cwd, setup_command, &token)
        .await?
      {
        SetupRun::Completed => {}
        SetupRun::Cancelled => return Ok(None),
      }
    }

    // format here
    let args = maybe_substitute_variables(&file_path, &real_file_path, &config, command)?;

    let mut child = ChildKillOnDrop::new(
      Command::new(&command.executable)
        .current_dir(&command.cwd)
        .stdout(Stdio::piped())
        .stdin(if command.stdin {
          Stdio::piped()
        } else {
          Stdio::null()
        })
        .stderr(Stdio::piped())
        .args(args)
        .spawn()
        .map_err(|e| FormatError::new(format!("Cannot start formatter process: {}", e)))?,
    );

    // capturing stdout
    let (out_tx, out_rx) = oneshot::channel();
    let mut handles = Vec::with_capacity(3);
    if let Some(stdout) = child.stdout.take() {
      handles.push(dprint_core::async_runtime::spawn_blocking(|| {
        read_stream_lines(stdout, out_tx)
      }));
    } else {
      let _ = child.kill();
      return Err(FormatError::new(
        "Formatter did not have a handle for stdout",
      ));
    }

    // capturing stderr
    let (err_tx, err_rx) = oneshot::channel();
    if let Some(stderr) = child.stderr.take() {
      handles.push(dprint_core::async_runtime::spawn_blocking(|| {
        read_stream_lines(stderr, err_tx)
      }));
    }

    // write file text into child's stdin while waiting on the child so that
    // the write is covered by the timeout and cancellation
    if command.stdin {
      let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| {
          FormatError::new(
            "Cannot open the command's stdin. Perhaps you meant to set the command's \"stdin\" configuration to false?",
          )
        })?;
      let file_bytes = file_bytes.into_owned();
      handles.push(dprint_core::async_runtime::spawn_blocking(move || {
        match stdin.write_all(&file_bytes) {
          Ok(()) => Ok(()),
          // the command exited or closed its stdin without reading all of it,
          // so let its exit status decide the result
          Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
          Err(err) => Err(FormatError::new(format!(
            "Cannot write into the command's stdin. {}",
            err
          ))),
        }
      }));
    }

    // the child is owned by this future so that it's killed when the future is
    // dropped on timeout or cancellation
    let result_future = async move {
      let handles_future = dprint_core::async_runtime::future::join_all(handles);
      let (output_result, handle_results) = tokio::join!(out_rx, handles_future);
      let output = output_result?;
      for handle_result in handle_results {
        handle_result??; // surface any errors capturing
      }
      // The command closed its stdout and stderr, which usually means it's
      // exiting. It's only moved into a blocking wait now because it can't be
      // killed after that, so a command that closes both and keeps running
      // isn't killed on timeout or cancellation.
      let exit_status = dprint_core::async_runtime::spawn_blocking(move || match child.wait() {
        Ok(status) => Ok(status),
        Err(e) => Err(FormatError::new(format!(
          "Error while waiting for formatter to complete: {}",
          e
        ))),
      })
      .await??;
      Ok::<_, FormatError>((output, exit_status))
    };

    tokio::select! {
      _ = token.wait_cancellation() => {
        // return back the original text when cancelled
        return Ok(None);
      }
      _ = tokio::time::sleep(Duration::from_secs(config.timeout as u64)) => {
        return Err(timeout_err(&config));
      }
      result = result_future => {
        let (ok_text, exit_status) = result?;
        file_bytes = Cow::Owned(handle_child_exit_status(ok_text, err_rx, exit_status).await?)
      }
    }
  }

  const MIN_CHARS_TO_EMPTY: usize = 100;
  Ok(if *file_bytes == original_file_bytes {
    None
  } else if trim_bytes_len(&original_file_bytes) > MIN_CHARS_TO_EMPTY
    && trim_bytes_len(&file_bytes) == 0
  {
    // prevent someone formatting all their files to empty files
    return Err(FormatError::new(format!(
      concat!(
        "The original file text was greater than {} characters, but the formatted text was empty. ",
        "Perhaps dprint-plugin-exec has been misconfigured?",
      ),
      MIN_CHARS_TO_EMPTY
    )));
  } else {
    Some(file_bytes.into_owned())
  })
}

fn select_commands<'a>(
  config: &'a Configuration,
  file_path: &Path,
  real_file_path: &Path,
) -> Result<Vec<&'a CommandConfiguration>, FormatError> {
  if !config.is_valid {
    return Err(FormatError::new(
      "Cannot format because the configuration was not valid.",
    ));
  }

  let mut binaries = Vec::new();

  for command in &config.commands {
    if let Some(associations) = &command.associations {
      if associations.is_match(real_file_path) {
        binaries.push(command);
      }
    } else if binaries.is_empty() && command.matches_exts_or_filenames(file_path) {
      binaries.push(command);
      break;
    }
  }

  Ok(binaries)
}

/// Gets the path of the file on disk from the file path dprint provided.
///
/// dprint adds a marker and an extension to the path of an extensionless file
/// that it matched by its shebang (ex. `build.dprint-ext-added.sh` for a file
/// named `build`).
fn get_real_file_path(file_path: &Path) -> Cow<'_, Path> {
  const EXT_ADDED_MARKER: &str = ".dprint-ext-added.";
  let Some(path_text) = file_path.to_str() else {
    return Cow::Borrowed(file_path);
  };
  let Some(index) = path_text.rfind(EXT_ADDED_MARKER) else {
    return Cow::Borrowed(file_path);
  };
  // the marker and extension are at the end of the file name
  let extension = &path_text[index + EXT_ADDED_MARKER.len()..];
  let has_file_name = path_text[..index]
    .chars()
    .next_back()
    .is_some_and(|c| !std::path::is_separator(c));
  if !has_file_name
    || extension.is_empty()
    || extension.contains(|c| c == '.' || std::path::is_separator(c))
  {
    return Cow::Borrowed(file_path);
  }
  Cow::Owned(PathBuf::from(&path_text[..index]))
}

async fn handle_child_exit_status(
  ok_text: Vec<u8>,
  err_rx: Receiver<Vec<u8>>,
  exit_status: ExitStatus,
) -> Result<Vec<u8>, FormatError> {
  if exit_status.success() {
    return Ok(ok_text);
  }
  let stderr = err_rx.await.unwrap_or_default();
  let stderr = String::from_utf8_lossy(&stderr);
  Err(FormatError::new(match exit_status.code() {
    Some(code) => format!("Child process exited with code {}: {}", code, stderr),
    // no exit code when the process was terminated by a signal on unix
    None => format!("Child process exited with {}: {}", exit_status, stderr),
  }))
}

fn timeout_err(config: &Configuration) -> FormatError {
  FormatError::new(format!(
    "Child process has not returned a result within {} seconds.",
    config.timeout,
  ))
}

/// Remembers the setup commands that have run, or are running, so that a
/// command's `setupCommand` only runs a single time, even when many files are
/// being formatted in parallel (see https://github.com/dprint/dprint/issues/1023).
#[derive(Default, Clone)]
pub struct SetupState {
  runs: Rc<RefCell<HashMap<String, SetupCommandRun>>>,
}

/// A run of a setup command, which all of the files that need it wait for.
/// It has the message of the error when the command fails, since each of
/// those files gets the error.
type SetupCommandRun = Shared<LocalBoxFuture<'static, Result<(), String>>>;

enum SetupRun {
  Completed,
  Cancelled,
}

impl SetupState {
  async fn run_once(
    &self,
    cwd: &Path,
    setup_command: &SetupCommand,
    token: &Arc<dyn CancellationToken>,
  ) -> Result<SetupRun, FormatError> {
    if token.is_cancelled() {
      return Ok(SetupRun::Cancelled);
    }
    // the cwd is part of the key because the same command run in different
    // directories may produce different results
    let key = format!(
      "{}\0{} {}",
      cwd.display(),
      setup_command.executable,
      setup_command.args.join(" ")
    );
    let run = {
      let mut runs = self.runs.borrow_mut();
      match runs.get(&key) {
        Some(run) => run.clone(),
        None => {
          let run = run_setup_command(cwd.to_path_buf(), setup_command.clone())
            .map(|result| result.map_err(|err| err.to_string()))
            .boxed_local()
            .shared();
          runs.insert(key.clone(), run.clone());
          run
        }
      }
    };
    // when formatting is cancelled, the setup command keeps running so that
    // the next file waits for it rather than running it again
    let result = tokio::select! {
      biased;
      _ = token.wait_cancellation() => return Ok(SetupRun::Cancelled),
      result = run.clone() => result,
    };
    match result {
      Ok(()) => Ok(SetupRun::Completed),
      Err(message) => {
        // a failure isn't remembered, so the next file runs the setup command
        // again rather than every file failing
        let mut runs = self.runs.borrow_mut();
        if runs.get(&key).is_some_and(|current| current.ptr_eq(&run)) {
          runs.remove(&key);
        }
        Err(FormatError::new(message))
      }
    }
  }
}

async fn run_setup_command(cwd: PathBuf, setup_command: SetupCommand) -> Result<(), FormatError> {
  let mut child = ChildKillOnDrop::new(
    Command::new(&setup_command.executable)
      .current_dir(cwd)
      .stdin(Stdio::null())
      // a plugin must not write to stdout (it's the protocol channel)
      .stdout(Stdio::null())
      .stderr(Stdio::piped())
      .args(&setup_command.args)
      .spawn()
      .map_err(|e| FormatError::new(format!("Cannot start setup command process: {}", e)))?,
  );

  // capture stderr to surface it if the command fails
  let (err_tx, err_rx) = oneshot::channel();
  let mut handles = Vec::with_capacity(1);
  if let Some(stderr) = child.stderr.take() {
    handles.push(dprint_core::async_runtime::spawn_blocking(|| {
      read_stream_lines(stderr, err_tx)
    }));
  }
  for handle_result in dprint_core::async_runtime::future::join_all(handles).await {
    handle_result??; // surface any errors capturing
  }

  // The command closed its stderr, which usually means it's exiting. The child
  // is only moved into a blocking wait now so that it's killed if the plugin
  // shuts down while it runs.
  let exit_status = dprint_core::async_runtime::spawn_blocking(move || {
    child.wait().map_err(|e| {
      FormatError::new(format!(
        "Error while waiting for setup command to complete: {}",
        e
      ))
    })
  })
  .await??;
  if exit_status.success() {
    Ok(())
  } else {
    Err(FormatError::new(format!(
      "Setup command '{}' exited with code {}: {}",
      setup_command.executable,
      exit_status
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "unknown".to_string()),
      String::from_utf8_lossy(&err_rx.await.unwrap_or_default())
    )))
  }
}

fn read_stream_lines<R>(mut readable: R, sender: Sender<Vec<u8>>) -> Result<(), FormatError>
where
  R: std::io::Read + Unpin,
{
  let mut bytes = Vec::new();
  readable.read_to_end(&mut bytes)?;
  let _ignore = sender.send(bytes); // ignore error as that means the other end is closed
  Ok(())
}

fn maybe_substitute_variables(
  file_path: &Path,
  real_file_path: &Path,
  config: &Configuration,
  command: &CommandConfiguration,
) -> Result<Vec<String>, FormatError> {
  let handlebars = create_handlebars();
  let vars = TemplateVariables {
    file_path: real_file_path.to_string_lossy(),
    file_path_with_ext: file_path.to_string_lossy(),
    // the extension comes from the path dprint provided because that
    // has the extension of a file dprint matched by its shebang
    ext: file_path
      .extension()
      .map(|ext| ext.to_string_lossy())
      .unwrap_or_default(),
    line_width: config.line_width,
    use_tabs: config.use_tabs,
    indent_width: config.indent_width,
    cwd: command.cwd.to_string_lossy(),
    timeout: config.timeout,
  };

  let mut c_args = Vec::with_capacity(command.args.len());
  for arg in &command.args {
    let formatted = handlebars
      .render_template(arg, &vars)
      .map_err(|err| FormatError::new(format!("Cannot format: {}\n\n{}", arg, err)))?;
    c_args.push(formatted);
  }
  Ok(c_args)
}

/// The variables that can be used in a command's arguments.
#[derive(Default, Serialize)]
pub(crate) struct TemplateVariables<'a> {
  file_path: Cow<'a, str>,
  file_path_with_ext: Cow<'a, str>,
  ext: Cow<'a, str>,
  line_width: u32,
  use_tabs: bool,
  indent_width: u8,
  cwd: Cow<'a, str>,
  timeout: u32,
}

pub(crate) fn create_handlebars() -> Handlebars<'static> {
  let mut handlebars = Handlebars::new();
  handlebars.set_strict_mode(true);
  // the arguments are given to the command as is rather than put in html
  handlebars.register_escape_fn(handlebars::no_escape);
  handlebars
}

#[cfg(test)]
mod test {
  use std::path::PathBuf;
  use std::sync::Arc;
  use std::time::Duration;

  use dprint_core::async_runtime::LocalBoxFuture;
  use dprint_core::plugins::CancellationToken;
  use dprint_core::plugins::NullCancellationToken;

  use super::SetupState;
  use super::get_real_file_path;
  use super::maybe_substitute_variables;
  use crate::configuration::Configuration;
  use crate::format_bytes;

  #[tokio::test]
  async fn should_use_real_file_path_for_file_matched_by_shebang() {
    let unresolved_config = r#"{
      "commands": [{
        "command": "deno eval console.log(Deno.args[0]) {{file_path}}",
        "exts": ["sh"]
      }, {
        "command": "deno eval console.log(Deno.args[0]+Deno.args[1]) association: {{file_path}}",
        "associations": "**/deploy"
      }, {
        "command": "deno eval console.log(Deno.args[0]) ext:{{ext}}",
        "exts": ["ps1"]
      }, {
        "command": "deno eval console.log(Deno.args[0]) {{file_path_with_ext}}",
        "exts": ["bat"]
      }, {
        "command": "deno eval console.log(Deno.args[0]) ext:{{ext}}",
        "fileNames": ["makefile"]
      }]
    }"#;
    let unresolved_config = serde_json::from_str(unresolved_config).unwrap();
    let config = Arc::new(Configuration::resolve(unresolved_config, &Default::default()).config);
    let format = |file_path: &str| {
      let config = config.clone();
      let file_path = PathBuf::from(file_path);
      async move {
        let result = format_bytes(
          file_path,
          "#!/bin/sh\ntext".to_string().into_bytes(),
          config,
          Arc::new(NullCancellationToken),
          &SetupState::default(),
        )
        .await;
        String::from_utf8(result.unwrap().unwrap()).unwrap()
      }
    };

    // matched by the extension and given the path of the file on disk
    assert_eq!(
      format("scripts/build.dprint-ext-added.sh").await,
      "scripts/build\n"
    );
    assert_eq!(format("scripts/build.sh").await, "scripts/build.sh\n");
    // the associations are matched against the path of the file on disk
    assert_eq!(
      format("scripts/deploy.dprint-ext-added.txt").await,
      "association:scripts/deploy\n"
    );
    // the extension is the one dprint provided
    assert_eq!(
      format("scripts/build.dprint-ext-added.ps1").await,
      "ext:ps1\n"
    );
    assert_eq!(format("scripts/build.ps1").await, "ext:ps1\n");
    assert_eq!(format("scripts/makefile").await, "ext:\n");
    // the path dprint provided
    assert_eq!(
      format("scripts/build.dprint-ext-added.bat").await,
      "scripts/build.dprint-ext-added.bat\n"
    );
    assert_eq!(format("scripts/build.bat").await, "scripts/build.bat\n");
  }

  #[test]
  fn should_not_escape_substituted_variables() {
    let unresolved_config = r#"{
      "commands": [{
        "command": "formatter {{file_path}} {{file_path_with_ext}}",
        "exts": ["txt"]
      }]
    }"#;
    let unresolved_config = serde_json::from_str(unresolved_config).unwrap();
    let config = Configuration::resolve(unresolved_config, &Default::default()).config;
    let file_path = std::path::Path::new("dir/a&b's \"<file>\"=.txt");
    assert_eq!(
      maybe_substitute_variables(file_path, file_path, &config, &config.commands[0]).unwrap(),
      vec![
        "dir/a&b's \"<file>\"=.txt".to_string(),
        "dir/a&b's \"<file>\"=.txt".to_string(),
      ]
    );
  }

  #[test]
  fn should_error_instead_of_panic_for_unknown_variable() {
    let unresolved_config = r#"{
      "commands": [{
        "command": "formatter {{filepath}}",
        "exts": ["txt"]
      }]
    }"#;
    let unresolved_config = serde_json::from_str(unresolved_config).unwrap();
    let config = Configuration::resolve(unresolved_config, &Default::default()).config;
    let file_path = std::path::Path::new("file.txt");
    let err = maybe_substitute_variables(file_path, file_path, &config, &config.commands[0])
      .unwrap_err()
      .to_string();
    assert!(err.starts_with("Cannot format: {{filepath}}"), "{}", err);
  }

  #[test]
  fn real_file_path() {
    fn get(path: &str) -> String {
      get_real_file_path(std::path::Path::new(path))
        .to_string_lossy()
        .to_string()
    }

    assert_eq!(get("/scripts/build.dprint-ext-added.sh"), "/scripts/build");
    assert_eq!(get("./build.dprint-ext-added.sh"), "./build");
    assert_eq!(get("/.envrc.dprint-ext-added.sh"), "/.envrc");
    assert_eq!(get("/scripts/build"), "/scripts/build");
    assert_eq!(get("/scripts/build.sh"), "/scripts/build.sh");
    // not at the end of the file name
    assert_eq!(
      get("/scripts/build.dprint-ext-added.sh.txt"),
      "/scripts/build.dprint-ext-added.sh.txt"
    );
    assert_eq!(
      get("/scripts/build.dprint-ext-added.sh/file"),
      "/scripts/build.dprint-ext-added.sh/file"
    );
    assert_eq!(
      get("/scripts/build.dprint-ext-added."),
      "/scripts/build.dprint-ext-added."
    );
    // no file name before it
    assert_eq!(
      get("/scripts/.dprint-ext-added.sh"),
      "/scripts/.dprint-ext-added.sh"
    );
  }

  #[tokio::test]
  async fn should_error_output_empty_file() {
    let token = Arc::new(NullCancellationToken);
    let unresolved_config = r#"{
      "commands": [{
        "command": "deno eval 'Deno.exit(0)'",
        "exts": ["txt"]
      }]
    }"#;
    let unresolved_config = serde_json::from_str(unresolved_config).unwrap();
    let config = Configuration::resolve(unresolved_config, &Default::default()).config;
    let result = format_bytes(
      PathBuf::from("path.txt"),
      "1".repeat(101).into_bytes(),
      Arc::new(config),
      token,
      &SetupState::default(),
    )
    .await;
    let err_text = result.err().unwrap().to_string();
    assert_eq!(
      err_text,
      concat!(
        "The original file text was greater than 100 characters, ",
        "but the formatted text was empty. ",
        "Perhaps dprint-plugin-exec has been misconfigured?"
      )
    )
  }

  #[tokio::test]
  async fn should_error_with_exit_code() {
    let err_text = format_with_command("deno eval Deno.exit(3)").await;
    assert_eq!(err_text, "Child process exited with code 3: ");
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn should_error_when_terminated_by_signal() {
    let err_text = format_with_command("sh -c \"kill -9 $$\"").await;
    assert_eq!(err_text, "Child process exited with signal: 9 (SIGKILL): ");
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn should_wait_on_command_killed_on_timeout() {
    let marker = TempMarker::new("killed-pid");
    let err_text = format_err(
      serde_json::json!({
        "timeout": 1,
        "commands": [{
          // sleep gets the shell's process id
          "command": format!("sh -c \"echo $$ > {}; exec sleep 10\"", marker.0.display()),
          "stdin": false,
          "exts": ["txt"]
        }]
      }),
      b"text".to_vec(),
    )
    .await;
    assert_eq!(
      err_text,
      "Child process has not returned a result within 1 seconds."
    );

    // a killed process that isn't waited on stays a zombie until this process exits
    let pid = std::fs::read_to_string(&marker.0)
      .unwrap()
      .trim()
      .parse::<u32>()
      .unwrap()
      .to_string();
    let start = std::time::Instant::now();
    loop {
      let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid])
        .output()
        .unwrap();
      let state = String::from_utf8_lossy(&output.stdout);
      if state.trim().is_empty() {
        break;
      }
      assert!(
        start.elapsed() < Duration::from_secs(5),
        "process {} is still there with state {}",
        pid,
        state.trim()
      );
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
  }

  #[tokio::test]
  async fn should_time_out_when_command_does_not_read_stdin() {
    let start = std::time::Instant::now();
    let err_text = format_err(
      serde_json::json!({
        "timeout": 1,
        "commands": [{
          "command": "deno eval \"setTimeout(() => {}, 4000)\"",
          "exts": ["txt"]
        }]
      }),
      // larger than the pipe buffer so the write can't complete
      vec![b'a'; 4 * 1024 * 1024],
    )
    .await;
    assert_eq!(
      err_text,
      "Child process has not returned a result within 1 seconds."
    );
    assert!(start.elapsed() < Duration::from_secs(3));
  }

  #[tokio::test]
  async fn should_kill_command_on_timeout() {
    let marker = TempMarker::new("timeout");
    let err_text = format_err(
      serde_json::json!({
        "timeout": 1,
        "commands": [{
          "command": marker.command_writing_after_3_seconds(),
          "exts": ["txt"]
        }]
      }),
      b"text".to_vec(),
    )
    .await;
    assert_eq!(
      err_text,
      "Child process has not returned a result within 1 seconds."
    );
    marker.assert_not_written_after_4_seconds().await;
  }

  #[tokio::test]
  async fn should_kill_command_on_cancellation() {
    let marker = TempMarker::new("cancellation");
    let unresolved_config = serde_json::json!({
      "commands": [{
        "command": marker.command_writing_after_3_seconds(),
        "exts": ["txt"]
      }]
    });
    let unresolved_config = serde_json::from_value(unresolved_config).unwrap();
    let config = Configuration::resolve(unresolved_config, &Default::default()).config;
    let result = format_bytes(
      PathBuf::from("path.txt"),
      b"text".to_vec(),
      Arc::new(config),
      Arc::new(CancelAfterOneSecond),
      &SetupState::default(),
    )
    .await;
    assert!(matches!(result, Ok(None)), "{:?}", result);
    marker.assert_not_written_after_4_seconds().await;
  }

  #[tokio::test]
  async fn should_error_with_exit_code_when_command_does_not_read_stdin() {
    let err_text = format_err(
      serde_json::json!({
        "commands": [{
          "command": "deno eval Deno.exit(3)",
          "exts": ["txt"]
        }]
      }),
      vec![b'a'; 4 * 1024 * 1024],
    )
    .await;
    assert_eq!(err_text, "Child process exited with code 3: ");
  }

  async fn format_with_command(command: &str) -> String {
    format_err(
      serde_json::json!({
        "commands": [{
          "command": command,
          "stdin": false,
          "exts": ["txt"]
        }]
      }),
      b"text".to_vec(),
    )
    .await
  }

  async fn format_err(unresolved_config: serde_json::Value, file_bytes: Vec<u8>) -> String {
    let unresolved_config = serde_json::from_value(unresolved_config).unwrap();
    let config = Configuration::resolve(unresolved_config, &Default::default()).config;
    let result = format_bytes(
      PathBuf::from("path.txt"),
      file_bytes,
      Arc::new(config),
      Arc::new(NullCancellationToken),
      &SetupState::default(),
    )
    .await;
    result.err().unwrap().to_string()
  }

  /// A file that a command writes after a delay, which shows whether the
  /// command was still running then.
  struct TempMarker(PathBuf);

  impl TempMarker {
    fn new(name: &str) -> Self {
      let path = std::env::temp_dir().join(format!(
        "dprint-exec-{}-marker-{}.txt",
        name,
        std::process::id()
      ));
      let _ = std::fs::remove_file(&path);
      Self(path)
    }

    fn command_writing_after_3_seconds(&self) -> String {
      self.deno_eval("setTimeout(()=>Deno.writeTextFileSync(Deno.args[0],String(1)),3000)")
    }

    /// Appends `1` when it starts and `2` two seconds later, which shows how
    /// many times the command started and finished.
    fn command_appending_now_and_after_2_seconds(&self) -> String {
      self.deno_eval(concat!(
        "Deno.writeTextFileSync(Deno.args[0],String(1),{append:true});",
        "setTimeout(()=>Deno.writeTextFileSync(Deno.args[0],String(2),{append:true}),2000)",
      ))
    }

    fn command_appending_and_failing(&self) -> String {
      self.deno_eval("Deno.writeTextFileSync(Deno.args[0],String(1),{append:true});Deno.exit(3)")
    }

    fn deno_eval(&self, code: &str) -> String {
      // forward slashes avoid splitty treating backslashes in Windows paths as escapes
      format!(
        "deno eval {} \"{}\"",
        code,
        self.0.to_string_lossy().replace('\\', "/")
      )
    }

    async fn assert_not_written_after_4_seconds(&self) {
      tokio::time::sleep(Duration::from_secs(4)).await;
      assert!(!self.0.exists(), "the command kept running");
    }
  }

  impl Drop for TempMarker {
    fn drop(&mut self) {
      let _ = std::fs::remove_file(&self.0);
    }
  }

  #[derive(Debug)]
  struct CancelAfterOneSecond;

  impl CancellationToken for CancelAfterOneSecond {
    fn is_cancelled(&self) -> bool {
      false
    }

    fn wait_cancellation(&self) -> LocalBoxFuture<'static, ()> {
      Box::pin(tokio::time::sleep(Duration::from_secs(1)))
    }
  }

  #[tokio::test]
  async fn runs_setup_command_once_across_formats() {
    // forward slashes work cross-platform for these tools and avoid splitty
    // treating backslashes in Windows paths as escapes
    fn to_arg(path: &std::path::Path) -> String {
      path.to_string_lossy().replace('\\', "/")
    }

    let marker = std::env::temp_dir().join(format!(
      "dprint-exec-setup-marker-{}.txt",
      std::process::id()
    ));
    let _ = std::fs::remove_file(&marker);
    let script = std::env::current_dir()
      .unwrap()
      .join("tests/resources/append-marker.js");

    let unresolved_config = serde_json::json!({
      "commands": [{
        "command": "deno run -A ./tests/fold.ts -w 30",
        "setupCommand": format!("deno run -A {} {}", to_arg(&script), to_arg(&marker)),
        "exts": ["txt"]
      }]
    });
    let unresolved_config = serde_json::from_value(unresolved_config).unwrap();
    let config = Arc::new(Configuration::resolve(unresolved_config, &Default::default()).config);
    let setup_state = SetupState::default();

    // format two different files sharing the same setup state
    for file_name in ["a.txt", "b.txt"] {
      let result = format_bytes(
        PathBuf::from(file_name),
        b"hello world".to_vec(),
        config.clone(),
        Arc::new(NullCancellationToken),
        &setup_state,
      )
      .await;
      assert!(result.is_ok(), "{:?}", result.err());
    }

    // the setup command should have run exactly once
    let marker_contents = std::fs::read_to_string(&marker).unwrap();
    let _ = std::fs::remove_file(&marker);
    assert_eq!(marker_contents, "x");
  }

  #[tokio::test]
  async fn keeps_running_setup_command_when_cancelled() {
    let marker = TempMarker::new("setup-cancellation");
    let unresolved_config = serde_json::json!({
      "commands": [{
        "command": "deno run -A ./tests/fold.ts -w 30",
        "setupCommand": marker.command_appending_now_and_after_2_seconds(),
        "exts": ["txt"]
      }]
    });
    let unresolved_config = serde_json::from_value(unresolved_config).unwrap();
    let config = Arc::new(Configuration::resolve(unresolved_config, &Default::default()).config);
    let setup_state = SetupState::default();
    let result = format_bytes(
      PathBuf::from("a.txt"),
      b"text".to_vec(),
      config.clone(),
      Arc::new(CancelAfterOneSecond),
      &setup_state,
    )
    .await;
    assert!(matches!(result, Ok(None)), "{:?}", result);

    // the next file waits for the setup command that's still running
    let result = format_bytes(
      PathBuf::from("b.txt"),
      b"text".to_vec(),
      config,
      Arc::new(NullCancellationToken),
      &setup_state,
    )
    .await;
    assert!(result.is_ok(), "{:?}", result);
    assert_eq!(std::fs::read_to_string(&marker.0).unwrap(), "12");
  }

  #[tokio::test]
  async fn runs_setup_command_again_after_it_fails() {
    let marker = TempMarker::new("setup-failure");
    let unresolved_config = serde_json::json!({
      "commands": [{
        "command": "deno run -A ./tests/fold.ts -w 30",
        "setupCommand": marker.command_appending_and_failing(),
        "exts": ["txt"]
      }]
    });
    let unresolved_config = serde_json::from_value(unresolved_config).unwrap();
    let config = Arc::new(Configuration::resolve(unresolved_config, &Default::default()).config);
    let setup_state = SetupState::default();
    for file_name in ["a.txt", "b.txt"] {
      let err_text = format_bytes(
        PathBuf::from(file_name),
        b"text".to_vec(),
        config.clone(),
        Arc::new(NullCancellationToken),
        &setup_state,
      )
      .await
      .unwrap_err()
      .to_string();
      assert_eq!(err_text, "Setup command 'deno' exited with code 3: ");
    }
    assert_eq!(std::fs::read_to_string(&marker.0).unwrap(), "11");
  }
}
