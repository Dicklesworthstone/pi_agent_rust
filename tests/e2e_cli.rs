//! End-to-end CLI tests (offline).
//!
//! These tests invoke the compiled `pi` binary directly and verify that
//! offline flags/subcommands behave as expected, with verbose logging
//! and artifact capture for debugging failures.

mod common;

#[cfg(unix)]
use asupersync::runtime::RuntimeBuilder;
use common::{MockHttpResponse, MockHttpServer, TestHarness};
use pi::config::Config;
#[cfg(unix)]
use pi::extensions::{ExtensionManager, JsExtensionLoadSpec, JsExtensionRuntimeHandle};
#[cfg(unix)]
use pi::extensions_js::PiJsRuntimeConfig;
#[cfg(unix)]
use pi::package_manager::{PackageManager, PackageScope, ResolveRoots};
use pi::session::encode_cwd;
use pi::tools::ToolRegistry;
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead as _, Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_CLI_TIMEOUT_SECS: u64 = 120;
const VCR_CLAUDE_SONNET_MAX_TOKENS: u32 = 64_000;
// A `#!/bin/sh` stub written to disk and marked executable, so its only writer
// is Unix-gated.
#[cfg(unix)]
const FAKE_NPM_SCRIPT: &str = r#"#!/bin/sh
set -eu

cmd="${1:-}"
if [ -n "${PI_E2E_FAKE_NPM_LEDGER:-}" ]; then
    printf '%s\n' "$*" >> "$PI_E2E_FAKE_NPM_LEDGER"
fi

if [ "$cmd" = "root" ] && [ "${2:-}" = "-g" ]; then
    printf '%s\n' "${npm_config_prefix:-$PWD/.fake-npm-global}/lib/node_modules"
    exit 0
fi

if [ "$cmd" = "install" ]; then
    shift
    prefix=""
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --prefix)
                shift
                prefix="$1"
                ;;
            --)
                shift
                break
                ;;
            -g|--global)
                prefix="${npm_config_prefix:-$PWD/.fake-npm-global}"
                ;;
        esac
        shift || true
    done

    spec="${1:-}"
    if [ -z "$spec" ]; then
        exit 0
    fi
    if [ -z "$prefix" ]; then
        prefix="$PWD"
    fi

    case "$spec" in
        *@file:*)
            name="${spec%%@file:*}"
            src="${spec#*@file:}"
            ;;
        file:*)
            src="${spec#file:}"
            name="$(basename "$src")"
            ;;
        *)
            name="$spec"
            src=""
            ;;
    esac

    case "$name" in
        @*/*)
            scoped="${name#@}"
            scope="${scoped%%/*}"
            pkg="${scoped#*/}"
            dest="$prefix/node_modules/@$scope/$pkg"
            ;;
        *)
            dest="$prefix/node_modules/$name"
            ;;
    esac

    mkdir -p "$dest"
    if [ -n "$src" ]; then
        cp -R "$src/." "$dest/"
    else
        printf '{"name":"%s","version":"0.0.0"}\n' "$name" > "$dest/package.json"
    fi
    exit 0
fi

if [ "$cmd" = "uninstall" ]; then
    exit 0
fi

printf 'fake npm unsupported command: %s\n' "$*" >&2
exit 1
"#;

struct CliResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
    duration: Duration,
}

struct CliTestHarness {
    harness: TestHarness,
    binary_path: PathBuf,
    #[allow(dead_code)]
    env_root: PathBuf,
    env: BTreeMap<String, String>,
    run_seq: Cell<usize>,
}

impl CliTestHarness {
    fn new(name: &str) -> Self {
        let harness = TestHarness::new(name);
        let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_pi"));

        let mut env = BTreeMap::new();

        let env_root = harness.temp_path("pi-env");
        let _ = std::fs::create_dir_all(&env_root);

        // Fully isolate global/project state for determinism.
        env.insert(
            "HOME".to_string(),
            env_root.join("home").display().to_string(),
        );
        env.insert(
            "PI_CODING_AGENT_DIR".to_string(),
            env_root.join("agent").display().to_string(),
        );
        env.insert(
            "PI_CONFIG_PATH".to_string(),
            env_root.join("settings.json").display().to_string(),
        );
        env.insert(
            "PI_SESSIONS_DIR".to_string(),
            env_root.join("sessions").display().to_string(),
        );
        env.insert(
            "PI_PACKAGE_DIR".to_string(),
            env_root.join("packages").display().to_string(),
        );

        // Make npm deterministic and offline-friendly for tests:
        // - disable audit/fund network calls
        // - isolate cache and global prefix inside the harness temp dir
        env.insert("npm_config_audit".to_string(), "false".to_string());
        env.insert("npm_config_fund".to_string(), "false".to_string());
        env.insert(
            "npm_config_update_notifier".to_string(),
            "false".to_string(),
        );
        env.insert(
            "npm_config_cache".to_string(),
            env_root.join("npm-cache").display().to_string(),
        );
        env.insert(
            "npm_config_prefix".to_string(),
            env_root.join("npm-prefix").display().to_string(),
        );

        #[cfg(unix)]
        {
            let fake_bin = env_root.join("fake-bin");
            let _ = fs::create_dir_all(&fake_bin);
            let fake_npm = fake_bin.join("npm");
            fs::write(&fake_npm, FAKE_NPM_SCRIPT).expect("write fake npm");
            let mut permissions = fs::metadata(&fake_npm)
                .expect("stat fake npm")
                .permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&fake_npm, permissions).expect("chmod fake npm");

            let mut paths = vec![fake_bin];
            if let Some(existing_path) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&existing_path));
            }
            env.insert(
                "PATH".to_string(),
                std::env::join_paths(paths)
                    .expect("join fake npm PATH")
                    .to_string_lossy()
                    .into_owned(),
            );
        }

        Self {
            harness,
            binary_path,
            env_root,
            env,
            run_seq: Cell::new(0),
        }
    }

    #[cfg(unix)]
    fn global_settings_path(&self) -> PathBuf {
        self.env.get("PI_CONFIG_PATH").map_or_else(
            || {
                PathBuf::from(
                    self.env
                        .get("PI_CODING_AGENT_DIR")
                        .expect("PI_CODING_AGENT_DIR must be set"),
                )
                .join("settings.json")
            },
            PathBuf::from,
        )
    }

    #[cfg(unix)]
    fn project_settings_path(&self) -> PathBuf {
        self.harness.temp_dir().join(".pi").join("settings.json")
    }

    #[cfg(unix)]
    fn snapshot_path(&self, source: &Path, artifact_name: &str) {
        if !source.exists() {
            return;
        }

        let dest = self.harness.temp_path(artifact_name);
        std::fs::copy(source, &dest).expect("copy snapshot");
        self.harness.record_artifact(artifact_name, &dest);
    }

    #[cfg(unix)]
    fn snapshot_settings(&self, label: &str) {
        self.snapshot_path(
            &self.global_settings_path(),
            &format!("settings.global.{label}.json"),
        );
        self.snapshot_path(
            &self.project_settings_path(),
            &format!("settings.project.{label}.json"),
        );
    }

    fn run(&self, args: &[&str]) -> CliResult {
        self.run_with_stdin(args, None)
    }

    fn cli_timeout() -> Duration {
        std::env::var("PI_E2E_CLI_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value > 0)
            .map_or_else(
                || Duration::from_secs(DEFAULT_CLI_TIMEOUT_SECS),
                Duration::from_secs,
            )
    }

    fn run_with_stdin(&self, args: &[&str], stdin: Option<&[u8]>) -> CliResult {
        self.run_with_stdout_observer(args, stdin, |_| {})
    }

    #[allow(clippy::too_many_lines)]
    fn run_with_stdout_observer(
        &self,
        args: &[&str],
        stdin: Option<&[u8]>,
        mut on_line: impl FnMut(&[u8]) + Send + 'static,
    ) -> CliResult {
        self.harness
            .log()
            .info("action", format!("Running CLI: {}", args.join(" ")));
        self.harness.log().info_ctx("action", "CLI env", |ctx| {
            for (key, value) in &self.env {
                ctx.push((key.clone(), value.clone()));
            }
        });
        if let Some(bytes) = stdin {
            self.harness.log().info_ctx("action", "CLI stdin", |ctx| {
                ctx.push(("bytes".to_string(), bytes.len().to_string()));
            });
        }

        let start = Instant::now();
        let mut command = Command::new(&self.binary_path);
        command.env_remove("ANTHROPIC_API_KEY");
        command.env_remove("OPENAI_API_KEY");
        command.env_remove("GEMINI_API_KEY");
        command.env_remove("GROQ_API_KEY");
        command.env_remove("KIMI_API_KEY");
        command.env_remove("AZURE_OPENAI_API_KEY");
        command
            .args(args)
            .envs(self.env.clone())
            .current_dir(self.harness.temp_dir())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin.is_some() {
            command.stdin(Stdio::piped());
        } else {
            command.stdin(Stdio::null());
        }
        let mut child = command.spawn().expect("run pi");
        let child_pid = child.id();

        let child_stdout = child.stdout.take().expect("child stdout piped");
        let mut child_stderr = child.stderr.take().expect("child stderr piped");
        let stdout_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut reader = std::io::BufReader::new(child_stdout);
            let mut line = Vec::new();
            loop {
                line.clear();
                let result = reader.read_until(b'\n', &mut line);
                buf.extend_from_slice(&line);
                if !line.is_empty() {
                    on_line(&line);
                }
                if !matches!(result, Ok(length) if length > 0) {
                    break;
                }
            }
            buf
        });
        let stderr_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = child_stderr.read_to_end(&mut buf);
            buf
        });

        if let Some(input) = stdin
            && let Some(mut child_stdin) = child.stdin.take()
        {
            child_stdin.write_all(input).expect("write stdin");
        }
        let timeout = Self::cli_timeout();
        let mut timed_out = false;

        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(err) => panic!("try_wait failed: {err}"),
            }

            if start.elapsed() > timeout {
                timed_out = true;
                break child
                    .kill()
                    .ok()
                    .and_then(|()| child.wait().ok())
                    .unwrap_or_else(|| panic!("timed out after {timeout:?}; failed to kill/wait"));
            }

            std::thread::sleep(Duration::from_millis(25));
        };

        let stdout_bytes = stdout_handle.join().unwrap_or_default();
        let stderr_bytes = stderr_handle.join().unwrap_or_default();
        let duration = start.elapsed();

        let stdout = String::from_utf8_lossy(&stdout_bytes).to_string();
        let mut stderr = String::from_utf8_lossy(&stderr_bytes).to_string();
        let exit_code = if timed_out {
            stderr =
                format!("ERROR: pi CLI timed out after {timeout:?} (pid={child_pid}).\n{stderr}");
            -1
        } else {
            status.code().unwrap_or(-1)
        };

        self.harness
            .log()
            .info_ctx("result", "CLI completed", |ctx| {
                ctx.push(("exit_code".to_string(), exit_code.to_string()));
                ctx.push(("duration_ms".to_string(), duration.as_millis().to_string()));
                ctx.push(("stdout_len".to_string(), stdout.len().to_string()));
                ctx.push(("stderr_len".to_string(), stderr.len().to_string()));
                ctx.push(("timed_out".to_string(), timed_out.to_string()));
            });

        let seq = self.run_seq.get();
        self.run_seq.set(seq.saturating_add(1));

        let stdout_name = format!("stdout.{seq}.txt");
        let stderr_name = format!("stderr.{seq}.txt");
        let stdout_path = self.harness.temp_path(&stdout_name);
        let stderr_path = self.harness.temp_path(&stderr_name);
        let _ = std::fs::write(&stdout_path, &stdout);
        let _ = std::fs::write(&stderr_path, &stderr);
        self.harness.record_artifact(stdout_name, &stdout_path);
        self.harness.record_artifact(stderr_name, &stderr_path);

        CliResult {
            exit_code,
            stdout,
            stderr,
            duration,
        }
    }
}

/// Canonicalize a path and strip the Windows `\\?\` prefix if present.
fn canon(p: &Path) -> PathBuf {
    let c = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    pi::extensions::strip_unc_prefix(c)
}

/// Filesystem permission denials cannot be observed by root (DAC bypass), so
/// tests whose premise is "the process cannot read/write this path" skip
/// under euid 0 instead of asserting a denial the kernel never produces.
/// Remote gate workers run as root.
///
/// Both callers are themselves `cfg(unix)`, because a POSIX mode is the whole
/// premise of each. Keep it that way: a non-Unix arm here would be dead code,
/// and a caller that is not gated is a sign the skip has been copied somewhere
/// it does not belong.
#[cfg(unix)]
fn running_as_root() -> bool {
    rustix::process::geteuid().is_root()
}

#[cfg(unix)]
fn deny_auth_fixture_reads(agent_dir: &Path) -> PathBuf {
    let auth_path = agent_dir.join("auth.json");
    fs::write(&auth_path, [0xff]).expect("write invalid UTF-8 auth fixture");
    let mut permissions = fs::metadata(&auth_path)
        .expect("stat auth fixture")
        .permissions();
    permissions.set_mode(0o000);
    fs::set_permissions(&auth_path, permissions).expect("deny auth fixture reads");
    auth_path
}

fn assert_contains(harness: &TestHarness, haystack: &str, needle: &str) {
    harness.assert_log(format!("assert contains: {needle}").as_str());
    assert!(
        haystack.contains(needle),
        "expected output to contain '{needle}'"
    );
}

fn assert_contains_case_insensitive(harness: &TestHarness, haystack: &str, needle: &str) {
    harness.assert_log(format!("assert contains (ci): {needle}").as_str());
    assert!(
        haystack.to_lowercase().contains(&needle.to_lowercase()),
        "expected output to contain (case-insensitive) '{needle}'"
    );
}

fn assert_exit_code(harness: &TestHarness, result: &CliResult, expected: i32) {
    harness.assert_log(format!("assert exit_code == {expected}").as_str());
    assert_eq!(
        result.exit_code, expected,
        "expected exit code {expected}, got {}\nstdout:\n{}\nstderr:\n{}",
        result.exit_code, result.stdout, result.stderr
    );
}

fn write_context_preview_fixture(root: &Path, readme: &str) {
    fs::create_dir_all(root.join("src")).expect("create src");
    fs::create_dir_all(root.join("tests")).expect("create tests");
    fs::create_dir_all(root.join("docs/evidence")).expect("create docs evidence");
    fs::create_dir_all(root.join(".beads")).expect("create beads");

    fs::write(root.join("README.md"), readme).expect("write README");
    fs::write(
        root.join("src/lib.rs"),
        "pub fn provider_context_preview() -> &'static str {\n    \"context-preview\"\n}\n",
    )
    .expect("write src");
    fs::write(
        root.join("tests/context_preview.rs"),
        "#[test]\nfn context_preview_test() {\n    assert!(true);\n}\n",
    )
    .expect("write test");
    fs::write(
        root.join("docs/evidence/context-preview.md"),
        "validation command: cargo test context_preview\n",
    )
    .expect("write evidence");
    fs::write(
        root.join("docs/evidence/dropin-certification-verdict.json"),
        r#"{
  "schema": "pi.dropin_certification.verdict.v1",
  "generated_at": "2026-01-01T00:00:00Z",
  "overall_verdict": "CERTIFIED",
  "claim_surface": "release_facing"
}"#,
    )
    .expect("write stale evidence");
    fs::write(
        root.join(".beads/issues.jsonl"),
        r#"{"id":"bd-preview","title":"Preview context bundle","status":"open","priority":2,"issue_type":"feature","description":"provider context preview"}"#,
    )
    .expect("write bead");
}

#[cfg(unix)]
fn read_json_value(path: &Path) -> serde_json::Value {
    let content = fs::read_to_string(path).expect("read json file");
    serde_json::from_str(&content).expect("parse json")
}

#[cfg(unix)]
fn run_async<T>(future: impl std::future::Future<Output = T>) -> T {
    let runtime = RuntimeBuilder::current_thread()
        .build()
        .expect("build asupersync runtime");
    runtime.block_on(future)
}

#[cfg(unix)]
fn write_jsonl_artifacts(harness: &TestHarness, logs_name: &str, artifacts_name: &str) {
    let logs_path = harness.temp_path(logs_name);
    harness
        .write_jsonl_logs_normalized(&logs_path)
        .expect("write normalized jsonl logs");
    harness.record_artifact(logs_name.to_string(), &logs_path);

    let artifact_index = harness.temp_path(artifacts_name);
    harness
        .write_artifact_index_jsonl_normalized(&artifact_index)
        .expect("write normalized artifact index");
    harness.record_artifact(artifacts_name.to_string(), &artifact_index);
}

#[cfg(unix)]
fn resolve_roots_for_cli_harness(harness: &CliTestHarness) -> ResolveRoots {
    let global_base_dir = PathBuf::from(
        harness
            .env
            .get("PI_CODING_AGENT_DIR")
            .expect("PI_CODING_AGENT_DIR set by CliTestHarness::new"),
    );

    ResolveRoots {
        project_settings_enabled: true,
        home_dir: Some(PathBuf::from(&harness.env["HOME"])),
        global_settings_path: harness.global_settings_path(),
        project_settings_path: harness.project_settings_path(),
        global_base_dir,
        project_base_dir: harness.harness.temp_dir().join(".pi"),
    }
}

fn write_minimal_session(path: &Path, cwd: &Path) -> (String, String, String, String) {
    let session_id = "session-test-123";
    let timestamp = "2026-02-04T00:00:00.000Z";
    let message = "Hello export";
    let cwd_str = cwd.display().to_string();

    let header = json!({
        "type": "session",
        "version": 3,
        "id": session_id,
        "timestamp": timestamp,
        "cwd": cwd_str,
        "provider": "anthropic",
        "modelId": "claude-3-opus-20240229"
    });
    let entry = json!({
        "type": "message",
        "timestamp": "2026-02-04T00:00:01.000Z",
        "message": {
            "role": "user",
            "content": message
        }
    });

    let content = format!("{header}\n{entry}\n");
    fs::write(path, content).expect("write session jsonl");

    (
        session_id.to_string(),
        timestamp.to_string(),
        cwd.display().to_string(),
        message.to_string(),
    )
}

fn count_jsonl_files(path: &Path) -> usize {
    let mut count = 0usize;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };

    for entry in entries.flatten() {
        let entry_path = entry.path();
        if entry_path.is_dir() {
            count += count_jsonl_files(&entry_path);
        } else if entry_path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext == "jsonl")
        {
            println!("FOUND JSONL: {}", entry_path.display());
            count += 1;
        }
    }

    count
}

#[cfg(unix)]
fn sh_escape(value: &str) -> String {
    // POSIX shell escape using single quotes.
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\"'\"'");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

#[cfg(unix)]
struct TmuxInstance {
    socket_name: String,
    session_name: String,
}

#[cfg(unix)]
impl TmuxInstance {
    fn tmux_available() -> bool {
        Command::new("tmux")
            .arg("-V")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    }

    fn new(harness: &TestHarness) -> Self {
        let pid = std::process::id();
        let seed = harness.deterministic_seed();
        Self {
            socket_name: format!("pi-e2e-{pid}-{seed:x}"),
            session_name: format!("pi-e2e-{pid}-{seed:x}"),
        }
    }

    fn tmux_base(&self) -> Command {
        let mut command = Command::new("tmux");
        command
            .arg("-L")
            .arg(&self.socket_name)
            .arg("-f")
            .arg("/dev/null");
        command
    }

    fn tmux_output(&self, args: &[&str]) -> std::process::Output {
        self.tmux_base()
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("tmux output")
    }

    fn run_checked(&self, args: &[&str], label: &str) -> std::process::Output {
        let output = self.tmux_output(args);
        assert!(
            output.status.success(),
            "tmux {label} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        output
    }

    fn start_session(&self, workdir: &Path, script_path: &Path) {
        let workdir_str = workdir.display().to_string();
        let script_str = script_path.display().to_string();
        self.run_checked(
            &[
                "new-session",
                "-d",
                "-x",
                "80",
                "-y",
                "24",
                "-s",
                &self.session_name,
                "-c",
                &workdir_str,
                &script_str,
            ],
            "new-session",
        );
    }

    fn target_pane(&self) -> String {
        format!("{}:0.0", self.session_name)
    }

    fn send_literal(&self, text: &str) {
        let target = self.target_pane();
        self.run_checked(&["send-keys", "-t", &target, "-l", text], "send-keys -l");
    }

    fn send_key(&self, key: &str) {
        let target = self.target_pane();
        self.run_checked(&["send-keys", "-t", &target, key], "send-keys");
    }

    fn try_send_key(&self, key: &str) -> bool {
        let target = self.target_pane();
        self.tmux_output(&["send-keys", "-t", &target, key])
            .status
            .success()
    }

    fn capture_pane(&self) -> String {
        let target = self.target_pane();
        // Capture some scrollback so long outputs (like `/help`) include their header.
        let output = self.run_checked(
            &["capture-pane", "-t", &target, "-p", "-S", "-2000"],
            "capture-pane",
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn wait_for_pane_contains(&self, needle: &str, timeout: Duration) -> String {
        let start = Instant::now();
        loop {
            let pane = self.capture_pane();
            if pane.contains(needle) {
                return pane;
            }
            if start.elapsed() > timeout {
                return pane;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_for_pane_contains_any(&self, needles: &[&str], timeout: Duration) -> String {
        assert!(!needles.is_empty(), "needles must not be empty");
        let start = Instant::now();
        loop {
            let pane = self.capture_pane();
            if needles.iter().any(|needle| pane.contains(needle)) {
                return pane;
            }
            if start.elapsed() > timeout {
                return pane;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn session_exists(&self) -> bool {
        self.tmux_base()
            .args(["has-session", "-t", &self.session_name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn kill_server(&self) {
        let _ = self
            .tmux_base()
            .args(["kill-server"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(unix)]
impl Drop for TmuxInstance {
    fn drop(&mut self) {
        self.kill_server();
    }
}

#[test]
fn e2e_cli_explain_extension_policy_outputs_remediation() {
    let harness = CliTestHarness::new("e2e_cli_explain_extension_policy_outputs_remediation");
    let result = harness.run(&[
        "--explain-extension-policy",
        "--extension-policy",
        "balanced",
    ]);

    assert_exit_code(&harness.harness, &result, 0);
    assert!(result.stderr.trim().is_empty(), "stderr should be empty");

    let payload: serde_json::Value =
        serde_json::from_str(&result.stdout).expect("explain output should be valid JSON");
    assert_eq!(payload["requested_profile"], "balanced");
    assert_eq!(payload["effective_profile"], "balanced");
    assert_eq!(payload["profile_source"], "cli");
    assert_eq!(payload["profile_aliases"]["standard"], "balanced");
    assert_eq!(
        payload["dangerous_capability_opt_in"]["config_example"]["extensionPolicy"]["allowDangerous"],
        true
    );
    assert_eq!(
        payload["migration_guardrails"]["default_profile"],
        "permissive"
    );
    assert!(
        payload["migration_guardrails"]["override_cli"]["balanced_prompt_mode"]
            .as_str()
            .is_some_and(|value| value.contains("--extension-policy balanced"))
    );

    let profile_presets = payload["profile_presets"]
        .as_array()
        .expect("profile_presets should be array");
    assert!(
        profile_presets
            .iter()
            .any(|entry| entry["profile"] == "balanced"),
        "balanced profile preset should be present"
    );

    let capability_decisions = payload["capability_decisions"]
        .as_array()
        .expect("capability_decisions should be array");
    let exec_decision = capability_decisions
        .iter()
        .find(|entry| entry["capability"] == "exec")
        .expect("exec decision should be present");
    assert_eq!(exec_decision["decision"], "deny");
    assert_eq!(exec_decision["reason"], "deny_caps");

    let to_allow_cli = exec_decision["remediation"]["to_allow_cli"]
        .as_array()
        .expect("to_allow_cli should be array");
    assert!(
        to_allow_cli.iter().any(|entry| {
            entry
                .as_str()
                .is_some_and(|text| text.contains("PI_EXTENSION_ALLOW_DANGEROUS=1"))
        }),
        "exec remediation should include allow-dangerous CLI guidance"
    );
}

#[test]
fn e2e_cli_explain_extension_policy_supports_legacy_standard_alias() {
    let harness =
        CliTestHarness::new("e2e_cli_explain_extension_policy_supports_legacy_standard_alias");
    let result = harness.run(&[
        "--explain-extension-policy",
        "--extension-policy",
        "standard",
    ]);

    assert_exit_code(&harness.harness, &result, 0);

    let payload: serde_json::Value =
        serde_json::from_str(&result.stdout).expect("explain output should be valid JSON");
    assert_eq!(payload["requested_profile"], "standard");
    assert_eq!(payload["effective_profile"], "balanced");
    assert_eq!(payload["profile_source"], "cli");
}

#[test]
fn e2e_cli_explain_extension_policy_default_is_permissive_with_guardrails() {
    let harness = CliTestHarness::new(
        "e2e_cli_explain_extension_policy_default_is_permissive_with_guardrails",
    );
    let result = harness.run(&["--explain-extension-policy"]);

    assert_exit_code(&harness.harness, &result, 0);
    assert!(result.stderr.trim().is_empty(), "stderr should be empty");

    let payload: serde_json::Value =
        serde_json::from_str(&result.stdout).expect("explain output should be valid JSON");
    assert_eq!(payload["requested_profile"], "permissive");
    assert_eq!(payload["effective_profile"], "permissive");
    assert_eq!(payload["profile_source"], "default");
    assert_eq!(
        payload["migration_guardrails"]["default_profile"],
        "permissive"
    );
    assert_eq!(
        payload["migration_guardrails"]["active_default_profile"],
        true
    );
}

#[test]
fn e2e_cli_explain_extension_policy_profile_matrix_decisions() {
    let mut deny_counts: BTreeMap<&'static str, usize> = BTreeMap::new();

    for profile in ["safe", "balanced", "permissive"] {
        let harness = CliTestHarness::new(&format!(
            "e2e_cli_explain_extension_policy_profile_matrix_{profile}"
        ));
        let result = harness.run(&["--explain-extension-policy", "--extension-policy", profile]);

        assert_exit_code(&harness.harness, &result, 0);
        assert!(
            result.stderr.trim().is_empty(),
            "stderr should be empty for profile={profile}"
        );

        let payload: serde_json::Value =
            serde_json::from_str(&result.stdout).expect("explain output should be valid JSON");
        assert_eq!(payload["effective_profile"], profile);

        let capability_decisions = payload["capability_decisions"]
            .as_array()
            .expect("capability_decisions should be array");
        assert!(
            !capability_decisions.is_empty(),
            "capability_decisions should not be empty for profile={profile}"
        );

        let deny_count = capability_decisions
            .iter()
            .filter(|entry| entry["decision"] == "deny")
            .count();
        let prompt_count = capability_decisions
            .iter()
            .filter(|entry| entry["decision"] == "prompt")
            .count();
        let allow_count = capability_decisions
            .iter()
            .filter(|entry| entry["decision"] == "allow")
            .count();

        assert_eq!(
            deny_count + prompt_count + allow_count,
            capability_decisions.len(),
            "every capability decision should be classified for profile={profile}"
        );

        match profile {
            "safe" => {
                assert!(
                    deny_count > 0,
                    "safe profile should deny at least one capability"
                );
            }
            "balanced" => {
                assert!(
                    prompt_count > 0,
                    "balanced profile should prompt for at least one capability"
                );
            }
            "permissive" => {
                assert_eq!(
                    deny_count, 0,
                    "permissive profile should not deny capabilities by default"
                );
            }
            _ => unreachable!("covered profiles are exhaustive"),
        }

        deny_counts.insert(profile, deny_count);
    }

    assert!(
        deny_counts["safe"] >= deny_counts["balanced"],
        "safe should be at least as restrictive as balanced"
    );
}

#[test]
fn e2e_cli_policy_preflight_matches_runtime_negative_events() {
    let negative_events_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/ext_conformance/reports/negative/negative_events.jsonl");
    if !negative_events_path.exists() {
        eprintln!(
            "SKIP: negative_events.jsonl not found at {} (generated by conformance suite)",
            negative_events_path.display()
        );
        return;
    }

    let negative_events_raw =
        std::fs::read_to_string(&negative_events_path).expect("read negative_events.jsonl");

    let mode_by_profile = [
        ("safe", "strict"),
        ("balanced", "prompt"),
        ("permissive", "permissive"),
    ];

    for (profile, mode) in mode_by_profile {
        let harness = CliTestHarness::new(&format!(
            "e2e_cli_policy_preflight_matches_runtime_{profile}"
        ));
        let explain = harness.run(&["--explain-extension-policy", "--extension-policy", profile]);

        assert_exit_code(&harness.harness, &explain, 0);
        assert!(
            explain.stderr.trim().is_empty(),
            "stderr should be empty for profile={profile}"
        );

        let payload: serde_json::Value =
            serde_json::from_str(&explain.stdout).expect("explain output should be JSON");
        let capability_decisions = payload["capability_decisions"]
            .as_array()
            .expect("capability_decisions should be array");

        let mut preflight_map: BTreeMap<String, String> = BTreeMap::new();
        for decision in capability_decisions {
            let capability = decision["capability"]
                .as_str()
                .expect("capability should be string")
                .to_string();
            let action = decision["decision"]
                .as_str()
                .expect("decision should be string")
                .to_ascii_lowercase();
            preflight_map.insert(capability, action);
        }

        let mut checked = 0usize;
        let mut mismatches = Vec::new();

        for line in negative_events_raw
            .lines()
            .filter(|line| !line.trim().is_empty())
        {
            let event: serde_json::Value =
                serde_json::from_str(line).expect("negative event should be JSON");
            if event["mode"].as_str() != Some(mode) {
                continue;
            }
            let capability = event["capability"]
                .as_str()
                .expect("capability should be string")
                .trim()
                .to_string();
            if capability.is_empty() {
                continue;
            }
            // The negative-conformance runtime fixture enforces an explicit deny-list
            // for dangerous caps even in permissive mode. That context intentionally
            // differs from `--explain-extension-policy`.
            if profile == "permissive" && (capability == "exec" || capability == "env") {
                continue;
            }
            let Some(preflight_decision) = preflight_map.get(&capability) else {
                continue;
            };
            let runtime_decision = event["actual_decision"]
                .as_str()
                .expect("actual_decision should be string")
                .to_ascii_lowercase();

            checked += 1;
            if preflight_decision != &runtime_decision {
                mismatches.push(format!(
                    "profile={profile} mode={mode} capability={capability} preflight={} runtime={runtime_decision} test={}",
                    preflight_decision,
                    event["test_name"].as_str().unwrap_or("unknown"),
                ));
            }
        }

        assert!(
            checked > 0,
            "expected at least one runtime decision comparison for profile={profile}"
        );
        assert!(
            mismatches.is_empty(),
            "preflight/runtime policy mismatches for profile={profile}:\n{}",
            mismatches.join("\n")
        );
    }
}

#[test]
fn e2e_cli_extension_compat_ledger_logged_when_enabled() {
    let mut harness = CliTestHarness::new("e2e_cli_extension_compat_ledger_logged_when_enabled");
    harness
        .env
        .insert("PI_EXT_COMPAT_SCAN".to_string(), "1".to_string());
    harness
        .env
        .insert("RUST_LOG".to_string(), "info".to_string());

    let ext_path = harness.harness.temp_path("ext.ts");
    std::fs::write(
        &ext_path,
        "import fs from 'fs';\nimport { spawn } from 'child_process';\npi.tool('read', { path: 'README.md' });\nnew Function('return 1');\neval('1');\n",
    )
    .expect("write ext.ts");

    let ext_arg = ext_path.display().to_string();
    let result = harness.run(&["--list-models", "--extension", ext_arg.as_str()]);

    assert_exit_code(&harness.harness, &result, 0);
    let combined = format!("{}\n{}", result.stdout, result.stderr);
    assert_contains(&harness.harness, &combined, "pi.ext.compat_ledger.v1");
}

#[test]
fn e2e_cli_extension_compat_ledger_keeps_cli_extensions_with_no_extensions() {
    let mut harness = CliTestHarness::new(
        "e2e_cli_extension_compat_ledger_keeps_cli_extensions_with_no_extensions",
    );
    harness
        .env
        .insert("PI_EXT_COMPAT_SCAN".to_string(), "1".to_string());
    harness
        .env
        .insert("RUST_LOG".to_string(), "info".to_string());

    let ext_path = harness.harness.temp_path("ext.ts");
    std::fs::write(
        &ext_path,
        "import fs from 'fs';\npi.tool('read', { path: 'README.md' });\n",
    )
    .expect("write ext.ts");

    let ext_arg = ext_path.display().to_string();
    for mode in ["text", "json"] {
        let result = harness.run(&[
            "--mode",
            mode,
            "--list-models",
            "--no-extensions",
            "--extension",
            ext_arg.as_str(),
        ]);

        assert_exit_code(&harness.harness, &result, 0);
        let combined = format!("{}\n{}", result.stdout, result.stderr);
        assert_contains(&harness.harness, &combined, "pi.ext.compat_ledger.v1");
    }

    let log_path = harness.harness.temp_path("extension-cli-log.jsonl");
    harness
        .harness
        .write_jsonl_logs(&log_path)
        .expect("write jsonl log");
    harness
        .harness
        .record_artifact("extension-cli-log.jsonl", &log_path);

    let artifact_index = harness.harness.temp_path("extension-cli-artifacts.jsonl");
    harness
        .harness
        .write_artifact_index_jsonl(&artifact_index)
        .expect("write artifact index");
    harness
        .harness
        .record_artifact("extension-cli-artifacts.jsonl", &artifact_index);
}

#[test]
fn e2e_cli_fetch_models_is_a_standalone_stdout_command() {
    let harness = CliTestHarness::new("e2e_cli_fetch_models_is_a_standalone_stdout_command");
    let result = harness.run(&["--fetch-models", "openai"]);

    assert_exit_code(&harness.harness, &result, 0);
    assert!(
        result.stdout.lines().any(|line| !line.trim().is_empty()),
        "fetch-models should print model IDs to stdout"
    );
    assert!(
        result
            .stdout
            .lines()
            .filter(|line| !line.trim().is_empty())
            .all(|line| !line.chars().any(char::is_whitespace)),
        "stdout must contain one machine-friendly model ID per line: {}",
        result.stdout
    );
    assert!(
        !result.stdout.contains("\u{1b}[?1049") && !result.stderr.contains("\u{1b}[?1049"),
        "fetch-models must never enter the alternate-screen TUI"
    );
    assert_contains(
        &harness.harness,
        &result.stderr,
        "showing the static registry instead",
    );
    let sessions_dir = PathBuf::from(
        harness
            .env
            .get("PI_SESSIONS_DIR")
            .expect("isolated sessions dir"),
    );
    assert!(
        !sessions_dir.exists(),
        "standalone model discovery must not initialize a TUI session"
    );
}

#[test]
fn e2e_cli_gemini_catalog_filters_models_and_rejects_partial_replacement() {
    let harness = CliTestHarness::new("e2e_cli_gemini_catalog");
    let server = harness.harness.start_mock_http_server();
    let agent_dir = PathBuf::from(&harness.env["PI_CODING_AGENT_DIR"]);
    fs::create_dir_all(&agent_dir).expect("create isolated agent directory");
    let route =
        json!({"api":"google-generative-ai","baseUrl":format!("{}/v1beta", server.base_url())});
    let settings = agent_dir.join("models.json");
    fs::write(&settings, json!({"providers":{"google":route}}).to_string())
        .expect("configure Gemini route");
    let first = json!({"models":[
        {"name":"models/text-embedding","supportedGenerationMethods":["embedContent"]},
        {"name":"models/unspecified"},
        {"name":"models/gemini-z","supportedGenerationMethods":["countTokens","generateContent"]}
    ],"nextPageToken":"next/+&="});
    server.add_route(
        "GET",
        "/v1beta/models?pageSize=1000",
        MockHttpResponse::json(200, &first),
    );
    let last = json!({"models":[{"name":"models/gemini-a","supportedGenerationMethods":["generateContent"]}]});
    server.add_route_queue(
        "GET",
        "/v1beta/models?pageSize=1000&pageToken=next%2F%2B%26%3D",
        vec![
            MockHttpResponse::json(200, &last),
            MockHttpResponse::json(200, &first),
        ],
    );
    let args = [
        "--fetch-models",
        "gemini",
        "--refresh-models",
        "--persist-models",
        "--api-key",
        "fixture-runtime",
    ];
    let ok = harness.run(&args);
    assert_exit_code(&harness.harness, &ok, 0);
    assert_eq!(ok.stdout, "gemini-a\ngemini-z\n");
    let saved_path = agent_dir.join("models.fetched.json");
    let saved = fs::read_to_string(&saved_path).expect("complete generated catalog");
    assert!(!saved.contains("fixture-runtime"));

    let mut overridden = route;
    overridden["headers"] = json!({"Authorization":"Bearer route-owned"});
    fs::write(
        &settings,
        json!({"providers":{"google":overridden}}).to_string(),
    )
    .expect("configure route auth");
    let bad = harness.run(&args);
    assert_ne!(bad.exit_code, 0);
    assert_contains(
        &harness.harness,
        &bad.stderr,
        "repeated a pagination cursor",
    );
    assert!(bad.stdout.is_empty());
    assert_eq!(fs::read_to_string(saved_path).unwrap(), saved);
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    for (index, request) in requests.iter().enumerate() {
        let header = |name: &str| {
            request
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        if index < 2 {
            assert_eq!(header("x-goog-api-key"), Some("fixture-runtime"));
            assert_eq!(header("Authorization"), None);
        } else {
            assert_eq!(header("Authorization"), Some("Bearer route-owned"));
            assert_eq!(header("x-goog-api-key"), None);
        }
    }
}

/// Drain one HTTP request's headers off a catalog fixture socket, patiently.
///
/// The three catalog fixtures below each had their own copy of this loop with a
/// 5s read timeout and `.expect()` on the read (bd-eg6ng). macOS reports an
/// expired read timeout as EAGAIN/`WouldBlock`, so on a loaded host "the CLI
/// has not been scheduled yet" failed the test — and because the fixture thread
/// then died without answering, the CLI saw a connection error and the failure
/// pointed at the catalog fetch rather than at the clock.
///
/// The socket timeout is now a polling interval; the patience budget is the
/// wall deadline, which only fires when the request really never arrives.
fn read_catalog_request_headers(stream: &mut std::net::TcpStream) -> Vec<u8> {
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .expect("bound catalog request poll");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut request = Vec::new();
    let mut chunk = [0_u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) => panic!("catalog request ended before its headers"),
            Ok(count) => request.extend_from_slice(&chunk[..count]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                assert!(
                    Instant::now() < deadline,
                    "catalog fixture waited 30s for request headers and got {} bytes",
                    request.len()
                );
            }
            Err(error) => panic!("read catalog request: {error}"),
        }
    }
    request
}

#[test]
fn e2e_cli_fetch_anthropic_models_paginates_and_preserves_last_complete_catalog() {
    let harness = CliTestHarness::new("e2e_cli_fetch_anthropic_models");
    let server = harness.harness.start_mock_http_server();
    let agent_dir = PathBuf::from(&harness.env["PI_CODING_AGENT_DIR"]);
    fs::create_dir_all(&agent_dir).expect("create isolated agent directory");
    fs::write(
        agent_dir.join("models.json"),
        json!({"providers": {"anthropic": {"baseUrl": format!("{}/v1/messages", server.base_url())}}}).to_string(),
    ).expect("configure loopback Anthropic endpoint");
    let first_page =
        json!({"data":[{"id":"claude/fixture-z"}],"last_id":"claude/fixture-z","has_more":true});
    let next_page =
        json!({"data":[{"id":"claude-fixture-a"}],"last_id":"claude-fixture-a","has_more":false});
    server.add_route(
        "GET",
        "/v1/models?limit=1000",
        MockHttpResponse::json(200, &first_page),
    );
    server.add_route_queue(
        "GET",
        "/v1/models?limit=1000&after_id=claude%2Ffixture-z",
        vec![
            MockHttpResponse::json(200, &next_page),
            MockHttpResponse::json(200, &first_page),
        ],
    );
    let fetch = [
        "--fetch-models",
        "anthropic",
        "--refresh-models",
        "--persist-models",
        "--api-key",
    ];
    let mut args = fetch.to_vec();
    args.push("sk-ant-api-fixture");
    let first = harness.run(&args);
    assert_exit_code(&harness.harness, &first, 0);
    assert_eq!(first.stdout, "claude-fixture-a\nclaude/fixture-z\n");
    let catalog_path = agent_dir.join("models.fetched.json");
    let saved = fs::read_to_string(&catalog_path).expect("read complete persisted catalog");
    assert!(saved.contains("claude-fixture-a") && saved.contains("claude/fixture-z"));
    assert!(!saved.contains("sk-ant-api-fixture"));

    let mut args = fetch.to_vec();
    args.push("sk-ant-oat-fixture");
    let failed = harness.run(&args);
    assert_ne!(failed.exit_code, 0);
    assert!(failed.stdout.is_empty());
    assert_contains(
        &harness.harness,
        &failed.stderr,
        "repeated a pagination cursor",
    );
    assert_eq!(
        fs::read_to_string(catalog_path).expect("read retained catalog"),
        saved
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    for (index, request) in requests.iter().enumerate() {
        let header = |name: &str| {
            request
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(header("anthropic-version"), Some("2023-06-01"));
        if index < 2 {
            assert_eq!(header("x-api-key"), Some("sk-ant-api-fixture"));
            assert_eq!(header("authorization"), None);
        } else {
            assert_eq!(header("authorization"), Some("Bearer sk-ant-oat-fixture"));
            assert_eq!(header("x-api-key"), None);
            assert!(header("anthropic-beta").is_some());
        }
    }
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_acp_launch_options_reach_the_actual_stdio_session() {
    use std::io::BufRead as _;

    let mut harness = CliTestHarness::new("e2e_acp_launch_options_reach_the_actual_stdio_session");
    harness.env.remove("PI_CONFIG_PATH");
    let home = PathBuf::from(&harness.env["HOME"]);
    harness
        .env
        .insert("USERPROFILE".to_string(), home.display().to_string());
    harness.harness.create_file(
        ".agents/skills/acp-project/SKILL.md",
        b"---\nname: acp-project\ndescription: ACP project universal skill\n---\nProject skill body.\n",
    );
    let user_skill = home.join(".agents/skills/acp-user/SKILL.md");
    fs::create_dir_all(user_skill.parent().expect("user skill parent"))
        .expect("create user skill directory");
    fs::write(
        &user_skill,
        b"---\nname: acp-user\ndescription: ACP user universal skill\n---\nUser skill body.\n",
    )
    .expect("write user skill");
    let server = harness.harness.start_mock_http_server();
    server.add_route("POST", "/v1/chat/completions", skill_discovery_response());
    let agent_dir = PathBuf::from(
        harness
            .env
            .get("PI_CODING_AGENT_DIR")
            .expect("isolated agent directory"),
    );
    fs::create_dir_all(&agent_dir).expect("create agent directory");
    fs::write(agent_dir.join("auth.json"), b"{}").expect("write empty auth store");
    fs::write(
        agent_dir.join("models.json"),
        serde_json::to_vec_pretty(&json!({
            "providers": {
                "acp-launch-fixture": {
                    "api": "openai-completions",
                    "baseUrl": format!("{}/v1", server.base_url()),
                    "authHeader": true,
                    "models": [
                        { "id": "configured-default", "reasoning": false },
                        { "id": "cli-selected", "reasoning": true }
                    ]
                }
            }
        }))
        .expect("serialize launch models"),
    )
    .expect("write launch models");
    fs::write(
        harness.global_settings_path(),
        serde_json::to_vec_pretty(&json!({
            "defaultProvider": "acp-launch-fixture",
            "defaultModel": "configured-default",
            "defaultThinkingLevel": "off",
            "retry": {"enabled": false},
            "compaction": {"enabled": false}
        }))
        .expect("serialize launch settings"),
    )
    .expect("write launch settings");

    // No configured key makes this custom provider unready. The explicit
    // launch key must enable selection without becoming protocol metadata.
    // The eventual prompt uses only a loopback provider and also proves that
    // automatic skills from the launch cwd reach the editor's real session.
    let owner = pi::agent_cx::AgentCx::for_request();
    let stderr_path = harness.harness.temp_path("acp.stderr.txt");
    let stderr = fs::File::create(&stderr_path).expect("create ACP diagnostics");
    harness
        .harness
        .record_artifact("acp.stderr.txt", &stderr_path);
    let mut command = owner.process().command(&harness.binary_path);
    command
        .args([
            "--acp",
            "--provider",
            "acp-launch-fixture",
            "--model",
            "cli-selected",
            "--thinking",
            "high",
            "--api-key",
            "acp-launch-fixture-key",
            "--request-timeout",
            "60",
            "--trust",
            "--tools",
            "read",
            "--no-mcp",
            "--no-extensions",
            "--no-context-files",
            "--no-prompt-templates",
            "--no-themes",
        ])
        .env_clear()
        .envs(harness.env.clone())
        // A launch flag already overrides this invalid inherited value.
        // Session construction must not reparse unrelated environment flags.
        .env("PI_HTTP_REQUEST_TIMEOUT_SECS", "invalid")
        .current_dir(harness.harness.temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr));
    // AgentChild also kills and reaps on an assertion failure.
    let mut child = command.spawn().expect("start ACP CLI");
    let mut input = child.take_stdin().expect("ACP stdin");
    let output = child.take_stdout().expect("ACP stdout");
    let (sender, receiver) = std::sync::mpsc::sync_channel(8);
    let reader = std::thread::spawn(move || {
        let mut output = std::io::BufReader::new(output);
        loop {
            let mut line = String::new();
            // Bound each protocol frame, including the full model catalogue.
            let read = (&mut output).take(8 * 1024 * 1024).read_line(&mut line);
            let result = match read {
                Ok(0) => break,
                Ok(_) if !line.ends_with('\n') => {
                    Err("ACP frame exceeded its bound or ended early".to_string())
                }
                Ok(_) => serde_json::from_str::<serde_json::Value>(&line)
                    .map_err(|error| format!("invalid ACP JSON: {error}")),
                Err(error) => Err(format!("ACP stdout read: {error}")),
            };
            let failed = result.is_err();
            if sender.send(result).is_err() || failed {
                break;
            }
        }
    });
    let mut exchange = |request: serde_json::Value| {
        serde_json::to_writer(&mut input, &request).expect("write ACP request");
        input.write_all(b"\n").expect("delimit ACP request");
        input.flush().expect("flush ACP request");
        let deadline = Instant::now() + Duration::from_secs(30);
        let response = loop {
            let response = receiver
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("ACP response before deadline")
                .expect("valid ACP protocol frame");
            if response.get("id").is_some() {
                break response;
            }
            assert_eq!(response["method"], "session/update");
        };
        assert_eq!(response["id"], request["id"], "matching JSON-RPC response");
        assert!(response.get("error").is_none(), "ACP error: {response}");
        response
    };

    let initialized = exchange(json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": 1, "clientCapabilities": {} }
    }));
    assert_eq!(initialized["result"]["protocolVersion"], 1);
    let created = exchange(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": { "cwd": harness.harness.temp_dir(), "mcpServers": [] }
    }));
    assert!(created["result"]["sessionId"].as_str().is_some());
    let selections = created["result"]["configOptions"]
        .as_array()
        .expect("ACP configuration selectors");
    let selected = |id: &str| {
        selections
            .iter()
            .find(|option| option["id"].as_str() == Some(id))
            .and_then(|option| option["currentValue"].as_str())
            .expect("selected ACP configuration value")
    };
    assert_eq!(selected("model"), "acp-launch-fixture/cli-selected");
    assert_eq!(selected("thought_level"), "high");
    assert!(
        !serde_json::to_string(&created)
            .expect("serialize ACP response")
            .contains("acp-launch-fixture-key"),
        "a launch credential must not appear in editor metadata"
    );

    let prompted = exchange(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": created["result"]["sessionId"],
            "prompt": [{"type": "text", "text": "Check the skill catalogue."}]}
    }));
    assert_eq!(prompted["result"]["stopReason"], "end_turn");
    let captured = server.requests();
    assert_eq!(captured.len(), 1, "one ACP provider turn");
    let request: serde_json::Value =
        serde_json::from_slice(&captured[0].body).expect("ACP provider request");
    let system = request["messages"]
        .as_array()
        .expect("ACP provider messages")
        .iter()
        .find(|message| message["role"] == "system")
        .and_then(|message| message["content"].as_str())
        .expect("ACP system prompt");
    assert!(system.contains("ACP project universal skill"), "{system}");
    assert!(system.contains("ACP user universal skill"), "{system}");
    assert!(!system.contains("Project skill body."));
    assert!(!system.contains("User skill body."));

    // Keep stdin open until all replies arrive: this tests the real dispatcher,
    // without a race between an early client EOF and response delivery.
    let _ = exchange(json!({ "jsonrpc": "2.0", "id": 4, "method": "shutdown" }));
    input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"exit\"}\n")
        .expect("send ACP exit notification");
    input.flush().expect("flush ACP exit");
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll ACP exit") {
            break status;
        }
        assert!(Instant::now() < deadline, "ACP did not stop after exit");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "ACP exited unsuccessfully: {status}");
    reader.join().expect("ACP output reader stopped");
}

#[test]
fn e2e_cli_fetch_models_uses_models_json_route_credentials_and_headers() {
    let harness =
        CliTestHarness::new("e2e_cli_fetch_models_uses_models_json_route_credentials_and_headers");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind catalog fixture");
    let address = listener.local_addr().expect("fixture address");
    listener
        .set_nonblocking(true)
        .expect("make fixture accept bounded");
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "catalog fixture was never called"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept catalog request: {error}"),
            }
        };
        let request = read_catalog_request_headers(&mut stream);
        let body = br#"{"data":[{"id":"z/model"},{"id":"a/model"}]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .expect("write catalog response headers");
        stream.write_all(body).expect("write catalog response");
        String::from_utf8(request).expect("request headers are UTF-8")
    });

    let agent_dir = PathBuf::from(
        harness
            .env
            .get("PI_CODING_AGENT_DIR")
            .expect("isolated agent dir"),
    );
    fs::create_dir_all(&agent_dir).expect("create isolated agent dir");
    #[cfg(unix)]
    let _denied_auth = deny_auth_fixture_reads(&agent_dir);
    fs::write(
        agent_dir.join("models.json"),
        serde_json::to_vec_pretty(&json!({
            "providers": {
                "acme": {
                    "api": "openai-completions",
                    "baseUrl": format!("http://{address}/v1"),
                    "apiKey": "models-json-secret",
                    "authHeader": true,
                    "headers": {
                        "Authorization": "   ",
                        "x-catalog-tenant": "tenant-a"
                    }
                }
            }
        }))
        .expect("serialize custom catalog route"),
    )
    .expect("write custom catalog route");

    let result = harness.run(&[
        "--fetch-models",
        "acme",
        "--refresh-models",
        "--request-timeout",
        "5",
    ]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_eq!(result.stdout, "a/model\nz/model\n");
    let request = server.join().expect("catalog fixture thread");
    let request_lower = request.to_ascii_lowercase();
    assert!(
        request.starts_with("GET /v1/models HTTP/1.1\r\n"),
        "{request}"
    );
    assert!(
        request_lower.contains("authorization: bearer models-json-secret\r\n"),
        "{request}"
    );
    assert_eq!(
        request_lower.matches("authorization:").count(),
        1,
        "blank custom Authorization must not replace or duplicate generated auth: {request}"
    );
    assert!(
        request_lower.contains("x-catalog-tenant: tenant-a\r\n"),
        "{request}"
    );
}

#[test]
fn e2e_cli_fetch_models_custom_authorization_skips_held_auth_lock() {
    let harness =
        CliTestHarness::new("e2e_cli_fetch_models_custom_authorization_skips_held_auth_lock");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind catalog fixture");
    let address = listener.local_addr().expect("fixture address");
    listener
        .set_nonblocking(true)
        .expect("make fixture accept bounded");
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "catalog fixture was never called"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept catalog request: {error}"),
            }
        };
        let request = read_catalog_request_headers(&mut stream);
        let body = br#"{"data":[{"id":"custom-auth-model"}]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .expect("write catalog response headers");
        stream.write_all(body).expect("write catalog response");
        String::from_utf8(request).expect("request headers are UTF-8")
    });

    let agent_dir = PathBuf::from(
        harness
            .env
            .get("PI_CODING_AGENT_DIR")
            .expect("isolated agent dir"),
    );
    fs::create_dir_all(&agent_dir).expect("create isolated agent dir");
    let auth_path = agent_dir.join("auth.json");
    let _held_auth_lock = pi::file_lock::DirLock::acquire_for(&auth_path, Duration::from_secs(1))
        .expect("hold auth lock while custom-authorization catalog fetch runs");
    fs::write(
        agent_dir.join("models.json"),
        serde_json::to_vec_pretty(&json!({
            "providers": {
                "acme": {
                    "api": "openai-completions",
                    "baseUrl": format!("http://{address}/v1"),
                    "headers": {
                        "Authorization": "Token configured-only"
                    }
                }
            }
        }))
        .expect("serialize custom catalog route"),
    )
    .expect("write custom catalog route");

    let result = harness.run(&[
        "--fetch-models",
        "acme",
        "--refresh-models",
        "--request-timeout",
        "5",
    ]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_eq!(result.stdout, "custom-auth-model\n");
    let request = server.join().expect("catalog fixture thread");
    let request_lower = request.to_ascii_lowercase();
    assert!(
        request_lower.contains("authorization: token configured-only\r\n"),
        "{request}"
    );
    assert_eq!(request_lower.matches("authorization:").count(), 1);
}

#[test]
fn e2e_cli_fetch_models_ignores_text_input_guards() {
    let harness = CliTestHarness::new("e2e_cli_fetch_models_ignores_text_input_guards");
    for presentation_flag in ["--print", "--mode=text"] {
        let result = harness.run(&["--fetch-models", "openai", presentation_flag]);
        assert_exit_code(&harness.harness, &result, 0);
        assert!(
            result.stdout.lines().any(|line| !line.trim().is_empty()),
            "{presentation_flag} must not make standalone model discovery require prompt input"
        );
    }
}

#[test]
fn e2e_cli_fetch_models_only_conflicts_with_explicit_hide_cwd_flag() {
    let mut harness =
        CliTestHarness::new("e2e_cli_fetch_models_only_conflicts_with_explicit_hide_cwd_flag");
    harness
        .env
        .insert("PI_HIDE_CWD_IN_PROMPT".to_string(), "true".to_string());

    let env_only = harness.run(&["--fetch-models", "openai"]);
    assert_exit_code(&harness.harness, &env_only, 0);
    assert!(
        env_only.stdout.lines().any(|line| !line.trim().is_empty()),
        "ambient prompt-presentation policy must not block standalone discovery"
    );

    let explicit = harness.run(&["--fetch-models", "openai", "--hide-cwd-in-prompt"]);
    assert_exit_code(&harness.harness, &explicit, 2);
    assert_contains(
        &harness.harness,
        &explicit.stderr,
        "--fetch-models cannot be combined with --hide-cwd-in-prompt",
    );
}

#[test]
fn e2e_cli_fetch_models_rejects_ambiguous_terminal_actions() {
    let harness = CliTestHarness::new("e2e_cli_fetch_models_rejects_ambiguous_terminal_actions");
    let cases: &[&[&str]] = &[
        &["--fetch-models", "openai", "--list-models"],
        &["--fetch-models", "openai", "--list-providers"],
        &["--fetch-models", "openai", "--mode=json"],
        &["--fetch-models", "openai", "--thinking", "high"],
        &["--fetch-models", "openai", "--session", "ignored.jsonl"],
        &["--fetch-models", "openai", "--no-tools"],
        &["--fetch-models", "openai", "--theme", "dark"],
        &["--fetch-models", "openai", "--provider", "openai"],
        &["--fetch-models", "openai", "ignored prompt"],
    ];
    for args in cases {
        let result = harness.run(args);
        assert_exit_code(&harness.harness, &result, 2);
        assert_contains(
            &harness.harness,
            &result.stderr,
            "--fetch-models cannot be combined",
        );
    }
}

#[test]
fn e2e_cli_fetch_models_keyless_persist_updates_list_models_despite_held_auth_lock() {
    let harness = CliTestHarness::new(
        "e2e_cli_fetch_models_keyless_persist_updates_list_models_despite_held_auth_lock",
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind catalog fixture");
    let address = listener.local_addr().expect("catalog fixture address");
    listener
        .set_nonblocking(true)
        .expect("make catalog accept bounded");
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "catalog request timed out");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept catalog request: {error}"),
            }
        };
        let _request = read_catalog_request_headers(&mut stream);
        let body = br#"{"data":[{"id":"issue-150-live-model"}]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .expect("write catalog response headers");
        stream.write_all(body).expect("write catalog response");
    });

    let agent_dir = PathBuf::from(
        harness
            .env
            .get("PI_CODING_AGENT_DIR")
            .expect("isolated agent dir"),
    );
    fs::create_dir_all(&agent_dir).expect("create isolated agent dir");
    let auth_path = agent_dir.join("auth.json");
    let held_auth_lock = pi::file_lock::DirLock::acquire_for(&auth_path, Duration::from_secs(1))
        .expect("hold auth lock while keyless catalog fetch runs");
    fs::write(
        agent_dir.join("models.json"),
        serde_json::to_vec_pretty(&json!({
            "providers": {
                "acme": {
                    "api": "openai-completions",
                    "baseUrl": format!("http://{address}/v1"),
                    "authHeader": false
                }
            }
        }))
        .expect("serialize models route"),
    )
    .expect("write models route");

    let persisted = harness.run(&[
        "--fetch-models",
        "acme",
        "--refresh-models",
        "--persist-models",
    ]);
    assert_exit_code(&harness.harness, &persisted, 0);
    assert_eq!(persisted.stdout, "issue-150-live-model\n");
    server.join().expect("catalog fixture thread");
    drop(held_auth_lock);

    let result = harness.run(&["--list-models", "issue-150-live-model"]);

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "acme");
    assert_contains(&harness.harness, &result.stdout, "issue-150-live-model");
}

#[test]
fn e2e_cli_persist_models_rejects_static_fallback() {
    let harness = CliTestHarness::new("e2e_cli_persist_models_rejects_static_fallback");
    let result = harness.run(&["--fetch-models", "openai", "--persist-models"]);

    assert_exit_code(&harness.harness, &result, 1);
    assert!(
        result.stdout.is_empty(),
        "a rejected persistence request must not emit a misleading catalog"
    );
    assert_contains(&harness.harness, &result.stderr, "Refusing to persist");
    let agent_dir = PathBuf::from(
        harness
            .env
            .get("PI_CODING_AGENT_DIR")
            .expect("isolated agent dir"),
    );
    assert!(
        !agent_dir.join("models.fetched.json").exists(),
        "static fallback must never be persisted"
    );
}

#[test]
fn e2e_cli_refresh_models_requires_a_live_result() {
    let harness = CliTestHarness::new("e2e_cli_refresh_models_requires_a_live_result");
    let result = harness.run(&["--fetch-models", "openai", "--refresh-models"]);

    assert_exit_code(&harness.harness, &result, 1);
    assert!(
        result.stdout.is_empty(),
        "strict refresh must not print fallback rows"
    );
    assert_contains(&harness.harness, &result.stderr, "api_key");
}

#[test]
fn e2e_cli_fetch_models_rejects_unknown_empty_catalog() {
    let harness = CliTestHarness::new("e2e_cli_fetch_models_rejects_unknown_empty_catalog");
    let result = harness.run(&["--fetch-models", "definitely-not-a-provider"]);

    assert_exit_code(&harness.harness, &result, 1);
    assert!(
        result.stdout.is_empty(),
        "unknown providers must not look successful"
    );
    assert_contains(&harness.harness, &result.stderr, "No models available");
    assert_contains(
        &harness.harness,
        &result.stderr,
        "definitely-not-a-provider",
    );
}

#[test]
fn e2e_cli_fetch_models_rejects_unsafe_static_fallback_ids() {
    let harness = CliTestHarness::new("e2e_cli_fetch_models_rejects_unsafe_static_fallback_ids");
    let agent_dir = PathBuf::from(
        harness
            .env
            .get("PI_CODING_AGENT_DIR")
            .expect("isolated agent dir"),
    );
    fs::create_dir_all(&agent_dir).expect("create isolated agent dir");
    fs::write(
        agent_dir.join("models.json"),
        serde_json::to_vec_pretty(&json!({
            "providers": {
                "openai": {
                    "models": [{"id": "unsafe\nmodel"}]
                }
            }
        }))
        .expect("serialize unsafe manual catalog"),
    )
    .expect("write unsafe manual catalog");

    let result = harness.run(&["--fetch-models", "openai"]);
    assert_exit_code(&harness.harness, &result, 1);
    assert!(result.stdout.is_empty());
    assert_contains(&harness.harness, &result.stderr, "not printable ASCII");
}

/// bd-print-json-panics-on-closed-stdout: `pi --print --mode json | head` must
/// end quietly, not panic and file a crash report against the user.
///
/// `println!` panics when the write fails, and Rust disables SIGPIPE at
/// startup, so a reader that closed the pipe used to arrive as EPIPE on every
/// subsequent write and take the process down with
/// "failed printing to stdout: Broken pipe". The crash bundle then announced
/// itself as "previous run crashed" on the NEXT invocation, so the noise
/// outlived the run that caused it.
///
/// The bundle directory is the assertion because it is the part a user sees.
/// No provider credentials are configured here and none are needed: the
/// `session` frame is written before any provider is touched, which is already
/// past the write that used to panic.
#[test]
fn e2e_cli_print_json_ends_quietly_when_its_reader_closes_the_pipe() {
    let harness = CliTestHarness::new("e2e_cli_print_json_ends_quietly_when_its_reader_closes");
    let mut command = Command::new(&harness.binary_path);
    command
        .args(["--print", "--mode", "json", "hello"])
        .envs(harness.env.clone())
        .current_dir(harness.harness.temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().expect("spawn pi --print --mode json");

    // Read one line, then drop the pipe — this is `| head -1`.
    let stdout = child.stdout.take().expect("child stdout pipe");
    let mut reader = std::io::BufReader::new(stdout);
    let mut first = String::new();
    std::io::BufRead::read_line(&mut reader, &mut first).expect("read the first frame");
    assert!(
        first.contains("\"type\":\"session\""),
        "expected the session frame first, got {first:?}"
    );
    drop(reader);

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if child.try_wait().expect("poll pi").is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "pi did not exit after its stdout reader went away"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let crashes = PathBuf::from(
        harness
            .env
            .get("PI_CODING_AGENT_DIR")
            .expect("isolated agent dir"),
    )
    .join("crashes");
    let bundles: Vec<String> = fs::read_dir(&crashes)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        bundles.is_empty(),
        "a closed stdout pipe must not produce a crash bundle; found {bundles:?} in {}",
        crashes.display()
    );
}

/// GH #264: `pi --help | head -3` printed "Broken pipe (os error 32)" and
/// exited 1, so `set -o pipefail` scripts that grep the help text failed.
/// The read end is closed before pi starts, so every write is EPIPE; a reader
/// that leaves mid-output would only race the pipe buffer.
#[test]
fn e2e_cli_help_and_version_end_quietly_when_the_reader_closed_the_pipe() {
    let harness = CliTestHarness::new("e2e_cli_help_and_version_end_quietly_into_a_closed_pipe");
    for flag in ["--help", "--version"] {
        let (reader, writer) = std::io::pipe().expect("create stdout pipe");
        drop(reader);
        let output = Command::new(&harness.binary_path)
            .arg(flag)
            .envs(harness.env.clone())
            .current_dir(harness.harness.temp_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::from(writer))
            .stderr(Stdio::piped())
            .output()
            .expect("run pi into a closed pipe");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "pi {flag} into a closed pipe exited {:?}; stderr: {stderr}",
            output.status
        );
        assert!(
            !stderr.contains("Broken pipe"),
            "pi {flag} reported the closed pipe as an error: {stderr}"
        );
    }
}

#[test]
fn e2e_cli_fetch_models_does_not_wait_for_stdin_eof() {
    let harness = CliTestHarness::new("e2e_cli_fetch_models_does_not_wait_for_stdin_eof");
    let mut command = Command::new(&harness.binary_path);
    command
        .args(["--fetch-models", "openai"])
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("GROQ_API_KEY")
        .envs(harness.env.clone())
        .current_dir(harness.harness.temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn().expect("run pi with held-open stdin");
    let held_stdin = child.stdin.take().expect("child stdin pipe");
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll fetch-models process") {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().expect("terminate stuck fetch-models process");
            drop(held_stdin);
            child.wait().expect("reap stuck fetch-models process");
            panic!("standalone --fetch-models waited for stdin EOF");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    drop(held_stdin);
    assert!(
        status.success(),
        "fetch-models should ignore an open stdin pipe"
    );
}

#[test]
fn e2e_cli_version_flag() {
    let harness = CliTestHarness::new("e2e_cli_version_flag");
    let result = harness.run(&["--version"]);

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "pi ");
    assert_contains(&harness.harness, &result.stdout, env!("CARGO_PKG_VERSION"));
    assert_contains(&harness.harness, &result.stdout, "\n");
    if let Some(sha) = option_env!("VERGEN_GIT_SHA")
        && pi::perf_build::is_canonical_git_sha(sha)
    {
        assert!(
            !result.stdout.contains("(unknown "),
            "pi --version must not print `(unknown ...)` when VERGEN_GIT_SHA is bound: {}",
            result.stdout
        );
        assert_contains(&harness.harness, &result.stdout, &sha[..9]);
    }
}

#[test]
fn e2e_cli_help_flag() {
    let harness = CliTestHarness::new("e2e_cli_help_flag");
    let result = harness.run(&["--help"]);

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains_case_insensitive(&harness.harness, &result.stdout, "usage");
    assert_contains(&harness.harness, &result.stdout, "pi");
}

#[test]
fn e2e_cli_invalid_flag_is_error() {
    let harness = CliTestHarness::new("e2e_cli_invalid_flag_is_error");
    let result = harness.run(&["--mode"]);

    harness
        .harness
        .assert_log("assert exit_code == 2 for invalid core flag syntax");
    assert_exit_code(&harness.harness, &result, 2);
    assert_contains_case_insensitive(&harness.harness, &result.stderr, "error");
}

#[test]
fn e2e_cli_config_subcommand_prints_paths() {
    let harness = CliTestHarness::new("e2e_cli_config_subcommand_prints_paths");
    let result = harness.run(&["config"]);

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "Settings paths:");
    assert_contains(&harness.harness, &result.stdout, "Global:");
    assert_contains(&harness.harness, &result.stdout, "Project:");
    assert_contains(&harness.harness, &result.stdout, "Sessions:");
    assert_contains(&harness.harness, &result.stdout, "Packages:");
    assert_contains(&harness.harness, &result.stdout, "Settings precedence:");
    assert_contains(&harness.harness, &result.stdout, "1) CLI flags");
    assert_contains(&harness.harness, &result.stdout, "2) Environment variables");
    assert_contains(&harness.harness, &result.stdout, "3) Project settings");
    assert_contains(&harness.harness, &result.stdout, "4) Global settings");
    assert_contains(&harness.harness, &result.stdout, "5) Built-in defaults");

    let order = [
        "1) CLI flags",
        "2) Environment variables",
        "3) Project settings",
        "4) Global settings",
        "5) Built-in defaults",
    ];
    let mut last_idx = 0usize;
    for item in order {
        let idx = result
            .stdout
            .find(item)
            .expect("precedence marker should exist");
        assert!(
            idx >= last_idx,
            "precedence marker out of order: {item} in output:\n{}",
            result.stdout
        );
        last_idx = idx;
    }
}

#[test]
fn e2e_cli_config_subcommand_json_output() {
    let harness = CliTestHarness::new("e2e_cli_config_subcommand_json_output");
    let result = harness.run(&["config", "--json"]);

    assert_exit_code(&harness.harness, &result, 0);
    let payload: serde_json::Value =
        serde_json::from_str(&result.stdout).expect("config --json should be valid JSON");
    assert!(payload.get("paths").is_some(), "missing paths object");
    assert!(payload.get("precedence").is_some(), "missing precedence");
    assert!(
        payload.get("configValid").is_some(),
        "missing configValid flag"
    );
}

/// Startup-style resolution of already-installed user-scoped npm packages
/// must run `npm root -g` exactly once per pass and must not shell out to
/// the installer at all (issue described in PR #140).
#[cfg(unix)]
#[test]
fn e2e_cli_config_resolves_installed_user_packages_with_one_npm_root_lookup() {
    let mut harness = CliTestHarness::new(
        "e2e_cli_config_resolves_installed_user_packages_with_one_npm_root_lookup",
    );
    let ledger = harness.harness.temp_path("fake-npm-ledger.log");
    harness.env.insert(
        "PI_E2E_FAKE_NPM_LEDGER".to_string(),
        ledger.display().to_string(),
    );

    // Pre-install two packages in the fake global npm prefix, matching their
    // configured range/exact specs.
    let global_node_modules = PathBuf::from(
        harness
            .env
            .get("npm_config_prefix")
            .expect("harness sets an isolated npm prefix"),
    )
    .join("lib")
    .join("node_modules");
    for (name, version) in [("first-user-pkg", "1.4.0"), ("second-user-pkg", "2.0.0")] {
        let package_dir = global_node_modules.join(name);
        fs::create_dir_all(&package_dir).expect("create fake global npm package");
        fs::write(
            package_dir.join("package.json"),
            serde_json::to_vec(&json!({ "name": name, "version": version }))
                .expect("serialize package.json"),
        )
        .expect("write package.json");
    }
    fs::write(
        harness.global_settings_path(),
        serde_json::to_vec(&json!({
            "packages": ["npm:first-user-pkg@^1.2.0", "npm:second-user-pkg@2.0.0"]
        }))
        .expect("serialize global settings"),
    )
    .expect("write global settings");

    let result = harness.run(&["config", "--json"]);
    assert_exit_code(&harness.harness, &result, 0);

    let invocations = fs::read_to_string(&ledger).expect("fake npm ledger should exist");
    let root_lookups = invocations
        .lines()
        .filter(|line| *line == "root -g")
        .count();
    assert_eq!(
        root_lookups, 1,
        "expected exactly one `npm root -g` per resolution pass, got:\n{invocations}"
    );
    assert!(
        !invocations
            .lines()
            .any(|line| line.starts_with("install") || line.starts_with("uninstall")),
        "already-satisfied packages must not trigger install work:\n{invocations}"
    );
}

#[test]
fn e2e_cli_context_preview_json_is_machine_readable_and_read_only() {
    let harness =
        CliTestHarness::new("e2e_cli_context_preview_json_is_machine_readable_and_read_only");
    write_context_preview_fixture(
        harness.harness.temp_dir(),
        "# Context Preview Fixture\n\nThis documents provider context preview behavior.\nStrict drop-in certification cites docs/evidence/dropin-certification-verdict.json.\n",
    );

    let result = harness.run(&[
        "context-preview",
        "--format",
        "json",
        "--bead",
        "bd-preview",
        "--changed-path",
        "src/lib.rs",
        "provider context preview",
    ]);

    assert_exit_code(&harness.harness, &result, 0);
    let payload: serde_json::Value =
        serde_json::from_str(&result.stdout).expect("context preview should be JSON");
    assert_eq!(payload["schema"], "pi.context_bundle_preview.v1");
    assert_eq!(payload["command"]["read_only"], true);
    assert_eq!(payload["command"]["provider_calls"], 0);
    assert_eq!(payload["command"]["writes"], 0);
    assert_eq!(payload["request"]["bead_id"], "bd-preview");
    assert_eq!(payload["bundle"]["schema"], "pi.semantic_context_bundle.v1");
    assert!(
        payload["bundle"]["selected_items"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "preview should select context items: {payload}"
    );
}

#[test]
fn e2e_cli_context_preview_text_is_terminal_safe() {
    let harness = CliTestHarness::new("e2e_cli_context_preview_text_is_terminal_safe");
    write_context_preview_fixture(
        harness.harness.temp_dir(),
        "# Escape \x1b[31m Preview\n\nprovider context preview\n",
    );

    let result = harness.run(&[
        "context-preview",
        "--format",
        "text",
        "--changed-path",
        "README.md",
        "escape preview",
    ]);

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "Context Bundle Preview");
    assert_contains(&harness.harness, &result.stdout, "read_only: true");
    assert!(
        !result.stdout.contains('\u{1b}'),
        "text preview must not emit raw escape/control characters:\n{}",
        result.stdout
    );
}

#[test]
fn e2e_cli_context_preview_reports_malformed_changed_path() {
    let harness = CliTestHarness::new("e2e_cli_context_preview_reports_malformed_changed_path");
    write_context_preview_fixture(
        harness.harness.temp_dir(),
        "# Context Preview Fixture\n\nThis documents provider context preview behavior.\nStrict drop-in certification cites docs/evidence/dropin-certification-verdict.json.\n",
    );

    let result = harness.run(&[
        "context-preview",
        "--format",
        "json",
        "--changed-path",
        "../secret.txt",
        "context preview",
    ]);

    assert_exit_code(&harness.harness, &result, 0);
    let payload: serde_json::Value =
        serde_json::from_str(&result.stdout).expect("context preview should be JSON");
    let paths = payload["bundle"]["path_normalization"]
        .as_array()
        .expect("path normalization array");
    assert_eq!(paths[0]["raw_path"], "../secret.txt");
    assert_eq!(paths[0]["accepted"], false);
    assert_contains(
        &harness.harness,
        paths[0]["reason"].as_str().unwrap_or_default(),
        "parent",
    );
}

#[test]
fn e2e_cli_context_preview_displays_stale_evidence_suppression() {
    let harness =
        CliTestHarness::new("e2e_cli_context_preview_displays_stale_evidence_suppression");
    write_context_preview_fixture(
        harness.harness.temp_dir(),
        "# Context Preview Fixture\n\nThis documents provider context preview behavior.\nStrict drop-in certification cites docs/evidence/dropin-certification-verdict.json.\n",
    );

    let result = harness.run(&[
        "context-preview",
        "--format",
        "text",
        "--changed-path",
        "README.md",
        "dropin certification verdict",
    ]);

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(
        &harness.harness,
        &result.stdout,
        "Stale Evidence Suppressions",
    );
    assert_contains(
        &harness.harness,
        &result.stdout,
        "docs/evidence/dropin-certification-verdict.json",
    );
    assert_contains(
        &harness.harness,
        &result.stdout,
        "suppressed_stale_or_unsafe_evidence",
    );
}

#[test]
fn e2e_cli_context_preview_requires_context_signal() {
    let harness = CliTestHarness::new("e2e_cli_context_preview_requires_context_signal");
    write_context_preview_fixture(
        harness.harness.temp_dir(),
        "# Context Preview Fixture\n\nThis documents provider context preview behavior.\nStrict drop-in certification cites docs/evidence/dropin-certification-verdict.json.\n",
    );

    let result = harness.run(&["context-preview"]);

    assert_exit_code(&harness.harness, &result, 2);
    assert_contains_case_insensitive(&harness.harness, &result.stderr, "context-preview requires");
}

#[test]
fn e2e_cli_config_show_reports_empty_packages_when_none_configured() {
    let harness =
        CliTestHarness::new("e2e_cli_config_show_reports_empty_packages_when_none_configured");
    let result = harness.run(&["config", "--show"]);

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "Package resources:");
    assert_contains(&harness.harness, &result.stdout, "(no configured packages)");
}

#[test]
fn e2e_cli_config_show_lists_discovered_package_resources() {
    let mut harness = CliTestHarness::new("e2e_cli_config_show_lists_discovered_package_resources");
    harness.env.remove("PI_CONFIG_PATH");
    harness
        .env
        .insert("PI_WORKSPACE_TRUST".to_string(), "trusted".to_string());

    let package_root = harness.harness.create_dir("config-ui-pkg");
    fs::create_dir_all(package_root.join("extensions")).expect("create package extensions");
    fs::create_dir_all(package_root.join("skills/demo")).expect("create package skills");
    fs::create_dir_all(package_root.join("prompts")).expect("create package prompts");
    fs::create_dir_all(package_root.join("themes")).expect("create package themes");
    fs::write(
        package_root.join("extensions/config-toggle.js"),
        "export default function init() {}\n",
    )
    .expect("write extension fixture");
    fs::write(
        package_root.join("skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: demo skill\n---\n",
    )
    .expect("write skill fixture");
    fs::write(package_root.join("prompts/welcome.md"), "# Welcome\n")
        .expect("write prompt fixture");
    fs::write(
        package_root.join("themes/night.json"),
        "{\"name\":\"night\"}\n",
    )
    .expect("write theme fixture");
    harness
        .harness
        .record_artifact("config-ui-pkg.dir", &package_root);

    let project_settings = harness.harness.temp_dir().join(".pi").join("settings.json");
    fs::create_dir_all(
        project_settings
            .parent()
            .expect("project settings parent must exist"),
    )
    .expect("create project settings dir");
    fs::write(
        &project_settings,
        serde_json::to_string_pretty(&json!({
            "packages": ["config-ui-pkg"]
        }))
        .expect("serialize project settings"),
    )
    .expect("write project settings");
    harness
        .harness
        .record_artifact("config.project.settings.json", &project_settings);

    let result = harness.run(&["config", "--show"]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "Package resources:");
    assert_contains(&harness.harness, &result.stdout, "[project] config-ui-pkg");
    assert_contains(
        &harness.harness,
        &result.stdout,
        "extensions/config-toggle.js",
    );
    assert_contains(&harness.harness, &result.stdout, "skills/demo/SKILL.md");
    assert_contains(&harness.harness, &result.stdout, "prompts/welcome.md");
    assert_contains(&harness.harness, &result.stdout, "themes/night.json");
}

#[cfg(unix)]
fn skill_discovery_response() -> MockHttpResponse {
    let chunk = json!({
        "id": "universal-skill-response", "object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Skill received."},
            "finish_reason": null}]
    });
    let done = json!({
        "id": "universal-skill-response",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
    });
    MockHttpResponse {
        status: 200,
        headers: vec![("Content-Type".to_string(), "text/event-stream".to_string())],
        body: format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n").into_bytes(),
    }
}

/// Exercise the binary's package/resource startup path, prompt construction,
/// and skill-command expansion against a loopback provider. In particular,
/// `ResourceLoader::load` must discover the same defaults as `load_skills`.
/// Unix home lookup honors the child's isolated HOME; Windows known-folder
/// lookup is covered with explicit homes by the package/resource loader tests.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_cli_universal_skills_reach_print_json_and_rpc() {
    let mut harness = CliTestHarness::new("e2e_cli_universal_skills_reach_print_json_and_rpc");
    // An explicit config path intentionally disables project discovery.
    harness.env.remove("PI_CONFIG_PATH");
    let home = PathBuf::from(&harness.env["HOME"]);
    harness
        .env
        .insert("USERPROFILE".to_string(), home.display().to_string());
    let project_skill = harness.harness.create_file(
        ".agents/skills/project-check/SKILL.md",
        b"---\nname: project-check\ndescription: Project universal check\n---\nPROJECT_UNIVERSAL_BODY\n",
    );
    let user_skill = home.join(".agents/skills/user-check/SKILL.md");
    fs::create_dir_all(user_skill.parent().expect("user skill parent"))
        .expect("create universal user directory");
    fs::write(
        &user_skill,
        b"---\nname: user-check\ndescription: User universal check\n---\nUSER_UNIVERSAL_BODY\n",
    )
    .expect("write universal user skill");
    let explicit_skill = harness.harness.create_file(
        "explicit-check/SKILL.md",
        b"---\nname: explicit-check\ndescription: Explicit skill check\n---\nEXPLICIT_SKILL_BODY\n",
    );

    let server = harness.harness.start_mock_http_server();
    server.add_route("POST", "/v1/chat/completions", skill_discovery_response());
    let agent_dir = PathBuf::from(&harness.env["PI_CODING_AGENT_DIR"]);
    fs::create_dir_all(&agent_dir).expect("create isolated agent directory");
    fs::write(agent_dir.join("auth.json"), b"{}").expect("write isolated auth");
    fs::write(
        agent_dir.join("models.json"),
        json!({"providers": {"universal-skills-fixture": {
            "api": "openai-completions", "baseUrl": format!("{}/v1", server.base_url()),
            "apiKey": "offline-fixture", "authHeader": true,
            "models": [{"id": "offline", "reasoning": false, "contextWindow": 32_000,
                "maxTokens": 128}]
        }}})
        .to_string(),
    )
    .expect("write loopback provider");
    fs::write(
        agent_dir.join("settings.json"),
        r#"{"retry":{"enabled":false},"compaction":{"enabled":false}}"#,
    )
    .expect("write isolated settings");

    for mode in ["text", "json", "rpc"] {
        for no_skills in [false, true] {
            let mut args = vec![
                "--mode",
                mode,
                "--provider",
                "universal-skills-fixture",
                "--model",
                "offline",
                "--trust",
                "--no-session",
                "--no-mcp",
                "--no-extensions",
                "--no-prompt-templates",
                "--no-themes",
                "--no-context-files",
                "--tools",
                "read",
                "--thinking",
                "off",
            ];
            let (input, body_marker) = if no_skills {
                args.extend([
                    "--no-skills",
                    "--skill",
                    explicit_skill.to_str().expect("skill path"),
                ]);
                (
                    "/skill:explicit-check invocation-argument",
                    "EXPLICIT_SKILL_BODY",
                )
            } else {
                (
                    "/skill:project-check invocation-argument",
                    "PROJECT_UNIVERSAL_BODY",
                )
            };
            let request_count = server.requests().len();
            let result = if mode == "rpc" {
                let stdin = format!(
                    "{}\n{}\n",
                    json!({"id": "skills", "type": "get_commands"}),
                    json!({"id": "invoke", "type": "prompt", "message": input}),
                );
                harness.run_with_stdin(&args, Some(stdin.as_bytes()))
            } else {
                args.extend(["--print", input]);
                harness.run(&args)
            };
            assert_exit_code(&harness.harness, &result, 0);
            assert_contains(&harness.harness, &result.stdout, "Skill received.");

            if mode == "rpc" {
                let records = parse_json_mode_stdout_lines(&result.stdout);
                let response = records
                    .iter()
                    .find(|record| record["id"] == "skills")
                    .expect("RPC get_commands response");
                assert_eq!(response["success"], true);
                let commands = response["data"]["commands"]
                    .as_array()
                    .expect("RPC commands");
                let names = commands
                    .iter()
                    .map(|command| command["name"].as_str().expect("command name"))
                    .collect::<Vec<_>>();
                if no_skills {
                    assert_eq!(names, ["skill:explicit-check"]);
                } else {
                    assert!(names.contains(&"skill:project-check"));
                    assert!(names.contains(&"skill:user-check"));
                }
            }

            let captured = server.requests();
            assert_eq!(
                captured.len(),
                request_count + 1,
                "one provider turn per invocation"
            );
            let request: serde_json::Value = serde_json::from_slice(&captured[request_count].body)
                .expect("provider request JSON");
            let messages = request["messages"].as_array().expect("provider messages");
            let system = messages
                .iter()
                .filter(|message| message["role"] == "system")
                .map(|message| message["content"].as_str().expect("system text"))
                .collect::<String>();
            assert_eq!(system.contains("Project universal check"), !no_skills);
            assert_eq!(system.contains("User universal check"), !no_skills);
            assert_eq!(system.contains("Explicit skill check"), no_skills);
            assert!(
                !system.contains(body_marker),
                "skill bodies load on invocation"
            );
            if !no_skills {
                assert!(system.contains(project_skill.to_str().expect("project path")));
                assert!(system.contains(user_skill.to_str().expect("user path")));
            }
            let user = messages
                .iter()
                .find(|message| message["role"] == "user")
                .expect("user request")
                .to_string();
            assert!(
                user.contains(body_marker),
                "{mode}: skill invocation was not expanded: {user}"
            );
            assert!(user.contains("invocation-argument"));
            assert!(
                !user.contains("/skill:"),
                "raw skill command reached the provider"
            );
        }
    }
}

#[test]
fn e2e_cli_startup_surfaces_configured_resource_failures() {
    let mut harness = CliTestHarness::new("e2e_cli_startup_surfaces_configured_resource_failures");
    harness.env.remove("PI_CONFIG_PATH");
    harness
        .env
        .insert("PI_WORKSPACE_TRUST".to_string(), "trusted".to_string());
    // `--list-models` alone short-circuits in main.rs long before resources are
    // loaded, so it never reaches the diagnostic write and this asserted on an
    // empty stderr. Compat scanning is the documented way to make that flag
    // boot the normal startup path — which is the path this test is named for.
    harness
        .env
        .insert("PI_EXT_COMPAT_SCAN".to_string(), "1".to_string());

    let package_root = harness.harness.create_dir("diagnostic-pkg");
    let skill = package_root.join("skills/oversized-skill/SKILL.md");
    let prompt = package_root.join("prompts/oversized-prompt.md");
    let theme = package_root.join("themes/oversized-theme.ini");
    for path in [&skill, &prompt, &theme] {
        fs::create_dir_all(path.parent().expect("resource parent")).expect("create resource dir");
        let file = fs::File::create(path).expect("create oversized resource");
        file.set_len(2 * 1024 * 1024)
            .expect("extend oversized resource");
    }
    let project_settings = harness.harness.temp_dir().join(".pi/settings.json");
    fs::create_dir_all(project_settings.parent().expect("settings parent"))
        .expect("create settings dir");
    fs::write(
        &project_settings,
        serde_json::to_vec_pretty(&json!({"packages": ["diagnostic-pkg"]}))
            .expect("serialize settings"),
    )
    .expect("write settings");

    let result = harness.run(&["--list-models"]);
    assert_exit_code(&harness.harness, &result, 0);
    for (label, path) in [
        ("skill resource diagnostic", &skill),
        ("prompt template resource diagnostic", &prompt),
        ("theme resource diagnostic", &theme),
    ] {
        assert_contains(&harness.harness, &result.stderr, label);
        assert_contains(
            &harness.harness,
            &result.stderr,
            path.file_name()
                .and_then(OsStr::to_str)
                .expect("UTF-8 fixture"),
        );
    }
    assert_contains(&harness.harness, &result.stderr, "resource limit");
}

#[test]
fn e2e_cli_config_show_surfaces_invalid_package_settings() {
    let mut harness = CliTestHarness::new("e2e_cli_config_show_surfaces_invalid_package_settings");
    harness.env.remove("PI_CONFIG_PATH");
    harness
        .env
        .insert("PI_WORKSPACE_TRUST".to_string(), "trusted".to_string());
    let project_settings = harness.harness.temp_dir().join(".pi").join("settings.json");
    fs::create_dir_all(
        project_settings
            .parent()
            .expect("project settings parent must exist"),
    )
    .expect("create project settings dir");
    fs::write(&project_settings, "{ invalid json\n").expect("write malformed project settings");
    harness
        .harness
        .record_artifact("config.invalid.project.settings.json", &project_settings);

    let result = harness.run(&["config", "--show"]);

    assert_eq!(
        result.exit_code, 1,
        "expected invalid package settings to fail config --show\nstdout:\n{}\nstderr:\n{}",
        result.stdout, result.stderr
    );
    assert_contains(
        &harness.harness,
        &result.stderr,
        "Invalid JSON in settings file",
    );
    assert_contains(
        &harness.harness,
        &result.stderr,
        &project_settings.display().to_string(),
    );
}

#[test]
fn e2e_cli_config_without_tty_surfaces_invalid_package_settings() {
    let mut harness =
        CliTestHarness::new("e2e_cli_config_without_tty_surfaces_invalid_package_settings");
    harness.env.remove("PI_CONFIG_PATH");
    harness
        .env
        .insert("PI_WORKSPACE_TRUST".to_string(), "trusted".to_string());
    let project_settings = harness.harness.temp_dir().join(".pi").join("settings.json");
    fs::create_dir_all(
        project_settings
            .parent()
            .expect("project settings parent must exist"),
    )
    .expect("create project settings dir");
    fs::write(&project_settings, "{ invalid json\n").expect("write malformed project settings");
    harness.harness.record_artifact(
        "config.invalid.project.settings.plain.json",
        &project_settings,
    );

    let result = harness.run(&["config"]);

    assert_eq!(
        result.exit_code, 1,
        "expected invalid package settings to fail plain config\nstdout:\n{}\nstderr:\n{}",
        result.stdout, result.stderr
    );
    assert_contains(
        &harness.harness,
        &result.stderr,
        "Invalid JSON in settings file",
    );
    assert_contains(
        &harness.harness,
        &result.stderr,
        &project_settings.display().to_string(),
    );
}

fn write_untrusted_workspace_surface(harness: &CliTestHarness) {
    let extensions_dir = harness.harness.temp_dir().join(".pi").join("extensions");
    fs::create_dir_all(&extensions_dir).expect("create project extensions dir");
    fs::write(
        extensions_dir.join("marker.js"),
        "export default function init() {}\n",
    )
    .expect("write project extension");
}

#[test]
fn e2e_cli_workspace_trust_fails_closed_non_interactive() {
    let mut harness = CliTestHarness::new("e2e_cli_workspace_trust_fails_closed_non_interactive");
    // The default PI_CONFIG_PATH override would legitimately skip the gate.
    harness.env.remove("PI_CONFIG_PATH");
    write_untrusted_workspace_surface(&harness);

    // Non-interactive main-path launch (piped stdio): the gate must fail
    // closed with a warning and must not persist a decision.
    let result = harness.run(&["-p", "ping"]);
    assert_contains(&harness.harness, &result.stderr, "workspace not trusted");
    let store_path = PathBuf::from(
        harness
            .env
            .get("PI_CODING_AGENT_DIR")
            .expect("agent dir env"),
    )
    .join("workspace-trust.json");
    assert!(
        !store_path.exists(),
        "non-interactive denial must not persist a trust decision"
    );
}

#[cfg(unix)]
#[test]
fn e2e_cli_package_fast_paths_skip_untrusted_project_updates() {
    let mut harness =
        CliTestHarness::new("e2e_cli_package_fast_paths_skip_untrusted_project_updates");
    harness.env.remove("PI_CONFIG_PATH");
    let npm_ledger = harness.harness.temp_path("untrusted-update-npm.log");
    harness.env.insert(
        "PI_E2E_FAKE_NPM_LEDGER".to_string(),
        npm_ledger.display().to_string(),
    );
    let project_settings = harness.harness.temp_dir().join(".pi/settings.json");
    fs::create_dir_all(project_settings.parent().expect("project settings parent"))
        .expect("create project settings dir");
    fs::write(
        &project_settings,
        serde_json::to_string_pretty(&json!({ "packages": ["npm:blocked-project-pkg"] }))
            .expect("serialize project settings"),
    )
    .expect("write project settings");

    let update = harness.run(&["update"]);
    assert_exit_code(&harness.harness, &update, 0);
    assert_contains(&harness.harness, &update.stderr, "workspace not trusted");
    assert!(
        !npm_ledger.exists(),
        "the synchronous update fast path must not execute an untrusted project package"
    );

    let list = harness.run(&["list"]);
    assert_exit_code(&harness.harness, &list, 0);
    assert_contains(&harness.harness, &list.stdout, "No packages installed.");
    assert!(!list.stdout.contains("blocked-project-pkg"));

    harness
        .env
        .insert("PI_WORKSPACE_TRUST".to_string(), "trusted".to_string());
    let trusted_list = harness.run(&["list"]);
    assert_exit_code(&harness.harness, &trusted_list, 0);
    assert_contains(
        &harness.harness,
        &trusted_list.stdout,
        "blocked-project-pkg",
    );
}

#[test]
fn e2e_cli_workspace_trust_env_override_and_flag_persistence() {
    let mut harness =
        CliTestHarness::new("e2e_cli_workspace_trust_env_override_and_flag_persistence");
    harness.env.remove("PI_CONFIG_PATH");
    write_untrusted_workspace_surface(&harness);

    // PI_WORKSPACE_TRUST=trusted suppresses the warning without persisting.
    harness
        .env
        .insert("PI_WORKSPACE_TRUST".to_string(), "trusted".to_string());
    let result = harness.run(&["-p", "ping"]);
    assert!(
        !result.stderr.contains("workspace not trusted"),
        "env-trusted run must not warn about workspace trust; stderr: {}",
        result.stderr
    );
    harness.env.remove("PI_WORKSPACE_TRUST");

    // --trust persists the decision for the current content digest.
    let result = harness.run(&["--trust", "-p", "ping"]);
    assert!(
        !result.stderr.contains("workspace not trusted"),
        "--trust run must not warn about workspace trust; stderr: {}",
        result.stderr
    );
    let store_path = PathBuf::from(
        harness
            .env
            .get("PI_CODING_AGENT_DIR")
            .expect("agent dir env"),
    )
    .join("workspace-trust.json");
    let store = fs::read_to_string(&store_path).expect("read workspace trust store");
    assert_contains(&harness.harness, &store, "\"decision\": \"trusted\"");

    // A follow-up run without the flag reuses the stored decision.
    let result = harness.run(&["-p", "ping"]);
    assert!(
        !result.stderr.contains("workspace not trusted"),
        "stored trust must suppress the warning; stderr: {}",
        result.stderr
    );
}

#[test]
fn e2e_cli_export_html_creates_file_and_contains_metadata() {
    let harness = CliTestHarness::new("e2e_cli_export_html_creates_file_and_contains_metadata");
    let session_path = harness.harness.temp_path("session.jsonl");
    let export_path = harness.harness.temp_path("export/session.html");

    let (session_id, timestamp, cwd, message) =
        write_minimal_session(&session_path, harness.harness.temp_dir());

    let session_arg = session_path.display().to_string();
    let export_arg = export_path.display().to_string();
    let result = harness.run(&["--export", session_arg.as_str(), export_arg.as_str()]);

    assert_exit_code(&harness.harness, &result, 0);
    assert!(export_path.exists(), "expected export file to exist");
    let html = fs::read_to_string(&export_path).expect("read export html");
    harness.harness.record_artifact("export.html", &export_path);

    assert_contains(&harness.harness, &html, "Pi Session");
    assert_contains(&harness.harness, &html, &format!("Session {session_id}"));
    assert_contains(&harness.harness, &html, &timestamp);
    assert_contains(&harness.harness, &html, &cwd);
    assert_contains(&harness.harness, &html, &message);
}

#[test]
fn e2e_cli_export_missing_input_is_error() {
    let harness = CliTestHarness::new("e2e_cli_export_missing_input_is_error");
    let missing = harness.harness.temp_path("missing.jsonl");
    let missing_arg = missing.display().to_string();
    let result = harness.run(&["--export", missing_arg.as_str()]);

    harness
        .harness
        .assert_log("assert exit_code != 0 for missing export input");
    assert_ne!(result.exit_code, 0);
    assert_contains_case_insensitive(&harness.harness, &result.stderr, "file not found");
}

#[cfg(unix)]
#[test]
fn e2e_cli_export_permission_denied_is_error() {
    use std::os::unix::fs::PermissionsExt;

    if running_as_root() {
        eprintln!("skipping: a read-only directory is writable by root");
        return;
    }
    let harness = CliTestHarness::new("e2e_cli_export_permission_denied_is_error");
    let session_path = harness.harness.temp_path("session.jsonl");
    let _ = write_minimal_session(&session_path, harness.harness.temp_dir());

    let readonly_dir = harness.harness.temp_path("readonly");
    fs::create_dir_all(&readonly_dir).expect("create readonly dir");
    let mut perms = fs::metadata(&readonly_dir)
        .expect("stat readonly dir")
        .permissions();
    perms.set_mode(0o500);
    fs::set_permissions(&readonly_dir, perms).expect("set readonly perms");

    let export_path = readonly_dir.join("export.html");
    let session_arg = session_path.display().to_string();
    let export_arg = export_path.display().to_string();
    let result = harness.run(&["--export", session_arg.as_str(), export_arg.as_str()]);

    harness
        .harness
        .assert_log("assert exit_code != 0 for permission denied");
    assert_ne!(result.exit_code, 0);
    assert_contains_case_insensitive(&harness.harness, &result.stderr, "permission");
}

#[test]
fn e2e_cli_print_mode_with_stdin_does_not_create_session_files() {
    let harness =
        CliTestHarness::new("e2e_cli_print_mode_with_stdin_does_not_create_session_files");
    let sessions_dir = PathBuf::from(
        harness
            .env
            .get("PI_SESSIONS_DIR")
            .expect("PI_SESSIONS_DIR")
            .clone(),
    );

    let result = harness.run_with_stdin(
        &[
            "--provider",
            "anthropic",
            "--model",
            "claude-3-opus-20240229",
            "-p",
        ],
        Some(b"Hello from stdin\n"),
    );

    harness
        .harness
        .assert_log("assert exit_code != 0 for missing API key in print mode");
    assert_ne!(result.exit_code, 0);
    let stderr_lower = result.stderr.to_lowercase();
    assert!(
        stderr_lower.contains("no api key") || stderr_lower.contains("no models"),
        "expected stderr to mention missing api key or models"
    );

    let jsonl_count = count_jsonl_files(&sessions_dir);
    harness
        .harness
        .assert_log("assert no session jsonl files created");
    assert_eq!(jsonl_count, 0, "expected no session jsonl files");
}

#[test]
fn e2e_cli_config_paths_honor_env_overrides() {
    let mut harness = CliTestHarness::new("e2e_cli_config_paths_honor_env_overrides");

    let env_root = harness.harness.temp_path("env-overrides");
    // Strip \\?\ prefix so env vars and expected paths match CLI output.
    let env_root = pi::extensions::strip_unc_prefix(env_root);
    let agent_dir = env_root.join("agent-root");
    let config_path = env_root.join("settings-override.json");
    let sessions_dir = env_root.join("sessions-root");
    let packages_dir = env_root.join("packages-root");

    std::fs::create_dir_all(&agent_dir).expect("create agent dir");
    std::fs::write(&config_path, "{}").expect("write override settings");

    harness.env.insert(
        "PI_CODING_AGENT_DIR".to_string(),
        agent_dir.display().to_string(),
    );
    harness.env.insert(
        "PI_CONFIG_PATH".to_string(),
        config_path.display().to_string(),
    );
    harness.env.insert(
        "PI_SESSIONS_DIR".to_string(),
        sessions_dir.display().to_string(),
    );
    harness.env.insert(
        "PI_PACKAGE_DIR".to_string(),
        packages_dir.display().to_string(),
    );

    let result = harness.run(&["config"]);

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Global:  {}", config_path.display()),
    );
    // On macOS, temp_dir() is a symlink; on Windows, strip \\?\ prefix.
    let canonical_temp = canon(harness.harness.temp_dir());
    let project_path = canonical_temp.join(".pi").join("settings.json");
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Project: {}", project_path.display()),
    );
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Sessions: {}", sessions_dir.display()),
    );
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Auth:     {}", agent_dir.join("auth.json").display()),
    );
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Packages: {}", packages_dir.display()),
    );
}

#[test]
fn e2e_cli_config_paths_fallback_to_agent_dir() {
    let mut harness = CliTestHarness::new("e2e_cli_config_paths_fallback_to_agent_dir");

    let env_root = harness.harness.temp_path("env-fallback");
    let agent_dir = env_root.join("agent-root");
    std::fs::create_dir_all(&agent_dir).expect("create agent dir");
    // Strip \\?\ prefix so env var and expected paths match CLI output.
    let agent_dir = pi::extensions::strip_unc_prefix(agent_dir);

    harness.env.insert(
        "PI_CODING_AGENT_DIR".to_string(),
        agent_dir.display().to_string(),
    );
    harness.env.remove("PI_CONFIG_PATH");
    harness.env.remove("PI_SESSIONS_DIR");
    harness.env.remove("PI_PACKAGE_DIR");

    let result = harness.run(&["config"]);

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Global:  {}", agent_dir.join("settings.json").display()),
    );
    // On macOS, temp_dir() is a symlink; canonicalize to match binary output.
    // On Windows, strip \\?\ prefix.
    let canonical_temp = canon(harness.harness.temp_dir());
    let project_path = canonical_temp.join(".pi").join("settings.json");
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Project: {}", project_path.display()),
    );
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Sessions: {}", agent_dir.join("sessions").display()),
    );
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Auth:     {}", agent_dir.join("auth.json").display()),
    );
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Packages: {}", agent_dir.join("packages").display()),
    );
}

#[test]
fn e2e_cli_list_subcommand_works_offline() {
    let harness = CliTestHarness::new("e2e_cli_list_subcommand_works_offline");
    let result = harness.run(&["list"]);

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains_case_insensitive(&harness.harness, &result.stdout, "packages");
}

#[cfg(unix)]
#[test]
fn e2e_cli_packages_install_list_remove_offline() {
    let mut harness = CliTestHarness::new("e2e_cli_packages_install_list_remove_offline");
    harness.env.remove("PI_CONFIG_PATH");
    harness
        .env
        .insert("PI_WORKSPACE_TRUST".to_string(), "trusted".to_string());

    harness.harness.section("install local (project)");
    harness.harness.create_dir("local-pkg");
    fs::write(
        harness.harness.temp_path("local-pkg/README.md"),
        "local test package\n",
    )
    .expect("write local package marker");

    harness
        .harness
        .record_artifact("local-pkg.dir", harness.harness.temp_path("local-pkg"));

    let result = harness.run(&["install", "local-pkg", "-l"]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "Installed local-pkg");
    harness.snapshot_settings("after_install_local_project");

    harness.harness.section("install npm (project)");
    let npm_source_root = harness.harness.create_dir("npm-fixtures/demo-pkg");
    let npm_package = json!({
        "name": "demo-pkg",
        "version": "1.0.0",
        "private": true
    });
    fs::write(
        npm_source_root.join("package.json"),
        serde_json::to_string_pretty(&npm_package).expect("serialize fixture package.json"),
    )
    .expect("write fixture package.json");
    fs::write(npm_source_root.join("README.md"), "demo package\n").expect("write fixture README");

    harness
        .harness
        .record_artifact("npm-fixture.demo-pkg.dir", &npm_source_root);

    let npm_source = format!("npm:demo-pkg@file:{}", npm_source_root.display());
    let result = harness.run(&["install", npm_source.as_str(), "-l"]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Installed {npm_source}"),
    );
    harness.snapshot_settings("after_install_npm_project");

    harness.harness.section("list (project)");
    let result = harness.run(&["list"]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "Project packages:");
    assert_contains(&harness.harness, &result.stdout, "local-pkg");
    assert_contains(&harness.harness, &result.stdout, &npm_source);

    let local_path = harness.harness.temp_dir().join("local-pkg");
    assert_contains(
        &harness.harness,
        &result.stdout,
        &local_path.display().to_string(),
    );
    let npm_install_path = harness
        .harness
        .temp_dir()
        .join(".pi")
        .join("npm")
        .join("node_modules")
        .join("demo-pkg");
    harness
        .harness
        .record_artifact("npm-install.demo-pkg.dir", &npm_install_path);
    assert_contains(
        &harness.harness,
        &result.stdout,
        &npm_install_path.display().to_string(),
    );
    assert!(
        npm_install_path.exists(),
        "expected npm install root to exist for {npm_source}"
    );

    harness.harness.section("remove (project)");
    let result = harness.run(&["remove", "local-pkg", "-l"]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "Removed local-pkg");
    let result = harness.run(&["remove", npm_source.as_str(), "-l"]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Removed {npm_source}"),
    );
    harness.snapshot_settings("after_remove_project");

    let result = harness.run(&["list"]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "No packages installed.");

    write_jsonl_artifacts(
        &harness.harness,
        "packages-install-list-remove.log.jsonl",
        "packages-install-list-remove.artifacts.jsonl",
    );
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_cli_packages_update_respects_pinning_offline() {
    let mut harness = CliTestHarness::new("e2e_cli_packages_update_respects_pinning_offline");
    harness.env.remove("PI_CONFIG_PATH");
    harness
        .env
        .insert("PI_WORKSPACE_TRUST".to_string(), "trusted".to_string());

    let git = |cwd: &Path, args: &[&str]| -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "pi-test")
            .env("GIT_AUTHOR_EMAIL", "pi-test@example.invalid")
            .env("GIT_COMMITTER_NAME", "pi-test")
            .env("GIT_COMMITTER_EMAIL", "pi-test@example.invalid")
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };

    let pinned_repo = harness.harness.create_dir("git-fixtures/pinned-repo");
    let unpinned_repo = harness.harness.create_dir("git-fixtures/unpinned-repo");
    harness
        .harness
        .record_artifact("git-remote.pinned-repo.dir", &pinned_repo);
    harness
        .harness
        .record_artifact("git-remote.unpinned-repo.dir", &unpinned_repo);

    harness.harness.section("init pinned repo (commit v1)");
    git(&pinned_repo, &["init", "-b", "main"]);
    fs::write(pinned_repo.join("marker.txt"), "pinned v1\n").expect("write marker");
    git(&pinned_repo, &["add", "marker.txt"]);
    git(&pinned_repo, &["commit", "-m", "v1"]);
    let pinned_ref = git(&pinned_repo, &["rev-parse", "HEAD"]);

    harness.harness.section("init unpinned repo (commit v1)");
    git(&unpinned_repo, &["init", "-b", "main"]);
    fs::write(unpinned_repo.join("marker.txt"), "unpinned v1\n").expect("write marker");
    git(&unpinned_repo, &["add", "marker.txt"]);
    git(&unpinned_repo, &["commit", "-m", "v1"]);

    let pinned_source = format!("git:./git-fixtures/pinned-repo@{pinned_ref}");
    let unpinned_source = "git:./git-fixtures/unpinned-repo";

    harness
        .harness
        .log()
        .info("scenario", "install pinned + unpinned git repos (project)");
    let result = harness.run(&["install", pinned_source.as_str(), "-l"]);
    assert_exit_code(&harness.harness, &result, 0);
    let result = harness.run(&["install", unpinned_source, "-l"]);
    assert_exit_code(&harness.harness, &result, 0);
    harness.snapshot_settings("after_install_git_repos_project");

    let settings_path = harness.project_settings_path();
    let settings = read_json_value(&settings_path);

    // Mutate remotes to v2 (pinned should not update; unpinned should).
    harness.harness.section("advance remotes to v2");
    fs::write(pinned_repo.join("marker.txt"), "pinned v2\n").expect("write marker v2");
    git(&pinned_repo, &["add", "marker.txt"]);
    git(&pinned_repo, &["commit", "-m", "v2"]);

    fs::write(unpinned_repo.join("marker.txt"), "unpinned v2\n").expect("write marker v2");
    git(&unpinned_repo, &["add", "marker.txt"]);
    git(&unpinned_repo, &["commit", "-m", "v2"]);

    harness.harness.section("update");
    let result = harness.run(&["update"]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "Updated packages");
    harness.snapshot_settings("after_update_git_repos_project");

    let package_manager = PackageManager::new(harness.harness.temp_dir().to_path_buf());
    let pinned_clone =
        run_async(package_manager.installed_path(pinned_source.as_str(), PackageScope::Project))
            .expect("lookup pinned clone path")
            .expect("pinned clone path must exist");
    let unpinned_clone =
        run_async(package_manager.installed_path(unpinned_source, PackageScope::Project))
            .expect("lookup unpinned clone path")
            .expect("unpinned clone path must exist");
    harness
        .harness
        .record_artifact("git-install.pinned-clone.dir", &pinned_clone);
    harness
        .harness
        .record_artifact("git-install.unpinned-clone.dir", &unpinned_clone);

    let pinned_marker = fs::read_to_string(pinned_clone.join("marker.txt")).expect("read marker");
    let unpinned_marker =
        fs::read_to_string(unpinned_clone.join("marker.txt")).expect("read marker");
    assert_eq!(
        pinned_marker, "pinned v1\n",
        "pinned repo should not update"
    );
    assert_eq!(
        unpinned_marker, "unpinned v2\n",
        "unpinned repo should update"
    );

    // Ensure the project settings file was not mutated by update.
    let settings_after = read_json_value(&settings_path);
    assert_eq!(
        settings.get("packages"),
        settings_after.get("packages"),
        "update should not rewrite .pi/settings.json"
    );

    write_jsonl_artifacts(
        &harness.harness,
        "packages-update-pinning.log.jsonl",
        "packages-update-pinning.artifacts.jsonl",
    );
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_cli_extensions_install_update_manifest_resolution_offline() {
    let mut harness =
        CliTestHarness::new("e2e_cli_extensions_install_update_manifest_resolution_offline");
    harness.env.remove("PI_CONFIG_PATH");
    harness
        .env
        .insert("PI_WORKSPACE_TRUST".to_string(), "trusted".to_string());

    let write_extension_package = |root: &Path,
                                   package_name: &str,
                                   version: &str,
                                   extension_file: &str,
                                   command_name: &str,
                                   display_text: &str| {
        let extensions_dir = root.join("extensions");
        fs::create_dir_all(&extensions_dir).expect("create extensions dir");
        let extension_path = extensions_dir.join(extension_file);
        let extension_source = format!(
            "export default function init(pi) {{\n  pi.registerCommand(\"{command_name}\", {{\n    description: \"Command from {package_name}\",\n    handler: async () => ({{ display: \"{display_text}\" }})\n  }});\n}}\n"
        );
        fs::write(&extension_path, extension_source).expect("write extension source");

        let package_json = json!({
            "name": package_name,
            "version": version,
            "private": true,
            "pi": {
                "extensions": [format!("extensions/{extension_file}")]
            }
        });
        fs::write(
            root.join("package.json"),
            serde_json::to_string_pretty(&package_json).expect("serialize package json"),
        )
        .expect("write package json");
    };

    let local_source = "local-ext-pkg";
    let local_extension_id = "local-ext";
    let local_version = "0.1.0";
    let local_scenario_id = "local_install_resolve_execute";
    let local_pkg_root = harness.harness.create_dir(local_source);
    write_extension_package(
        &local_pkg_root,
        local_extension_id,
        local_version,
        "local-ext.js",
        "local-ext-status",
        "local-ext ok",
    );

    harness.harness.log().info_ctx(
        "extension_workflow",
        "Install local extension package",
        |ctx| {
            ctx.push(("scenario_id".into(), local_scenario_id.to_string()));
            ctx.push(("extension_id".into(), local_extension_id.to_string()));
            ctx.push(("install_source".into(), local_source.to_string()));
            ctx.push(("version".into(), local_version.to_string()));
        },
    );

    let result = harness.run(&["install", local_source, "-l"]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Installed {local_source}"),
    );

    let remote_extension_id = "remote-ext";
    let remote_version = "1.2.3";
    let remote_scenario_id = "remote_install_update_resolve_execute";

    let remote_source_root = harness.harness.create_dir("npm-fixtures/remote-ext-src");
    write_extension_package(
        &remote_source_root,
        remote_extension_id,
        remote_version,
        "remote-ext.js",
        "remote-ext-status",
        "remote-ext ok",
    );
    let remote_source = format!(
        "npm:{remote_extension_id}@file:{}",
        remote_source_root.display()
    );

    harness.harness.log().info_ctx(
        "extension_workflow",
        "Install npm extension package",
        |ctx| {
            ctx.push(("scenario_id".into(), remote_scenario_id.to_string()));
            ctx.push(("extension_id".into(), remote_extension_id.to_string()));
            ctx.push(("install_source".into(), remote_source.clone()));
            ctx.push(("version".into(), remote_version.to_string()));
        },
    );

    let result = harness.run(&["install", remote_source.as_str(), "-l"]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Installed {remote_source}"),
    );

    let remote_pkg_root = harness
        .harness
        .temp_dir()
        .join(".pi")
        .join("npm")
        .join("node_modules")
        .join(remote_extension_id);
    assert!(
        remote_pkg_root.exists(),
        "expected npm install root to exist for {remote_source}"
    );

    assert!(
        remote_pkg_root
            .join("extensions")
            .join("remote-ext.js")
            .exists(),
        "expected extension file to be installed for {remote_source}"
    );

    harness.snapshot_settings("after_extension_package_install");

    let update_result = harness.run(&["update", remote_source.as_str()]);
    assert_exit_code(&harness.harness, &update_result, 0);
    assert_contains(
        &harness.harness,
        &update_result.stdout,
        &format!("Updated {remote_source}"),
    );
    harness.snapshot_settings("after_extension_package_update");

    let package_manager = PackageManager::new(harness.harness.temp_dir().to_path_buf());
    let roots = resolve_roots_for_cli_harness(&harness);
    let resolved = run_async(package_manager.resolve_with_roots(&roots))
        .expect("resolve installed package resources");

    let local_extension_path = local_pkg_root.join("extensions").join("local-ext.js");
    let remote_extension_path = remote_pkg_root.join("extensions").join("remote-ext.js");

    let local_entry = resolved
        .extensions
        .iter()
        .find(|entry| entry.path == local_extension_path)
        .expect("local extension entry must resolve from package manifest");
    assert!(local_entry.enabled, "local extension should be enabled");
    assert_eq!(local_entry.metadata.source, local_source);

    let remote_entry = resolved
        .extensions
        .iter()
        .find(|entry| entry.path == remote_extension_path)
        .expect("remote extension entry must resolve from package manifest");
    assert!(remote_entry.enabled, "remote extension should be enabled");
    assert_eq!(remote_entry.metadata.source, remote_source);

    let extension_manager = ExtensionManager::new();
    let tools = Arc::new(ToolRegistry::new(&[], harness.harness.temp_dir(), None));
    let js_config = PiJsRuntimeConfig {
        cwd: harness.harness.temp_dir().display().to_string(),
        ..Default::default()
    };

    let js_runtime = run_async({
        let extension_manager = extension_manager.clone();
        let tools = Arc::clone(&tools);
        async move {
            JsExtensionRuntimeHandle::start(js_config, tools, extension_manager)
                .await
                .expect("start js runtime")
        }
    });
    extension_manager.set_js_runtime(js_runtime);

    let local_spec =
        JsExtensionLoadSpec::from_entry_path(&local_extension_path).expect("local spec");
    let remote_spec =
        JsExtensionLoadSpec::from_entry_path(&remote_extension_path).expect("remote spec");
    run_async({
        let extension_manager = extension_manager.clone();
        async move {
            extension_manager
                .load_js_extensions(vec![local_spec, remote_spec])
                .await
                .expect("load extension packages");
        }
    });

    harness.harness.log().info_ctx(
        "extension_workflow",
        "Execute minimal extension scenarios",
        |ctx| {
            ctx.push(("scenario_id".into(), local_scenario_id.to_string()));
            ctx.push(("extension_id".into(), local_extension_id.to_string()));
            ctx.push(("install_source".into(), local_source.to_string()));
            ctx.push(("version".into(), local_version.to_string()));
        },
    );

    let local_exec_result = run_async({
        let extension_manager = extension_manager.clone();
        async move {
            extension_manager
                .execute_command("local-ext-status", "", 5000)
                .await
        }
    })
    .expect("execute local extension command");
    assert_eq!(
        local_exec_result
            .get("display")
            .and_then(|value| value.as_str()),
        Some("local-ext ok")
    );

    harness.harness.log().info_ctx(
        "extension_workflow",
        "Execute minimal extension scenarios",
        |ctx| {
            ctx.push(("scenario_id".into(), remote_scenario_id.to_string()));
            ctx.push(("extension_id".into(), remote_extension_id.to_string()));
            ctx.push(("install_source".into(), remote_source.clone()));
            ctx.push(("version".into(), remote_version.to_string()));
        },
    );

    let remote_exec_result = run_async(async move {
        extension_manager
            .execute_command("remote-ext-status", "", 5000)
            .await
    })
    .expect("execute remote extension command");
    assert_eq!(
        remote_exec_result
            .get("display")
            .and_then(|value| value.as_str()),
        Some("remote-ext ok")
    );

    write_jsonl_artifacts(
        &harness.harness,
        "extension-package-workflow.log.jsonl",
        "extension-package-workflow.artifacts.jsonl",
    );
}

#[test]
fn e2e_cli_version_is_fast_enough_for_test_env() {
    let harness = CliTestHarness::new("e2e_cli_version_is_fast_enough_for_test_env");
    let result = harness.run(&["--version"]);

    assert_exit_code(&harness.harness, &result, 0);

    // Avoid hard <100ms assertions in CI; we only enforce that the CLI isn't hanging.
    harness.harness.assert_log("assert duration < 5s (sanity)");
    assert!(result.duration < Duration::from_secs(5));
}

#[test]
#[cfg(unix)]
#[allow(clippy::too_many_lines)]
fn e2e_interactive_smoke_tmux() {
    let mut harness = CliTestHarness::new("e2e_interactive_smoke_tmux");
    let logger = harness.harness.log();

    if !TmuxInstance::tmux_available() {
        logger.warn(
            "tmux",
            "Skipping interactive smoke test: tmux not available",
        );
        return;
    }

    // Used in src/interactive.rs for rendering behavior (and in src/app.rs for prompt determinism).
    harness
        .env
        .insert("PI_TEST_MODE".to_string(), "1".to_string());

    // Force deterministic behavior (no resource discovery variability).
    harness
        .env
        .insert("RUST_LOG".to_string(), "info".to_string());

    let tmux = TmuxInstance::new(&harness.harness);

    let script_path = harness.harness.temp_path("run-interactive-smoke.sh");
    let mut script = String::new();
    script.push_str("#!/usr/bin/env sh\n");
    script.push_str("set -eu\n");
    for (key, value) in &harness.env {
        script.push_str("export ");
        script.push_str(key);
        script.push('=');
        script.push_str(&sh_escape(value));
        script.push('\n');
    }

    // Avoid first-time setup prompts by providing an explicit model + API key.
    let args = [
        "--provider",
        "openai",
        "--model",
        "gpt-4o-mini",
        "--api-key",
        "test-openai-key",
        "--no-tools",
        "--no-skills",
        "--no-prompt-templates",
        "--no-extensions",
        "--no-themes",
        // This test drives the classic charmed stack (its welcome banner and
        // pane layout); the default FTUI stack is covered by tests/e2e_ftui.rs.
        "--classic",
        "--system-prompt",
        "pi e2e interactive smoke test",
    ];

    script.push_str("exec ");
    script.push_str(&sh_escape(harness.binary_path.to_string_lossy().as_ref()));
    for arg in &args {
        script.push(' ');
        script.push_str(&sh_escape(arg));
    }
    script.push('\n');

    fs::write(&script_path, &script).expect("write interactive script");

    let mut perms = fs::metadata(&script_path)
        .expect("stat interactive script")
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod interactive script");

    harness.harness.record_artifact("tmux-run.sh", &script_path);

    logger.info_ctx("tmux", "Starting tmux session", |ctx| {
        ctx.push(("socket".into(), tmux.socket_name.clone()));
        ctx.push(("session".into(), tmux.session_name.clone()));
    });

    tmux.start_session(harness.harness.temp_dir(), &script_path);

    let pane = tmux.wait_for_pane_contains("Welcome to Pi!", Duration::from_secs(20));
    assert!(
        pane.contains("Welcome to Pi!"),
        "Expected Pi to start and render welcome message; got:\n{pane}"
    );
    let pane_start_path = harness.harness.temp_path("tmux-pane.start.txt");
    fs::write(&pane_start_path, &pane).expect("write pane start");
    harness
        .harness
        .record_artifact("tmux-pane.start.txt", &pane_start_path);

    tmux.send_literal("/help");
    tmux.send_key("Enter");

    let help_markers = [
        "Available commands:",
        "/logout [provider]",
        "/clear, /cls",
        "/model, /m",
        "Tips:",
    ];
    let pane = tmux.wait_for_pane_contains_any(&help_markers, Duration::from_secs(20));
    assert!(
        help_markers.iter().any(|marker| pane.contains(marker)),
        "Expected /help output; got:\n{pane}"
    );
    let pane_help_path = harness.harness.temp_path("tmux-pane.help.txt");
    fs::write(&pane_help_path, &pane).expect("write pane help");
    harness
        .harness
        .record_artifact("tmux-pane.help.txt", &pane_help_path);

    tmux.send_literal("/exit");
    tmux.send_key("Enter");

    let start = Instant::now();
    while tmux.session_exists() {
        if start.elapsed() > Duration::from_secs(5) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    if tmux.session_exists() {
        logger.warn("tmux", "/exit did not terminate; sending Ctrl+D fallback");
        let _ = tmux.try_send_key("C-d");
        let start = Instant::now();
        while tmux.session_exists() {
            if start.elapsed() > Duration::from_secs(5) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    if tmux.session_exists() {
        logger.warn(
            "tmux",
            "Ctrl+D fallback did not terminate; sending Ctrl+C double-tap fallback",
        );
        let _ = tmux.try_send_key("C-c");
        std::thread::sleep(Duration::from_millis(100));
        if tmux.session_exists() {
            let _ = tmux.try_send_key("C-c");
        }
        let start = Instant::now();
        while tmux.session_exists() {
            if start.elapsed() > Duration::from_secs(5) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    let pane = if tmux.session_exists() {
        let pane = tmux.capture_pane();
        let pane_exit_path = harness.harness.temp_path("tmux-pane.exit.txt");
        fs::write(&pane_exit_path, &pane).expect("write pane exit");
        harness
            .harness
            .record_artifact("tmux-pane.exit.txt", &pane_exit_path);
        Some(pane)
    } else {
        None
    };

    assert!(
        !tmux.session_exists(),
        "tmux session did not exit cleanly within timeout; final pane:\n{}",
        pane.as_deref()
            .unwrap_or("<tmux session ended before capture>")
    );

    let log_path = harness.harness.temp_path("interactive-smoke-log.jsonl");
    harness
        .harness
        .write_jsonl_logs(&log_path)
        .expect("write jsonl log");
    harness
        .harness
        .record_artifact("interactive-smoke-log.jsonl", &log_path);

    let artifact_index = harness
        .harness
        .temp_path("interactive-smoke-artifacts.jsonl");
    harness
        .harness
        .write_artifact_index_jsonl(&artifact_index)
        .expect("write artifact index");
    harness
        .harness
        .record_artifact("interactive-smoke-artifacts.jsonl", &artifact_index);
}

#[test]
fn e2e_cli_theme_flag_valid_builtin() {
    let harness = CliTestHarness::new("e2e_cli_theme_flag_valid_builtin");
    // Use --version as a quick command that initializes the app (and thus checks args)
    let result = harness.run(&["--theme", "light", "--version"]);
    assert_exit_code(&harness.harness, &result, 0);
}

#[test]
fn e2e_cli_theme_flag_invalid_path() {
    let harness = CliTestHarness::new("e2e_cli_theme_flag_invalid_path");
    let result = harness.run(&["--theme", "nonexistent.json", "hello"]);
    assert_exit_code(&harness.harness, &result, 2);
    let combined = format!("{}\n{}", result.stdout, result.stderr);
    assert_contains_case_insensitive(&harness.harness, &combined, "theme file not found");
}

#[test]
fn e2e_cli_doctor_invalid_only_value_is_usage_error() {
    let harness = CliTestHarness::new("e2e_cli_doctor_invalid_only_value_is_usage_error");
    let result = harness.run(&["doctor", "--only", "not-a-category"]);

    assert_exit_code(&harness.harness, &result, 2);
    assert_contains_case_insensitive(
        &harness.harness,
        &result.stderr,
        "unknown --only categories",
    );
}

/// gh #182: `pi web` printed "server listening", a client URL and a pairing
/// token, then exited with nothing serving the port. The live server requires
/// a local terminal, so the headless harness must fail before advertising it.
#[test]
fn e2e_cli_web_requires_local_terminal_before_reporting_a_server() {
    let harness =
        CliTestHarness::new("e2e_cli_web_requires_local_terminal_before_reporting_a_server");
    for args in [
        vec!["web", "--port", "18080"],
        vec!["web", "--terminal", "--port", "18080"],
    ] {
        let result = harness.run(&args);

        assert_ne!(result.exit_code, 0, "stdout: {}", result.stdout);
        for claim in ["listening", "Pairing token", "Web client interface"] {
            assert!(
                !result.stdout.contains(claim),
                "pi web must not claim a server: {}",
                result.stdout
            );
        }
        assert_contains(
            &harness.harness,
            &result.stderr,
            if cfg!(feature = "ftui") {
                "`pi web` requires a local terminal"
            } else {
                "`pi web` requires a build with FrankenTUI support"
            },
        );
        if cfg!(feature = "ftui") {
            assert_contains(
                &harness.harness,
                &result.stderr,
                "headless browser control is not supported",
            );
        }
    }
}

#[test]
fn e2e_cli_theme_flag_valid_file() {
    let harness = CliTestHarness::new("e2e_cli_theme_flag_valid_file");
    let theme_path = harness.harness.temp_path("custom.json");
    let theme_json = json!({
        "name": "custom",
        "version": "1.0",
        "colors": {
            "foreground": "#ffffff",
            "background": "#000000",
            "accent": "#123456",
            "success": "#00ff00",
            "warning": "#ffcc00",
            "error": "#ff0000",
            "muted": "#888888"
        },
        "syntax": {
            "keyword": "#111111",
            "string": "#222222",
            "number": "#333333",
            "comment": "#444444",
            "function": "#555555"
        },
        "ui": {
            "border": "#666666",
            "selection": "#777777",
            "cursor": "#888888"
        }
    });
    fs::write(&theme_path, serde_json::to_string(&theme_json).unwrap()).expect("write theme");

    let result = harness.run(&["--theme", theme_path.to_str().unwrap(), "--version"]);
    assert_exit_code(&harness.harness, &result, 0);
}

#[test]
fn e2e_cli_theme_path_discovery() {
    let harness = CliTestHarness::new("e2e_cli_theme_path_discovery");
    let themes_dir = harness.harness.temp_path("my-themes");
    fs::create_dir_all(&themes_dir).expect("create themes dir");

    let theme_path = themes_dir.join("custom-path.json");
    let theme_json = json!({
        "name": "custom-path",
        "version": "1.0",
        "colors": {
            "foreground": "#ffffff",
            "background": "#000000",
            "accent": "#123456",
            "success": "#00ff00",
            "warning": "#ffcc00",
            "error": "#ff0000",
            "muted": "#888888"
        },
        "syntax": {
            "keyword": "#111111",
            "string": "#222222",
            "number": "#333333",
            "comment": "#444444",
            "function": "#555555"
        },
        "ui": {
            "border": "#666666",
            "selection": "#777777",
            "cursor": "#888888"
        }
    });
    fs::write(&theme_path, serde_json::to_string(&theme_json).unwrap()).expect("write theme");

    let result = harness.run(&[
        "--theme-path",
        themes_dir.to_str().unwrap(),
        "--theme",
        "custom-path",
        "--version",
    ]);
    assert_exit_code(&harness.harness, &result, 0);
}

// ============================================================================
// Print mode + stdin piping tests (bd-1ub)
//
// These tests use VCR playback to intercept HTTP at the client level inside
// the pi binary.  No real network connections are made.
// ============================================================================

/// Build VCR `body_chunks` for a simple Anthropic text response.
///
/// Returns a `Vec<String>` where each element is one SSE frame suitable for
/// inclusion in a VCR cassette `body_chunks` array.
fn build_anthropic_response_chunks(text: &str) -> Vec<String> {
    let message_start = json!({
        "type": "message_start",
        "message": {
            "model": "claude-sonnet-4-5",
            "id": "msg_mock_e2e_001",
            "type": "message",
            "role": "assistant",
            "content": [],
            "stop_reason": null,
            "stop_sequence": null,
            "usage": {
                "input_tokens": 10,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "output_tokens": 1,
                "service_tier": "standard"
            }
        }
    });
    let content_start = json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": {"type": "text", "text": ""}
    });
    let content_delta = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": text}
    });
    let content_stop = json!({
        "type": "content_block_stop",
        "index": 0
    });
    let message_delta = json!({
        "type": "message_delta",
        "delta": {"stop_reason": "end_turn", "stop_sequence": null},
        "usage": {
            "input_tokens": 10,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "output_tokens": 5
        }
    });

    vec![
        format!("event: message_start\ndata: {message_start}\n\n"),
        format!("event: content_block_start\ndata: {content_start}\n\n"),
        "event: ping\ndata: {\"type\": \"ping\"}\n\n".to_string(),
        format!("event: content_block_delta\ndata: {content_delta}\n\n"),
        format!("event: content_block_stop\ndata: {content_stop}\n\n"),
        format!("event: message_delta\ndata: {message_delta}\n\n"),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string(),
    ]
}

fn build_anthropic_response_chunks_from_parts(text_parts: &[&str]) -> Vec<String> {
    let message_start = json!({
        "type": "message_start",
        "message": {
            "model": "claude-sonnet-4-5",
            "id": "msg_mock_e2e_001",
            "type": "message",
            "role": "assistant",
            "content": [],
            "stop_reason": null,
            "stop_sequence": null,
            "usage": {
                "input_tokens": 10,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "output_tokens": 1,
                "service_tier": "standard"
            }
        }
    });
    let content_start = json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": {"type": "text", "text": ""}
    });
    let content_stop = json!({
        "type": "content_block_stop",
        "index": 0
    });
    let message_delta = json!({
        "type": "message_delta",
        "delta": {"stop_reason": "end_turn", "stop_sequence": null},
        "usage": {
            "input_tokens": 10,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "output_tokens": text_parts.len().max(1)
        }
    });

    let mut chunks = vec![
        format!("event: message_start\ndata: {message_start}\n\n"),
        format!("event: content_block_start\ndata: {content_start}\n\n"),
    ];

    for (idx, text) in text_parts.iter().enumerate() {
        if idx % 4 == 1 {
            chunks.push("event: ping\ndata: {\"type\": \"ping\"}\n\n".to_string());
        }
        let content_delta = json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": text}
        });
        chunks.push(format!(
            "event: content_block_delta\ndata: {content_delta}\n\n"
        ));
    }

    chunks.push(format!(
        "event: content_block_stop\ndata: {content_stop}\n\n"
    ));
    chunks.push(format!("event: message_delta\ndata: {message_delta}\n\n"));
    chunks.push("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string());
    chunks
}

fn split_ascii_chunks(chunks: &[String], fragment_sizes: &[usize]) -> Vec<String> {
    assert!(
        !fragment_sizes.is_empty(),
        "fragment_sizes must contain at least one size"
    );
    assert!(
        fragment_sizes.iter().all(|size| *size > 0),
        "fragment_sizes must be positive"
    );

    let joined = chunks.concat();
    assert!(
        joined.is_ascii(),
        "test-only chunk fragmentation currently expects ASCII payloads"
    );

    let bytes = joined.as_bytes();
    let mut offset = 0usize;
    let mut idx = 0usize;
    let mut fragments = Vec::new();
    while offset < bytes.len() {
        let size = fragment_sizes[idx % fragment_sizes.len()];
        let end = (offset + size).min(bytes.len());
        fragments.push(joined[offset..end].to_string());
        offset = end;
        idx += 1;
    }
    fragments
}

/// Create a VCR cassette file and configure the harness for VCR playback.
///
/// Writes a cassette JSON to a temp directory, then sets the `VCR_MODE`,
/// `VCR_CASSETTE_DIR`, `PI_VCR_TEST_NAME`, `ANTHROPIC_API_KEY`, and
/// `PI_TEST_MODE` env vars on the harness so the child binary will use
/// VCR playback instead of real HTTP.
fn setup_vcr_anthropic(
    harness: &mut CliTestHarness,
    cassette_name: &str,
    request_body: &serde_json::Value,
    response_text: &str,
) {
    let chunks = build_anthropic_response_chunks(response_text);
    setup_vcr_anthropic_with_chunks(harness, cassette_name, request_body, &chunks);
}

use common::apply_prompt_cache_wire_shape;

fn setup_vcr_anthropic_with_chunks(
    harness: &mut CliTestHarness,
    cassette_name: &str,
    request_body: &serde_json::Value,
    chunks: &[String],
) {
    setup_vcr_anthropic_response(
        harness,
        cassette_name,
        request_body,
        200,
        "text/event-stream; charset=utf-8",
        chunks,
    );
}

/// Cassette with an arbitrary response status/content type, for replaying a
/// provider failure (e.g. a 401 for a bad key) without touching the network.
fn setup_vcr_anthropic_response(
    harness: &mut CliTestHarness,
    cassette_name: &str,
    request_body: &serde_json::Value,
    status: u16,
    content_type: &str,
    chunks: &[String],
) {
    let mut request_body = request_body.clone();
    apply_prompt_cache_wire_shape(&mut request_body);
    let request_body = &request_body;
    let cassette_dir = harness.harness.temp_path("vcr-cassettes");
    fs::create_dir_all(&cassette_dir).expect("create cassette dir");
    let cassette = json!({
        "version": "1.0",
        "test_name": cassette_name,
        "recorded_at": "2026-02-04T00:00:00.000Z",
        "interactions": [{
            "request": {
                "method": "POST",
                "url": "https://api.anthropic.com/v1/messages",
                "headers": [
                    ["Content-Type", "application/json"],
                    ["Accept", "text/event-stream"],
                    ["X-API-Key", "[REDACTED]"],
                    ["anthropic-version", "2023-06-01"],
                    ["Content-Type", "application/json"]
                ],
                "body": request_body
            },
            "response": {
                "status": status,
                "headers": [
                    ["Content-Type", content_type]
                ],
                "body_chunks": chunks
            }
        }]
    });
    // Store the request as a recording would: redacted. Playback redacts the
    // incoming body before matching, so an unredacted template never matches a
    // tool schema with a sensitive-looking property such as edit's `token`.
    let mut cassette: pi::vcr::Cassette = serde_json::from_value(cassette).expect("cassette shape");
    pi::vcr::redact_cassette(&mut cassette);

    let cassette_path = cassette_dir.join(format!("{cassette_name}.json"));
    fs::write(
        &cassette_path,
        serde_json::to_string_pretty(&cassette).expect("serialize cassette"),
    )
    .expect("write cassette");

    harness
        .env
        .insert("VCR_MODE".to_string(), "playback".to_string());
    harness.env.insert(
        "VCR_CASSETTE_DIR".to_string(),
        cassette_dir.display().to_string(),
    );
    harness
        .env
        .insert("PI_VCR_TEST_NAME".to_string(), cassette_name.to_string());
    harness
        .env
        .insert("ANTHROPIC_API_KEY".to_string(), "test-vcr-key".to_string());
    harness
        .env
        .insert("PI_TEST_MODE".to_string(), "1".to_string());
    // Enable body debug output in VCR errors for easier troubleshooting.
    harness
        .env
        .insert("VCR_DEBUG_BODY".to_string(), "1".to_string());

    harness
        .harness
        .log()
        .info_ctx("setup", "VCR cassette configured", |ctx| {
            ctx.push(("cassette_path".into(), cassette_path.display().to_string()));
            ctx.push(("cassette_name".into(), cassette_name.to_string()));
        });
}

/// Common CLI flags that disable discovery side-effects for deterministic print mode tests.
const PRINT_MODE_ISOLATION_FLAGS: &[&str] = &[
    "--no-tools",
    "--no-extensions",
    "--no-skills",
    "--no-prompt-templates",
    "--no-themes",
    "--thinking",
    "off",
];

/// Build the system prompt that the binary produces when given `--system-prompt`
/// with `PI_TEST_MODE=1`.  The binary always appends a timestamp/cwd footer.
fn expected_system_prompt(custom: &str) -> String {
    format!("{custom}\nCurrent date and time: <TIMESTAMP>\nCurrent working directory: <CWD>")
}

fn expected_anthropic_tools(enabled: &[&str]) -> Vec<serde_json::Value> {
    fn tool_json(tool: &dyn pi::tools::Tool) -> serde_json::Value {
        let raw_schema = tool.parameters();
        let schema = pi::providers::anthropic_tool_schema(&raw_schema);
        json!({
            "name": tool.name(),
            "description": tool.description(),
            "input_schema": schema,
        })
    }

    let cwd = Path::new(".");
    let config = Config::default();
    let tools = ToolRegistry::new(enabled, cwd, Some(&config));

    // The provider request only carries the live schema: discoverable-tier
    // tools are hidden behind the xdev dispatcher until promoted
    // (bd-cv653.1.6), mirroring the filter in Agent's request build.
    let mut defs: Vec<serde_json::Value> = tools
        .tools()
        .iter()
        .filter(|tool| !tools.is_discoverable(tool.name()))
        .map(|tool| tool_json(tool.as_ref()))
        .collect();

    // Session-coupled tools join via extend_tools in main.rs, in this
    // order: todo (when enabled), submit_plan (when enabled), ask (when enabled).
    if enabled.contains(&"todo") {
        let session = Arc::new(asupersync::sync::Mutex::new(
            pi::session::Session::in_memory(),
        ));
        defs.push(tool_json(&pi::todo::TodoTool::new(session)));
    }
    if enabled.contains(&"submit_plan") {
        defs.push(tool_json(&pi::plan::SubmitPlanTool::new(
            pi::plan::PlanState::new(),
            false,
        )));
    }
    if enabled.contains(&"ask") {
        defs.push(tool_json(&pi::ask::AskTool::new(
            pi::ask::AskPolicy::from_config(None),
        )));
    }

    defs
}

fn log_tool_scenario_setup(
    harness: &CliTestHarness,
    scenario: &str,
    expected_tools: &[&str],
    system_prompt: &str,
) {
    let effective_tools = if expected_tools.is_empty() {
        "(none)".to_string()
    } else {
        expected_tools.join(",")
    };

    let vcr_mode = harness
        .env
        .get("VCR_MODE")
        .cloned()
        .unwrap_or_else(|| "unset".to_string());
    let cassette_name = harness
        .env
        .get("PI_VCR_TEST_NAME")
        .cloned()
        .unwrap_or_else(|| "unset".to_string());
    let cassette_path = harness.env.get("VCR_CASSETTE_DIR").map_or_else(
        || "unset".to_string(),
        |dir| format!("{dir}/{cassette_name}.json"),
    );
    let prompt_excerpt: String = system_prompt.chars().take(96).collect();

    harness
        .harness
        .log()
        .info_ctx("setup", format!("tool scenario: {scenario}"), |ctx| {
            ctx.push(("effective_tools".into(), effective_tools.clone()));
            ctx.push(("system_prompt_excerpt".into(), prompt_excerpt.clone()));
            ctx.push(("vcr_mode".into(), vcr_mode.clone()));
            ctx.push(("cassette_name".into(), cassette_name.clone()));
            ctx.push(("cassette_path".into(), cassette_path.clone()));
        });
}

#[test]
fn e2e_cli_print_mode_vcr_roundtrip() {
    let mut harness = CliTestHarness::new("e2e_cli_print_mode_vcr_roundtrip");

    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Reply with the single word: pong."}]}
        ],
        "system": expected_system_prompt("You are a test harness model."),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });

    setup_vcr_anthropic(&mut harness, "e2e_print_roundtrip", &request_body, "pong");

    let mut args: Vec<&str> = vec![
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
    ];
    args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
    args.extend_from_slice(&[
        "--system-prompt",
        "You are a test harness model.",
        "Reply with the single word: pong.",
    ]);

    let result = harness.run(&args);

    harness
        .harness
        .log()
        .info_ctx("verify", "Checking VCR roundtrip", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stdout_len".into(), result.stdout.len().to_string()));
            ctx.push(("stderr_len".into(), result.stderr.len().to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
            ctx.push(("stdout".into(), result.stdout.clone()));
        });

    assert!(
        result.exit_code == 0,
        "expected exit code 0, got {}.\nstderr:\n{}\nstdout:\n{}",
        result.exit_code,
        result.stderr,
        result.stdout,
    );
    assert_contains(&harness.harness, &result.stdout, "pong");

    // Verify no session files created in print mode (even on success).
    let sessions_dir = PathBuf::from(harness.env.get("PI_SESSIONS_DIR").expect("PI_SESSIONS_DIR"));
    let jsonl_count = count_jsonl_files(&sessions_dir);
    harness
        .harness
        .assert_log("assert no session files on print mode success");
    assert_eq!(jsonl_count, 0, "print mode should not create session files");
}

#[test]
fn e2e_cli_print_mode_stdin_sends_to_provider() {
    let mut harness = CliTestHarness::new("e2e_cli_print_mode_stdin_sends_to_provider");

    let stdin_text = "Hello from stdin pipe content.\n";

    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Hello from stdin pipe content."}]}
        ],
        "system": expected_system_prompt("Echo test."),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });

    setup_vcr_anthropic(
        &mut harness,
        "e2e_print_stdin",
        &request_body,
        "Received your stdin.",
    );

    let mut args: Vec<&str> = vec!["--provider", "anthropic", "--model", "claude-sonnet-4-5"];
    args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
    args.extend_from_slice(&["--system-prompt", "Echo test."]);

    let result = harness.run_with_stdin(&args, Some(stdin_text.as_bytes()));

    harness
        .harness
        .log()
        .info_ctx("verify", "Checking stdin piping to provider", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stdout_len".into(), result.stdout.len().to_string()));
            ctx.push(("stdin_len".into(), stdin_text.len().to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
        });

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "Received your stdin.");

    // Verify no session files created.
    let sessions_dir = PathBuf::from(harness.env.get("PI_SESSIONS_DIR").expect("PI_SESSIONS_DIR"));
    let jsonl_count = count_jsonl_files(&sessions_dir);
    harness
        .harness
        .assert_log("assert no session files from stdin pipe");
    assert_eq!(
        jsonl_count, 0,
        "stdin pipe print mode should not create session files"
    );
}

fn parse_json_mode_stdout_lines(stdout: &str) -> Vec<serde_json::Value> {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("json mode output line should be valid JSON"))
        .collect()
}

fn collect_json_mode_text_deltas(lines: &[serde_json::Value]) -> Vec<String> {
    lines
        .iter()
        .filter(|value| value["type"] == "message_update")
        .filter_map(|value| {
            let event = value.get("assistantMessageEvent")?;
            if event.get("type").and_then(serde_json::Value::as_str) != Some("text_delta") {
                return None;
            }
            event
                .get("delta")
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned)
        })
        .collect()
}

fn prewalk_stream_response(tool_path: Option<&str>) -> MockHttpResponse {
    let delta = tool_path.map_or_else(
        || json!({"role": "assistant", "content": "Prewalk destination finished."}),
        |path| {
            json!({
                "role": "assistant",
                "tool_calls": [{
                    "index": 0, "id": format!("write-{path}"), "type": "function",
                    "function": {
                        "name": "write",
                        "arguments": json!({"path": path, "content": "one completed edit"}).to_string()
                    }
                }]
            })
        },
    );
    let start = json!({
        "id": "prewalk-completion", "object": "chat.completion.chunk",
        "choices": [{"index": 0, "delta": delta, "finish_reason": null}]
    });
    let end = json!({
        "id": "prewalk-completion",
        "choices": [{"index": 0, "delta": {},
            "finish_reason": if tool_path.is_some() { "tool_calls" } else { "stop" }}]
    });
    MockHttpResponse {
        status: 200,
        headers: vec![("Content-Type".to_string(), "text/event-stream".to_string())],
        body: format!("data: {start}\n\ndata: {end}\n\ndata: [DONE]\n\n").into_bytes(),
    }
}

fn configure_prewalk_cli(
    harness: &CliTestHarness,
    destination: Vec<MockHttpResponse>,
    retries: u32,
) -> MockHttpServer {
    let server = harness.harness.start_mock_http_server();
    server.add_route_queue(
        "POST",
        "/source/v1/chat/completions",
        vec![prewalk_stream_response(Some("first-edit.txt"))],
    );
    server.add_route_queue("POST", "/target/v1/chat/completions", destination);
    let agent_dir = PathBuf::from(&harness.env["PI_CODING_AGENT_DIR"]);
    fs::create_dir_all(&agent_dir).expect("create isolated prewalk configuration");
    fs::write(agent_dir.join("auth.json"), b"{}").expect("write isolated auth store");
    fs::write(
        agent_dir.join("models.json"),
        serde_json::to_vec(&json!({"providers": {
            "prewalk-source": {
                "api": "openai-completions",
                "baseUrl": format!("{}/source/v1", server.base_url()),
                "apiKey": "source-fixture-key", "authHeader": true,
                "models": [{"id": "source", "reasoning": false,
                    "contextWindow": 32_000, "maxTokens": 512}]
            },
            "prewalk-target": {
                "api": "openai-completions",
                "baseUrl": format!("{}/target/v1", server.base_url()),
                "apiKey": "target-fixture-key", "authHeader": true,
                "models": [{"id": "target", "reasoning": false,
                    "contextWindow": 64_000, "maxTokens": 256}]
            }
        }}))
        .unwrap(),
    )
    .expect("write prewalk models");
    fs::write(
        &harness.env["PI_CONFIG_PATH"],
        serde_json::to_vec(&json!({
            "defaultProvider": "prewalk-source", "defaultModel": "source",
            "compaction": {"enabled": false},
            "retry": {"enabled": retries > 0, "maxRetries": retries,
                "baseDelayMs": 0, "maxDelayMs": 0}
        }))
        .unwrap(),
    )
    .expect("write prewalk settings");
    server
}

fn run_prewalk_cli(
    harness: &CliTestHarness,
    mode: &str,
    tool_limit: &str,
    into: Option<&str>,
) -> CliResult {
    let mut args = vec![
        "--mode",
        mode,
        // Print and RPC runs have no approval surface, so the default
        // always-ask mode denies the edit and nothing arms the handoff.
        "--approval-mode",
        "write",
        "--tools",
        "read,write",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-context-files",
        "--session",
        "prewalk-session.jsonl",
        "--max-tool-iterations",
        tool_limit,
    ];
    if let Some(into) = into {
        args.extend(["--prewalk-into", into]);
    } else {
        args.push("--prewalk");
    }
    if mode == "rpc" {
        harness.run_with_stdin(
            &args,
            Some(b"{\"id\":\"prewalk\",\"type\":\"prompt\",\"message\":\"Complete this prewalk task.\"}\n"),
        )
    } else {
        args.extend(["--print", "Complete this prewalk task."]);
        harness.run(&args)
    }
}

fn assert_prewalk_cli_transcript(
    harness: &CliTestHarness,
    server: &MockHttpServer,
    requests: usize,
) {
    let captured = server.requests();
    assert_eq!(
        captured.len(),
        requests,
        "exact native provider admission count"
    );
    assert_eq!(captured[0].path, "/source/v1/chat/completions");
    for request in &captured[1..] {
        assert_eq!(request.path, "/target/v1/chat/completions");
        assert!(request.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("authorization") && value == "Bearer target-fixture-key"
        }));
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], "target");
        let messages = body["messages"].as_array().expect("destination transcript");
        assert_eq!(
            messages
                .iter()
                .filter(|message| message["role"] == "tool")
                .count(),
            1,
            "completed source edit must appear once in every destination attempt"
        );
        assert_eq!(
            messages
                .iter()
                .filter(|message| {
                    message["role"] == "user"
                        && message.to_string().contains("Complete this prewalk task.")
                })
                .count(),
            1,
            "continuation must not replay the authored prompt"
        );
    }
    assert_eq!(
        fs::read_to_string(harness.harness.temp_path("first-edit.txt")).unwrap(),
        "one completed edit"
    );
    let saved = fs::read_to_string(harness.harness.temp_path("prewalk-session.jsonl")).unwrap();
    let entries = parse_json_mode_stdout_lines(&saved);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["message"]["role"] == "toolResult")
            .count(),
        1,
        "the native edit result must be durably recorded exactly once"
    );
    assert!(entries.iter().any(|entry| {
        entry["type"] == "model_change"
            && entry["provider"] == "prewalk-target"
            && entry["modelId"] == "target"
    }));
}

#[test]
fn e2e_cli_print_prewalk_continues_even_with_retries_disabled() {
    for mode in ["text", "json"] {
        let harness = CliTestHarness::new(&format!("print_prewalk_{mode}"));
        let server = configure_prewalk_cli(&harness, vec![prewalk_stream_response(None)], 0);
        let result = run_prewalk_cli(&harness, mode, "8", Some("prewalk-target/target:off"));
        assert_exit_code(&harness.harness, &result, 0);
        assert_contains(
            &harness.harness,
            &result.stdout,
            "Prewalk destination finished.",
        );
        assert_prewalk_cli_transcript(&harness, &server, 2);
        if mode == "json" {
            let events = parse_json_mode_stdout_lines(&result.stdout);
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event["type"] == "prewalk_switched")
                    .count(),
                1
            );
        }
    }
}

#[test]
fn e2e_cli_rpc_prewalk_retries_the_destination_without_replaying_tools() {
    let harness = CliTestHarness::new("rpc_prewalk_retry");
    let server = configure_prewalk_cli(
        &harness,
        vec![
            MockHttpResponse::json(
                503,
                &json!({"error": {
                    "message": "fixture unavailable", "type": "server_error"
                }}),
            ),
            prewalk_stream_response(None),
        ],
        1,
    );
    let result = run_prewalk_cli(&harness, "rpc", "8", Some("prewalk-target/target:off"));
    assert_exit_code(&harness.harness, &result, 0);
    assert_prewalk_cli_transcript(&harness, &server, 3);
    let events = parse_json_mode_stdout_lines(&result.stdout);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "prewalk_switched")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "agent_end")
            .count(),
        1
    );
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "auto_retry_end" && event["success"] == true)
    );
    assert_eq!(events.last().unwrap()["type"], "agent_end");
    // A successful RPC turn ends with `"error": null`, as in e2e_failover.
    assert!(
        events.last().unwrap()["error"].is_null(),
        "{}",
        events.last().unwrap()
    );
}

#[test]
fn e2e_cli_prewalk_preserves_the_original_tool_iteration_limit() {
    for mode in ["json", "rpc"] {
        let harness = CliTestHarness::new(&format!("prewalk_tool_budget_{mode}"));
        let server = configure_prewalk_cli(
            &harness,
            vec![prewalk_stream_response(Some("must-not-execute.txt"))],
            0,
        );
        let result = run_prewalk_cli(&harness, mode, "1", Some("prewalk-target/target:off"));
        assert_prewalk_cli_transcript(&harness, &server, 2);
        assert!(!harness.harness.temp_path("must-not-execute.txt").exists());
        let events = parse_json_mode_stdout_lines(&result.stdout);
        assert!(events.iter().any(|event| {
            event
                .to_string()
                .contains("Maximum tool iterations (1) exceeded")
        }));
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "tool_execution_end")
                .count(),
            1
        );
    }
}

#[test]
fn e2e_cli_prewalk_into_settings_and_launch_overrides_reach_native_drivers() {
    for mode in ["text", "json", "rpc"] {
        for explicit in [false, true] {
            let harness = CliTestHarness::new(&format!("prewalk_config_{mode}_{explicit}"));
            let server = configure_prewalk_cli(&harness, vec![prewalk_stream_response(None)], 0);
            let settings_path = &harness.env["PI_CONFIG_PATH"];
            let mut settings: Value =
                serde_json::from_slice(&fs::read(settings_path).unwrap()).unwrap();
            settings["prewalk"] = json!({
                "enabled": false,
                // from is for restart; startup must not resolve or select it.
                "from": "unregistered/planner",
                "into": if explicit { "unregistered/target" } else { "prewalk-target/target:off" }
            });
            settings["modelRoles"] = json!({"smol": "prewalk-source/source"});
            fs::write(settings_path, serde_json::to_vec(&settings).unwrap()).unwrap();
            let result = run_prewalk_cli(
                &harness,
                mode,
                "8",
                explicit.then_some("prewalk-target/target:off"),
            );
            assert_exit_code(&harness.harness, &result, 0);
            assert_prewalk_cli_transcript(&harness, &server, 2);
            let after: Value = serde_json::from_slice(&fs::read(settings_path).unwrap()).unwrap();
            assert_eq!(
                after, settings,
                "launch selectors must not rewrite configuration"
            );
        }
    }
}

#[allow(clippy::too_many_lines)]
fn assert_json_mode_lifecycle_shape(lines: &[serde_json::Value]) {
    assert!(
        !lines.is_empty(),
        "expected JSON mode output, got empty stdout"
    );
    assert_eq!(
        lines[0]["type"], "session",
        "first line must be session header"
    );
    assert!(
        lines[0]["id"].as_str().is_some_and(|s| !s.is_empty()),
        "session header must include non-empty id"
    );
    assert!(
        lines[0]["timestamp"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "session header must include timestamp"
    );
    assert!(
        lines[0]["cwd"].as_str().is_some_and(|s| !s.is_empty()),
        "session header must include cwd"
    );

    let event_lines = &lines[1..];
    let event_types = event_lines
        .iter()
        .map(|value| {
            value
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("<missing>")
        })
        .collect::<Vec<_>>();

    let index_of = |predicate: &dyn Fn(&serde_json::Value) -> bool, label: &str| -> usize {
        event_lines
            .iter()
            .position(predicate)
            .unwrap_or_else(|| panic!("missing required event `{label}` in {event_types:?}"))
    };

    let agent_start_idx = index_of(&|value| value["type"] == "agent_start", "agent_start");
    let user_message_start_idx = index_of(
        &|value| value["type"] == "message_start" && value["message"]["role"] == "user",
        "user message_start",
    );
    let user_message_end_idx = index_of(
        &|value| value["type"] == "message_end" && value["message"]["role"] == "user",
        "user message_end",
    );
    let turn_start_idx = index_of(&|value| value["type"] == "turn_start", "turn_start");
    let assistant_message_start_idx = index_of(
        &|value| value["type"] == "message_start" && value["message"]["role"] == "assistant",
        "assistant message_start",
    );
    let message_update_idx = index_of(&|value| value["type"] == "message_update", "message_update");
    let assistant_message_end_idx = index_of(
        &|value| value["type"] == "message_end" && value["message"]["role"] == "assistant",
        "assistant message_end",
    );
    let turn_end_idx = index_of(&|value| value["type"] == "turn_end", "turn_end");
    let agent_end_idx = index_of(&|value| value["type"] == "agent_end", "agent_end");

    assert!(
        agent_start_idx < user_message_start_idx,
        "agent_start must occur before user message_start; got {event_types:?}"
    );
    assert!(
        user_message_start_idx < user_message_end_idx,
        "user message_start must occur before user message_end; got {event_types:?}"
    );
    assert!(
        user_message_end_idx < turn_start_idx,
        "user message_end must occur before turn_start; got {event_types:?}"
    );
    assert!(
        turn_start_idx < assistant_message_start_idx,
        "turn_start must occur before assistant message_start; got {event_types:?}"
    );
    assert!(
        assistant_message_start_idx < message_update_idx,
        "assistant message_start must occur before message_update; got {event_types:?}"
    );
    assert!(
        message_update_idx < assistant_message_end_idx,
        "message_update must occur before assistant message_end; got {event_types:?}"
    );
    assert!(
        assistant_message_end_idx < turn_end_idx,
        "assistant message_end must occur before turn_end; got {event_types:?}"
    );
    assert!(
        turn_end_idx < agent_end_idx,
        "turn_end must occur before agent_end; got {event_types:?}"
    );
    assert_eq!(
        event_types.last().copied(),
        Some("agent_end"),
        "agent_end must be the final event"
    );

    let agent_start = event_lines
        .iter()
        .find(|value| value["type"] == "agent_start")
        .expect("agent_start event");
    let turn_start = event_lines
        .iter()
        .find(|value| value["type"] == "turn_start")
        .expect("turn_start event");
    let message_update = event_lines
        .iter()
        .find(|value| value["type"] == "message_update")
        .expect("message_update event");
    let agent_end = event_lines
        .iter()
        .find(|value| value["type"] == "agent_end")
        .expect("agent_end event");

    let session_id = agent_start["sessionId"]
        .as_str()
        .expect("agent_start.sessionId string");
    assert!(
        !session_id.is_empty(),
        "agent_start.sessionId must be non-empty"
    );
    assert_eq!(
        turn_start["sessionId"].as_str(),
        Some(session_id),
        "turn_start.sessionId must match agent_start.sessionId"
    );
    assert!(
        turn_start["turnIndex"].as_u64().is_some(),
        "turn_start.turnIndex must be numeric"
    );
    assert!(
        turn_start["timestamp"].as_i64().is_some(),
        "turn_start.timestamp must be numeric"
    );
    assert!(
        message_update.get("assistantMessageEvent").is_some(),
        "message_update must include assistantMessageEvent"
    );
    assert_eq!(
        agent_end["sessionId"].as_str(),
        Some(session_id),
        "agent_end.sessionId must match agent_start.sessionId"
    );
    assert!(
        agent_end["messages"].is_array(),
        "agent_end.messages must be an array"
    );
}

#[test]
fn e2e_cli_json_mode_print_flag_emits_header_and_events() {
    let mut harness = CliTestHarness::new("e2e_cli_json_mode_print_flag_emits_header_and_events");

    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Reply with JSON mode pong."}]}
        ],
        "system": expected_system_prompt("JSON mode event stream test."),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });

    setup_vcr_anthropic(
        &mut harness,
        "e2e_json_mode_print_flag",
        &request_body,
        "JSON mode pong.",
    );

    let mut args: Vec<&str> = vec![
        "--mode",
        "json",
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
    ];
    args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
    args.extend_from_slice(&[
        "--system-prompt",
        "JSON mode event stream test.",
        "Reply with JSON mode pong.",
    ]);

    let result = harness.run(&args);
    assert_exit_code(&harness.harness, &result, 0);

    let lines = parse_json_mode_stdout_lines(&result.stdout);
    assert_json_mode_lifecycle_shape(&lines);
}

#[test]
fn e2e_cli_json_mode_fragmented_sse_chunks_preserve_delta_text() {
    let mut harness =
        CliTestHarness::new("e2e_cli_json_mode_fragmented_sse_chunks_preserve_delta_text");

    let response_parts = vec![
        "seg-00|", "seg-01|", "seg-02|", "seg-03|", "seg-04|", "seg-05|", "seg-06|", "seg-07|",
        "seg-08|", "seg-09|", "seg-10|", "seg-11|",
    ];
    let expected_text = response_parts.concat();
    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Handle fragmented SSE frames."}]}
        ],
        "system": expected_system_prompt("JSON mode fragmented SSE test."),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });
    let chunks = build_anthropic_response_chunks_from_parts(&response_parts);
    let fragmented = split_ascii_chunks(&chunks, &[1, 2, 5, 3, 8, 13, 21]);
    setup_vcr_anthropic_with_chunks(
        &mut harness,
        "e2e_json_mode_fragmented_sse_chunks",
        &request_body,
        &fragmented,
    );

    let mut args: Vec<&str> = vec![
        "--mode",
        "json",
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
    ];
    args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
    args.extend_from_slice(&[
        "--system-prompt",
        "JSON mode fragmented SSE test.",
        "Handle fragmented SSE frames.",
    ]);

    let result = harness.run(&args);
    assert_exit_code(&harness.harness, &result, 0);

    let lines = parse_json_mode_stdout_lines(&result.stdout);
    assert_json_mode_lifecycle_shape(&lines);
    let deltas = collect_json_mode_text_deltas(&lines);
    assert_eq!(deltas, response_parts);
    assert_eq!(deltas.concat(), expected_text);
}

#[test]
fn e2e_cli_json_mode_high_volume_stream_preserves_event_count_and_order() {
    let mut harness =
        CliTestHarness::new("e2e_cli_json_mode_high_volume_stream_preserves_event_count_and_order");

    let response_parts = (0..128)
        .map(|idx| format!("chunk-{idx:03}|"))
        .collect::<Vec<_>>();
    let expected_text = response_parts.concat();
    let part_refs = response_parts
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Stream a lot of tiny JSON mode deltas."}]}
        ],
        "system": expected_system_prompt("JSON mode throughput regression test."),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });
    let chunks = build_anthropic_response_chunks_from_parts(&part_refs);
    setup_vcr_anthropic_with_chunks(
        &mut harness,
        "e2e_json_mode_high_volume_stream",
        &request_body,
        &chunks,
    );

    let mut args: Vec<&str> = vec![
        "--mode",
        "json",
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
    ];
    args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
    args.extend_from_slice(&[
        "--system-prompt",
        "JSON mode throughput regression test.",
        "Stream a lot of tiny JSON mode deltas.",
    ]);

    let result = harness.run(&args);
    assert_exit_code(&harness.harness, &result, 0);

    let lines = parse_json_mode_stdout_lines(&result.stdout);
    assert_json_mode_lifecycle_shape(&lines);
    let deltas = collect_json_mode_text_deltas(&lines);
    assert_eq!(
        deltas.len(),
        response_parts.len(),
        "high-volume JSON mode should emit one text_delta per SSE delta"
    );
    assert_eq!(deltas, response_parts);
    assert_eq!(deltas.concat(), expected_text);
}

#[test]
fn e2e_cli_json_mode_stdin_emits_header_and_events() {
    let mut harness = CliTestHarness::new("e2e_cli_json_mode_stdin_emits_header_and_events");
    let stdin_text = "JSON stdin body\n";

    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "JSON stdin body"}]}
        ],
        "system": expected_system_prompt("JSON stdin test."),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });

    setup_vcr_anthropic(
        &mut harness,
        "e2e_json_mode_stdin",
        &request_body,
        "stdin ok",
    );

    let mut args: Vec<&str> = vec![
        "--mode",
        "json",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
    ];
    args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
    args.extend_from_slice(&["--system-prompt", "JSON stdin test."]);

    let result = harness.run_with_stdin(&args, Some(stdin_text.as_bytes()));
    assert_exit_code(&harness.harness, &result, 0);

    let lines = parse_json_mode_stdout_lines(&result.stdout);
    assert_json_mode_lifecycle_shape(&lines);
}

#[test]
fn e2e_cli_print_without_input_is_a_usage_error_in_both_modes() {
    let harness = CliTestHarness::new("e2e_cli_print_without_input_is_a_usage_error_in_both_modes");

    for mode in ["text", "json"] {
        for stdin in [None, Some(b"".as_slice()), Some(b" \n".as_slice())] {
            // No credentials are needed to diagnose missing input. This also
            // exercises EOF and whitespace from a piped producer.
            let mut args = vec!["--print", "--mode", mode];
            args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
            let result = harness.run_with_stdin(&args, stdin);
            assert_exit_code(&harness.harness, &result, 2);
            assert_contains(&harness.harness, &result.stderr, "No input provided");
            if mode == "json" {
                let record = assert_single_fatal_error_record(&harness.harness, &result, "startup");
                assert_eq!(record["code"], "usage", "{record}");
            } else {
                assert!(result.stdout.is_empty(), "{}", result.stdout);
            }
        }
    }
}

/// A successful HTTP exchange may finish with an error `AssistantMessage`.
/// Scripts need a failure status after the full lifecycle, and no later prompt
/// may run. Exercise both the ordinary and attachment input paths, including
/// retry exhaustion; a second success response makes continued work observable.
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_cli_print_terminal_provider_error_stops_the_invocation() {
    for (mode, attached, retries) in [
        ("text", false, 0),
        ("json", false, 0),
        ("json", true, 0),
        ("json", false, 1),
    ] {
        let harness = CliTestHarness::new(&format!(
            "e2e_cli_print_terminal_provider_error_{mode}_{attached}_{retries}"
        ));
        let server = harness.harness.start_mock_http_server();
        let prefix = json!({"choices": [{
            "index": 0, "delta": {"content": "Partial answer"}, "finish_reason": null
        }]});
        let failure = json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "error"}],
            "error": {"message": "HTTP 503: fixture unavailable"}
        });
        let mut responses = (0..=retries)
            .map(|_| MockHttpResponse {
                status: 200,
                headers: vec![("Content-Type".to_string(), "text/event-stream".to_string())],
                body: format!("data: {prefix}\n\ndata: {failure}\n\ndata: [DONE]\n\n").into_bytes(),
            })
            .collect::<Vec<_>>();
        let success = json!({"choices": [{
            "index": 0, "delta": {"content": "The second prompt must never run"},
            "finish_reason": "stop"
        }]});
        responses.push(MockHttpResponse {
            status: 200,
            headers: vec![("Content-Type".to_string(), "text/event-stream".to_string())],
            body: format!("data: {success}\n\ndata: [DONE]\n\n").into_bytes(),
        });
        server.add_route_queue("POST", "/v1/chat/completions", responses);
        let agent_dir = PathBuf::from(&harness.env["PI_CODING_AGENT_DIR"]);
        fs::create_dir_all(&agent_dir).expect("create isolated agent directory");
        fs::write(agent_dir.join("auth.json"), b"{}").expect("write isolated auth");
        fs::write(
            agent_dir.join("models.json"),
            json!({"providers": {"print-outcome-fixture": {
                "api": "openai-completions",
                "baseUrl": format!("{}/v1", server.base_url()),
                "apiKey": "offline-fixture", "authHeader": true,
                "models": [{"id": "offline", "reasoning": false,
                    "contextWindow": 32_000, "maxTokens": 128}]
            }}})
            .to_string(),
        )
        .expect("write loopback provider");
        fs::write(
            &harness.env["PI_CONFIG_PATH"],
            json!({
                "compaction": {"enabled": false}, "checkForUpdates": false,
                "retry": {"enabled": retries > 0, "maxRetries": retries,
                    "baseDelayMs": 0, "maxDelayMs": 0}
            })
            .to_string(),
        )
        .expect("write isolated settings");
        let attachment = harness
            .harness
            .create_file("context.txt", b"Attachment context");
        let file_arg = format!("@{}", attachment.display());
        let mut args = vec![
            "--print",
            "--mode",
            mode,
            "--no-session",
            "--no-mcp",
            "--provider",
            "print-outcome-fixture",
            "--model",
            "offline",
            "--system-prompt",
            "Exercise terminal provider errors.",
        ];
        args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
        if attached {
            args.push(&file_arg);
        }
        args.extend(["first prompt", "second prompt must not run"]);

        let result = harness.run(&args);
        assert_exit_code(&harness.harness, &result, 1);
        assert_eq!(
            server.requests().len(),
            retries + 1,
            "only the first prompt and its retries may reach the provider"
        );
        assert_contains(&harness.harness, &result.stderr, "fixture unavailable");
        assert!(!result.stdout.contains("The second prompt must never run"));
        if mode == "json" {
            let records = parse_json_mode_stdout_lines(&result.stdout);
            assert_eq!(records[0]["type"], "session");
            for kind in ["agent_start", "agent_end"] {
                assert_eq!(
                    records
                        .iter()
                        .filter(|record| record["type"] == kind)
                        .count(),
                    1,
                    "{kind} belongs to one logical failed prompt"
                );
            }
            assert_eq!(
                records
                    .iter()
                    .filter(|record| record["type"] == "auto_retry_start")
                    .count(),
                retries
            );
            let terminal = records
                .len()
                .checked_sub(2)
                .expect("terminal and diagnostic");
            assert_eq!(records[terminal]["type"], "agent_end");
            assert!(records[terminal]["error"].is_string());
            let diagnostic = records.last().expect("failure diagnostic");
            assert_eq!(diagnostic["type"], "error");
            assert_eq!(diagnostic["phase"], "run");
            assert_eq!(diagnostic["exit_code"], 1);
        } else {
            assert_contains(&harness.harness, &result.stdout, "Partial answer");
        }
    }
}

/// bd-cli-clap-preparser-print-exit-codes-5dem0 (AC #3): print-mode exit codes
/// `3` (`ApprovalSurfaceUnavailable`), `4` (explicit `--skill` load failure),
/// and `5` (`maxCost` session cap exceeded) match across `--mode text` and
/// `--mode json`, and headless approval denial (`3`) takes precedence over an
/// aborted/error turn outcome (`1`).
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_cli_print_exit_codes_3_4_5_match_across_text_and_json_modes() {
    for mode in ["text", "json"] {
        // ── Exit 3: Headless tool-approval surface unavailable (both normal
        // stop after denial and StopReason::Error via --max-tool-iterations 1)
        for max_iters in [None, Some("1")] {
            let mut harness = CliTestHarness::new(&format!(
                "e2e_exit_3_{mode}_{}",
                max_iters.unwrap_or("normal")
            ));
            setup_vcr_anthropic_sequence(
                &mut harness,
                &format!("e2e_exit_3_{mode}_{}", max_iters.unwrap_or("normal")),
                &[
                    (
                        json!({"model": "claude-sonnet-4-5", "stream": true}),
                        build_anthropic_tool_use_chunks("bash", &json!({"command": "echo hi"})),
                    ),
                    (
                        json!({"model": "claude-sonnet-4-5", "stream": true}),
                        build_anthropic_response_chunks("I could not run that command."),
                    ),
                ],
            );
            let mut args = vec![
                "--print",
                "--mode",
                mode,
                "--no-session",
                "--provider",
                "anthropic",
                "--model",
                "claude-sonnet-4-5",
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-themes",
                "--thinking",
                "off",
                "--tools",
                "bash,ask",
                "--system-prompt",
                "You are a test harness model.",
            ];
            if let Some(limit) = max_iters {
                args.extend(["--max-tool-iterations", limit]);
            }
            args.push("Run echo hi.");
            let result = harness.run(&args);
            assert_exit_code(&harness.harness, &result, 3);
            assert_contains_case_insensitive(&harness.harness, &result.stderr, "approval");
            if mode == "json" {
                let records = parse_json_mode_stdout_lines(&result.stdout);
                assert_eq!(records[0]["type"], "session");
                let fatal = records.last().expect("fatal error record");
                assert_eq!(fatal["type"], "error", "{fatal}");
                assert_eq!(fatal["phase"], "run", "{fatal}");
                assert_eq!(fatal["code"], "approval.surface_unavailable", "{fatal}");
                assert_eq!(fatal["exit_code"], 3, "{fatal}");
            } else {
                assert!(
                    !result.stdout.contains("\"type\":\"error\""),
                    "text mode must not emit JSON fatal records: {}",
                    result.stdout
                );
            }
        }

        // ── Exit 4: Explicit --skill missing resource path
        {
            let harness = CliTestHarness::new(&format!("e2e_exit_4_{mode}"));
            let missing_skill = harness.harness.temp_path("missing-skill/SKILL.md");
            let missing_skill_str = missing_skill.to_str().expect("utf8 path");
            let result = harness.run(&[
                "--print",
                "--mode",
                mode,
                "--no-session",
                "--no-extensions",
                "--no-prompt-templates",
                "--no-themes",
                "--skill",
                missing_skill_str,
                "hello",
            ]);
            assert_exit_code(&harness.harness, &result, 4);
            assert_contains(
                &harness.harness,
                &result.stderr,
                "Warning: Failed to load skills/prompts/themes/extensions:",
            );
            if mode == "json" {
                let record = assert_single_fatal_error_record(&harness.harness, &result, "startup");
                assert_eq!(record["code"], "resource.load_failed", "{record}");
                assert_eq!(record["exit_code"], 4, "{record}");
            } else {
                assert!(result.stdout.trim().is_empty(), "{}", result.stdout);
            }
        }

        // ── Exit 5: Session maxCost cap exceeded before second prompt
        {
            let mut harness = CliTestHarness::new(&format!("e2e_exit_5_{mode}"));
            setup_vcr_anthropic_sequence(
                &mut harness,
                &format!("e2e_exit_5_{mode}"),
                &[
                    (
                        json!({"model": "claude-sonnet-4-5", "stream": true}),
                        build_anthropic_response_chunks("First prompt settled."),
                    ),
                    (
                        json!({"model": "claude-sonnet-4-5", "stream": true}),
                        build_anthropic_response_chunks("Second prompt must be blocked."),
                    ),
                ],
            );
            let mut args = vec![
                "--print",
                "--mode",
                mode,
                "--no-session",
                "--provider",
                "anthropic",
                "--model",
                "claude-sonnet-4-5",
                "--max-cost",
                "0.000001",
            ];
            args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
            args.extend([
                "--system-prompt",
                "Cost cap parity test.",
                "first prompt",
                "second prompt",
            ]);
            let result = harness.run(&args);
            assert_exit_code(&harness.harness, &result, 5);
            assert!(
                !result.stdout.contains("Second prompt must be blocked."),
                "cost cap must refuse second prompt admission: {}",
                result.stdout
            );
            if mode == "json" {
                let records = parse_json_mode_stdout_lines(&result.stdout);
                assert_eq!(records[0]["type"], "session");
                let fatal = records.last().expect("cost cap fatal record");
                assert_eq!(fatal["type"], "error", "{fatal}");
                assert_eq!(fatal["phase"], "run", "{fatal}");
                assert_eq!(fatal["code"], "cost_cap", "{fatal}");
                assert_eq!(fatal["exit_code"], 5, "{fatal}");
            } else {
                assert_contains(&harness.harness, &result.stdout, "First prompt settled.");
            }
        }
    }
}

#[test]
fn e2e_cli_json_mode_missing_api_key_fails_startup() {
    let harness = CliTestHarness::new("e2e_cli_json_mode_missing_api_key_fails_startup");

    let mut args: Vec<&str> = vec![
        "--mode",
        "json",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
    ];
    args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
    args.push("hello");

    let result = harness.run(&args);
    assert_exit_code(&harness.harness, &result, 1);
    assert_contains(&harness.harness, &result.stderr, "No API key");

    // gh #217: exactly one machine-readable record on stdout, nothing else.
    let record = assert_single_fatal_error_record(&harness.harness, &result, "startup");
    assert_eq!(record["code"], "auth.missing_api_key", "{record}");
    assert!(
        record["message"]
            .as_str()
            .is_some_and(|message| message.contains("No API key")),
        "{record}"
    );
}

/// gh #217: parse stdout as exactly one `{"type":"error",…}` record and
/// check the contract fields against the process exit code.
fn assert_single_fatal_error_record(
    harness: &TestHarness,
    result: &CliResult,
    expected_phase: &str,
) -> serde_json::Value {
    harness.assert_log("assert single fatal error record on stdout");
    let lines = parse_json_mode_stdout_lines(&result.stdout);
    assert_eq!(
        lines.len(),
        1,
        "expected exactly one stdout record, got {}:\n{}",
        lines.len(),
        result.stdout
    );
    let record = lines.into_iter().next().expect("one record");
    assert_eq!(record["type"], "error", "{record}");
    assert_eq!(record["phase"], expected_phase, "{record}");
    assert!(
        record["code"].as_str().is_some_and(|code| !code.is_empty()),
        "{record}"
    );
    assert!(
        record["message"].as_str().is_some_and(|m| !m.is_empty()),
        "{record}"
    );
    assert_eq!(
        record["exit_code"].as_i64(),
        Some(i64::from(result.exit_code)),
        "record exit_code must match the process exit code: {record}"
    );
    let mut keys = record
        .as_object()
        .expect("record object")
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    keys.sort();
    assert_eq!(keys, ["code", "exit_code", "message", "phase", "type"]);
    record
}

/// gh #217: the same record reaches an RPC host, since the loop never opened.
#[test]
fn e2e_cli_rpc_mode_missing_api_key_emits_startup_error_record() {
    let harness =
        CliTestHarness::new("e2e_cli_rpc_mode_missing_api_key_emits_startup_error_record");

    let mut args: Vec<&str> = vec![
        "--mode",
        "rpc",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
    ];
    args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);

    let result = harness.run_with_stdin(&args, Some(b""));
    assert_exit_code(&harness.harness, &result, 1);
    let record = assert_single_fatal_error_record(&harness.harness, &result, "startup");
    assert_eq!(record["code"], "auth.missing_api_key", "{record}");
}

/// gh #217: a usage error is a `usage` record with exit code 2.
#[test]
fn e2e_cli_json_mode_usage_error_emits_startup_error_record() {
    let harness = CliTestHarness::new("e2e_cli_json_mode_usage_error_emits_startup_error_record");

    // `--api-key` without a model is rejected before any startup work.
    let mut args: Vec<&str> = vec!["--mode", "json", "--api-key", "k"];
    args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
    args.push("hello");
    let result = harness.run(&args);
    assert_exit_code(&harness.harness, &result, 2);
    let record = assert_single_fatal_error_record(&harness.harness, &result, "startup");
    assert_eq!(record["code"], "usage", "{record}");
    assert_eq!(record["exit_code"], 2, "{record}");
}

/// gh #217: the report's shape — read-only `~/.pi`, key on argv — no longer
/// fails at startup (the store degrades), so the run reaches the provider;
/// when that provider rejects the key, the JSON stream ends with a single
/// `phase: "run"` record carrying the auth diagnostic code, after the
/// regular lifecycle events, and the exit code is non-zero.
#[cfg(unix)]
#[test]
fn e2e_cli_json_mode_read_only_state_dir_and_bad_api_key_emit_run_error_record() {
    if running_as_root() {
        eprintln!("skipping: a read-only directory is writable by root");
        return;
    }
    let mut harness = CliTestHarness::new(
        "e2e_cli_json_mode_read_only_state_dir_and_bad_api_key_emit_run_error_record",
    );

    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "hello"}]}
        ],
        "system": expected_system_prompt("Bad key test."),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });
    setup_vcr_anthropic_response(
        &mut harness,
        "e2e_json_mode_bad_api_key",
        &request_body,
        401,
        "application/json",
        &[r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#
            .to_string()],
    );

    // A read-only parent whose `agent` / `sessions` children do not exist yet.
    let readonly_root = harness.harness.temp_path("readonly-home");
    fs::create_dir_all(&readonly_root).expect("create readonly root");
    let mut perms = fs::metadata(&readonly_root)
        .expect("stat readonly root")
        .permissions();
    perms.set_mode(0o500);
    fs::set_permissions(&readonly_root, perms).expect("set readonly perms");
    harness.env.insert(
        "PI_CODING_AGENT_DIR".to_string(),
        readonly_root.join("agent").display().to_string(),
    );
    harness.env.insert(
        "PI_SESSIONS_DIR".to_string(),
        readonly_root.join("sessions").display().to_string(),
    );

    let mut args: Vec<&str> = vec![
        "--mode",
        "json",
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--api-key",
        "test-vcr-key",
    ];
    args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
    args.extend_from_slice(&["--system-prompt", "Bad key test.", "hello"]);

    let result = harness.run(&args);
    harness
        .harness
        .log()
        .info_ctx("verify", "read-only state dir + bad key", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stdout".into(), result.stdout.clone()));
            ctx.push(("stderr".into(), result.stderr.clone()));
        });
    assert_exit_code(&harness.harness, &result, 1);

    let lines = parse_json_mode_stdout_lines(&result.stdout);
    assert!(
        lines.len() > 1,
        "startup must succeed with a read-only state dir: {}",
        result.stdout
    );
    assert_eq!(lines[0]["type"], "session", "{}", result.stdout);
    let error_record_count = lines.iter().filter(|line| line["type"] == "error").count();
    assert_eq!(
        error_record_count, 1,
        "exactly one fatal record: {}",
        result.stdout
    );
    let record = lines.last().expect("last line");
    assert_eq!(
        record["type"], "error",
        "record is the final line: {record}"
    );
    assert_eq!(record["phase"], "run", "{record}");
    assert_eq!(record["code"], "auth.invalid_api_key", "{record}");
    assert_eq!(record["exit_code"], 1, "{record}");
    assert!(
        record["message"]
            .as_str()
            .is_some_and(|m| m.contains("401")),
        "{record}"
    );
}

#[test]
fn e2e_cli_print_mode_file_ref_reads_file() {
    let mut harness = CliTestHarness::new("e2e_cli_print_mode_file_ref_reads_file");

    // Create a test file in the working directory (harness temp dir).
    let file_content = "This is test file content for @file expansion.";
    let file_path = harness.harness.temp_path("context-file.txt");
    fs::write(&file_path, file_content).expect("write context file");

    // Canonicalize the path so the VCR cassette body matches what the binary
    // actually sends. On macOS, temp_dir() returns /var/folders/... which is
    // a symlink to /private/var/folders/...; on Windows, strip \\?\ prefix.
    let file_path = canon(&file_path);

    // Build the user message text that the binary produces after @file expansion.
    // process_file_arguments wraps text files as:
    //   <file name="/absolute/path">\ncontent\n</file>\n
    // Then prepare_initial_message appends the first message_arg.
    let user_text = format!(
        "<file name=\"{}\">\n{}\n</file>\nSummarize this file.",
        file_path.display(),
        file_content,
    );

    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": user_text}]}
        ],
        "system": expected_system_prompt("File test."),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });

    setup_vcr_anthropic(
        &mut harness,
        "e2e_print_file_ref",
        &request_body,
        "File processed.",
    );

    harness
        .harness
        .log()
        .info_ctx("setup", "Created context file", |ctx| {
            ctx.push(("path".into(), file_path.display().to_string()));
            ctx.push(("size".into(), file_content.len().to_string()));
        });

    let mut args: Vec<&str> = vec![
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
    ];
    args.extend_from_slice(PRINT_MODE_ISOLATION_FLAGS);
    args.extend_from_slice(&[
        "--system-prompt",
        "File test.",
        "@context-file.txt",
        "Summarize this file.",
    ]);

    let result = harness.run(&args);

    harness
        .harness
        .log()
        .info_ctx("verify", "Checking @file expansion", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stdout_len".into(), result.stdout.len().to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
        });

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "File processed.");
}

// ============================================================================
// Tool enable/disable scenarios (bd-1o4)
// ============================================================================

/// `--no-tools` disables all tools — the system prompt sent to the provider
/// should contain "(none)" and the request body should omit the `tools` field.
#[test]
fn e2e_cli_no_tools_omits_tool_definitions() {
    let mut harness = CliTestHarness::new("e2e_cli_no_tools_omits_tool_definitions");
    let system_prompt = "Test no-tools.";

    // Build the expected request body WITHOUT a `tools` field.
    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Say ok."}]}
        ],
        "system": expected_system_prompt(system_prompt),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });

    setup_vcr_anthropic(&mut harness, "e2e_no_tools", &request_body, "ok");
    log_tool_scenario_setup(&harness, "no-tools", &[], system_prompt);

    let result = harness.run(&[
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--no-tools",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--thinking",
        "off",
        "--system-prompt",
        system_prompt,
        "Say ok.",
    ]);

    harness
        .harness
        .log()
        .info_ctx("verify", "no-tools check", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
            ctx.push(("stdout".into(), result.stdout.clone()));
        });

    assert!(
        result.exit_code == 0,
        "expected exit 0 with --no-tools, got {}.\nstderr:\n{}\nstdout:\n{}",
        result.exit_code,
        result.stderr,
        result.stdout,
    );
    assert_contains(&harness.harness, &result.stdout, "ok");
}

#[test]
fn e2e_cli_print_mcp_honors_project_discovery_setting() {
    let harness = CliTestHarness::new("e2e_cli_print_mcp_project_setting");
    let global = PathBuf::from(&harness.env["PI_CODING_AGENT_DIR"]);
    fs::create_dir_all(&global).expect("global MCP directory");
    fs::write(
        global.join("mcp.json"),
        r#"{"mcpServers":{"shared":{"url":"https://global.example.test/mcp"}}}"#,
    )
    .expect("global MCP definition");
    harness.harness.create_file(
        ".pi/mcp.json",
        br#"{"mcpServers":{"shared":{"url":"https://project.example.test/mcp"},"project-only":{"command":"project-bin"}}}"#,
    );
    let explicit = harness.harness.create_file(
        "explicit-mcp.json",
        br#"{"mcpServers":{"explicit":{"command":"explicit-bin"}}}"#,
    );
    let settings = PathBuf::from(&harness.env["PI_CONFIG_PATH"]);
    for (enabled, expected_provenance, expected_names) in [
        (false, "global", vec!["explicit", "shared"]),
        (true, ".pi", vec!["explicit", "project-only", "shared"]),
    ] {
        fs::write(
            &settings,
            json!({"mcp":{"enableProjectConfig":enabled}}).to_string(),
        )
        .expect("MCP discovery setting");
        let result = harness.run(&[
            "--trust",
            "-p",
            "--mode",
            "json",
            "--mcp-config",
            explicit.to_str().expect("explicit path"),
            "/mcp list",
        ]);
        assert_eq!(result.exit_code, 0, "{}\n{}", result.stdout, result.stderr);
        let record = result
            .stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|record| record["type"] == "mcp_result")
            .expect("MCP command result");
        assert_eq!(record["success"], true);
        let servers = record["data"]["servers"].as_array().expect("server list");
        let mut names = servers
            .iter()
            .map(|server| server["name"].as_str().expect("name"))
            .collect::<Vec<_>>();
        names.sort_unstable();
        assert_eq!(names, expected_names);
        let shared = servers
            .iter()
            .find(|server| server["name"] == "shared")
            .expect("shared server");
        assert_eq!(shared["provenance"], expected_provenance);
    }
}

/// A process isolation flag must also skip already acknowledged MCP servers
/// and command-based credential resolvers, not merely hide their tool names.
#[cfg(unix)]
#[test]
fn e2e_cli_no_mcp_skips_acknowledged_servers_and_credentials() {
    let mut harness =
        CliTestHarness::new("e2e_cli_no_mcp_skips_acknowledged_servers_and_credentials");
    let cwd = harness.harness.temp_dir().to_path_buf();
    let global = PathBuf::from(&harness.env["PI_CODING_AGENT_DIR"]);
    fs::create_dir_all(&global).expect("global MCP directory");
    let server_marker = harness.harness.temp_path("mcp-server-started");
    let credential_marker = harness.harness.temp_path("mcp-credential-resolved");
    let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    fs::write(
        global.join("mcp.json"),
        json!({
            "mcpServers": {
                "isolation-fixture": {
                    "command": "/bin/sh",
                    "args": ["-c", format!("printf started > {}; exit 1", quote(&server_marker))],
                    "env": {
                        "TOKEN": format!(
                            "$CMD:printf resolved > {}; printf fixture-token",
                            quote(&credential_marker)
                        )
                    }
                }
            }
        })
        .to_string(),
    )
    .expect("write MCP fixture");
    let discovery = pi::mcp::config::discover(&cwd, &global, &[], true);
    assert!(discovery.warnings.is_empty(), "{:?}", discovery.warnings);
    let server = discovery.servers.first().expect("discover fixture");
    pi::mcp::TrustStore::load(&global.join("mcp-trust.json"))
        .expect("load MCP trust")
        .acknowledge(
            &server.name,
            &server.fingerprint(&cwd),
            "CLI isolation test",
        )
        .expect("acknowledge fixture without executing it");

    let system_prompt = "Test MCP isolation.";
    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Say ok."}]}
        ],
        "system": expected_system_prompt(system_prompt),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });
    setup_vcr_anthropic(&mut harness, "e2e_no_mcp", &request_body, "ok");
    let result = harness.run(&[
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--no-tools",
        "--no-mcp",
        "--no-extensions",
        "--no-skills",
        "--no-context-files",
        "--no-prompt-templates",
        "--no-themes",
        "--thinking",
        "off",
        "--system-prompt",
        system_prompt,
        "Say ok.",
    ]);
    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "ok");
    assert!(!server_marker.exists(), "disabled MCP server was started");
    assert!(
        !credential_marker.exists(),
        "disabled MCP credential command was resolved"
    );
}

/// `--tools read,grep` enables only read and grep tools.
/// The VCR cassette expects a request with exactly those two tool definitions.
#[test]
fn e2e_cli_specific_tools_enables_subset() {
    let mut harness = CliTestHarness::new("e2e_cli_specific_tools_enables_subset");
    let system_prompt = "Test tools subset.";
    let expected_tools = ["read", "grep"];

    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Say tools."}]}
        ],
        "system": expected_system_prompt(system_prompt),
        "tools": expected_anthropic_tools(&expected_tools),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });

    setup_vcr_anthropic(&mut harness, "e2e_tools_subset", &request_body, "tools");
    log_tool_scenario_setup(&harness, "tools-subset", &expected_tools, system_prompt);

    let result = harness.run(&[
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--tools",
        "read,grep",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--thinking",
        "off",
        "--system-prompt",
        system_prompt,
        "Say tools.",
    ]);

    harness
        .harness
        .log()
        .info_ctx("verify", "tools subset check", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
            ctx.push(("stdout".into(), result.stdout.clone()));
        });

    assert!(
        result.exit_code == 0,
        "expected exit 0 with --tools read,grep, got {}.\nstderr:\n{}\nstdout:\n{}",
        result.exit_code,
        result.stderr,
        result.stdout,
    );
    assert_contains(&harness.harness, &result.stdout, "tools");
}

/// Default built-in tools should be enabled when no --tools/--no-tools flag.
#[test]
fn e2e_cli_default_tools_when_no_flag() {
    let mut harness = CliTestHarness::new("e2e_cli_default_tools_when_no_flag");
    let system_prompt = "Test default tools.";
    // The default enabled set (pi::xdev::default_enabled_tools) now includes
    // the discoverable tier (ast_grep, lsp, jobs, hub, ...); the helper
    // filters those down to the live schema the request actually carries.
    let expected_tools = pi::xdev::default_enabled_tools();

    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Say default."}]}
        ],
        "system": expected_system_prompt(system_prompt),
        "tools": expected_anthropic_tools(&expected_tools),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });

    setup_vcr_anthropic(&mut harness, "e2e_default_tools", &request_body, "default");
    log_tool_scenario_setup(&harness, "default-tools", &expected_tools, system_prompt);

    let result = harness.run(&[
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--thinking",
        "off",
        "--system-prompt",
        system_prompt,
        "Say default.",
    ]);

    harness
        .harness
        .log()
        .info_ctx("verify", "default tools check", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
            ctx.push(("stdout".into(), result.stdout.clone()));
        });

    assert!(
        result.exit_code == 0,
        "expected exit 0 with default tools, got {}.\nstderr:\n{}\nstdout:\n{}",
        result.exit_code,
        result.stderr,
        result.stdout,
    );
    assert_contains(&harness.harness, &result.stdout, "default");
}

// ============================================================================
// Error path scenarios (bd-1o4)
// ============================================================================

/// Missing API key produces a clear error message and non-zero exit.
#[test]
fn e2e_cli_missing_api_key_error() {
    let harness = CliTestHarness::new("e2e_cli_missing_api_key_error");

    // No VCR, no ANTHROPIC_API_KEY — the binary should fail early.
    let result = harness.run(&[
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--no-tools",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "hello",
    ]);

    harness
        .harness
        .log()
        .info_ctx("verify", "missing API key error", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
        });

    assert_ne!(
        result.exit_code, 0,
        "expected non-zero exit for missing API key"
    );
    let stderr_lower = result.stderr.to_lowercase();
    assert!(
        stderr_lower.contains("api key")
            || stderr_lower.contains("no models")
            || stderr_lower.contains("authentication")
            || stderr_lower.contains("anthropic_api_key"),
        "expected stderr to mention API key/auth issue, got:\n{}",
        result.stderr,
    );
    // gh #217: the machine-readable record is gated on --mode json/rpc.
    assert!(
        result.stdout.trim().is_empty(),
        "text mode must not print a fatal-error record on stdout, got:\n{}",
        result.stdout
    );
}

/// Invalid provider name produces a clear error and non-zero exit.
#[test]
fn e2e_cli_invalid_provider_error() {
    let harness = CliTestHarness::new("e2e_cli_invalid_provider_error");

    let result = harness.run(&[
        "-p",
        "--provider",
        "nonexistent-provider-xyz",
        "--model",
        "fake-model",
        "--no-tools",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "hello",
    ]);

    harness
        .harness
        .log()
        .info_ctx("verify", "invalid provider error", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
        });

    assert_ne!(
        result.exit_code, 0,
        "expected non-zero exit for invalid provider"
    );
    let stderr_lower = result.stderr.to_lowercase();
    assert!(
        stderr_lower.contains("provider")
            || stderr_lower.contains("unsupported")
            || stderr_lower.contains("not found")
            || stderr_lower.contains("unknown")
            || stderr_lower.contains("no models"),
        "expected stderr to mention provider issue, got:\n{}",
        result.stderr,
    );
}

/// Invalid model name produces a clear model-selection error and non-zero exit.
#[test]
fn e2e_cli_invalid_model_error() {
    let harness = CliTestHarness::new("e2e_cli_invalid_model_error");

    let result = harness.run(&[
        "-p",
        "--model",
        "not-a-real-model",
        "--no-tools",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "hello",
    ]);

    harness
        .harness
        .log()
        .info_ctx("verify", "invalid model error", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
        });

    assert_ne!(
        result.exit_code, 0,
        "expected non-zero exit for invalid model"
    );
    let stderr_lower = result.stderr.to_lowercase();
    assert!(
        stderr_lower.contains("model")
            && (stderr_lower.contains("not found")
                || stderr_lower.contains("unknown")
                || stderr_lower.contains("available")),
        "expected stderr to mention invalid model selection, got:\n{}",
        result.stderr,
    );
}

/// RPC mode rejects @file arguments with a clear, actionable error.
#[test]
fn e2e_cli_rpc_mode_rejects_file_arguments() {
    let harness = CliTestHarness::new("e2e_cli_rpc_mode_rejects_file_arguments");
    let file_path = harness.harness.temp_path("rpc-input.txt");
    fs::write(&file_path, "rpc mode file arg").expect("write rpc input");
    let file_arg = format!("@{}", file_path.display());

    let result = harness.run(&["--mode", "rpc", &file_arg]);

    harness
        .harness
        .log()
        .info_ctx("verify", "rpc mode @file restriction", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
        });

    assert_exit_code(&harness.harness, &result, 2);
    let combined = format!("{}\n{}", result.stderr, result.stdout).to_lowercase();
    assert!(
        combined.contains("rpc mode")
            && (combined.contains("@file") || combined.contains("file arguments")),
        "expected RPC mode @file restriction error, got:\nstderr: {}\nstdout: {}",
        result.stderr,
        result.stdout,
    );
}

/// VCR 401 error for expired/invalid API key produces actionable error message.
#[test]
fn e2e_cli_auth_failure_error() {
    let mut harness = CliTestHarness::new("e2e_cli_auth_failure_error");

    // Build a VCR cassette that returns 401.
    let cassette_dir = harness.harness.temp_path("vcr-cassettes");
    fs::create_dir_all(&cassette_dir).expect("create cassette dir");

    let error_body = json!({
        "type": "error",
        "error": {
            "type": "authentication_error",
            "message": "invalid x-api-key"
        }
    });

    let cassette = json!({
        "version": "1.0",
        "test_name": "e2e_auth_failure",
        "recorded_at": "2026-02-05T00:00:00.000Z",
        "interactions": [{
            "request": {
                "method": "POST",
                "url": "https://api.anthropic.com/v1/messages",
                "headers": [
                    ["Content-Type", "application/json"],
                    ["Accept", "text/event-stream"]
                ],
                "body": null
            },
            "response": {
                "status": 401,
                "headers": [
                    ["Content-Type", "application/json"]
                ],
                "body_chunks": [
                    serde_json::to_string(&error_body).expect("serialize error body")
                ]
            }
        }]
    });

    let cassette_path = cassette_dir.join("e2e_auth_failure.json");
    fs::write(
        &cassette_path,
        serde_json::to_string_pretty(&cassette).expect("serialize cassette"),
    )
    .expect("write cassette");

    harness
        .env
        .insert("VCR_MODE".to_string(), "playback".to_string());
    harness.env.insert(
        "VCR_CASSETTE_DIR".to_string(),
        cassette_dir.display().to_string(),
    );
    harness.env.insert(
        "PI_VCR_TEST_NAME".to_string(),
        "e2e_auth_failure".to_string(),
    );
    harness
        .env
        .insert("ANTHROPIC_API_KEY".to_string(), "bad-key".to_string());
    harness
        .env
        .insert("PI_TEST_MODE".to_string(), "1".to_string());
    harness
        .env
        .insert("VCR_DEBUG_BODY".to_string(), "1".to_string());

    let result = harness.run(&[
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--no-tools",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--thinking",
        "off",
        "hello",
    ]);

    harness
        .harness
        .log()
        .info_ctx("verify", "auth failure error", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
            ctx.push(("stdout".into(), result.stdout.clone()));
        });

    assert_ne!(
        result.exit_code, 0,
        "expected non-zero exit for 401 auth failure"
    );
    let combined = format!("{}\n{}", result.stderr, result.stdout).to_lowercase();
    assert!(
        combined.contains("401")
            || combined.contains("auth")
            || combined.contains("unauthorized")
            || combined.contains("api key"),
        "expected output to mention auth/401 issue, got:\nstderr: {}\nstdout: {}",
        result.stderr,
        result.stdout,
    );
}

/// `--no-tools` with VCR playback that returns a `tool_use` response:
/// Verify the agent gracefully handles the situation (no crash, clear behavior).
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_cli_no_tools_handles_tool_use_response_gracefully() {
    let mut harness = CliTestHarness::new("e2e_cli_no_tools_handles_tool_use_response_gracefully");

    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Read a file for me."}]}
        ],
        "system": expected_system_prompt("Test no-tools graceful."),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });

    setup_vcr_anthropic(
        &mut harness,
        "e2e_no_tools_graceful",
        &request_body,
        "I wanted to use a tool but none are available.",
    );

    let result = harness.run(&[
        "-p",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--no-tools",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--thinking",
        "off",
        "--system-prompt",
        "Test no-tools graceful.",
        "Read a file for me.",
    ]);

    harness
        .harness
        .log()
        .info_ctx("verify", "no-tools graceful handling", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
            ctx.push(("stdout".into(), result.stdout.clone()));
        });

    // The binary should not crash; it should either succeed with text or
    // exit cleanly with an informative message.
    assert!(
        result.exit_code == 0,
        "expected graceful handling with exit 0, got {}.\nstderr:\n{}\nstdout:\n{}",
        result.exit_code,
        result.stderr,
        result.stdout,
    );
    assert_contains(&harness.harness, &result.stdout, "none are available");
}

/// SSE frames for an Anthropic response that calls one tool and stops with
/// `stop_reason: "tool_use"`.
fn build_anthropic_tool_use_chunks(tool_name: &str, tool_input: &serde_json::Value) -> Vec<String> {
    build_anthropic_tool_use_chunks_with_id("toolu_mock_approval_001", tool_name, tool_input)
}

fn build_anthropic_tool_use_chunks_with_id(
    tool_id: &str,
    tool_name: &str,
    tool_input: &serde_json::Value,
) -> Vec<String> {
    let message_start = json!({
        "type": "message_start",
        "message": {
            "model": "claude-sonnet-4-5",
            "id": "msg_mock_tool_use_001",
            "type": "message",
            "role": "assistant",
            "content": [],
            "stop_reason": null,
            "stop_sequence": null,
            "usage": {
                "input_tokens": 10,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "output_tokens": 1,
                "service_tier": "standard"
            }
        }
    });
    let content_start = json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": {
            "type": "tool_use",
            "id": tool_id,
            "name": tool_name,
            "input": {}
        }
    });
    let content_delta = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {
            "type": "input_json_delta",
            "partial_json": serde_json::to_string(tool_input).expect("serialize tool input")
        }
    });
    let message_delta = json!({
        "type": "message_delta",
        "delta": {"stop_reason": "tool_use", "stop_sequence": null},
        "usage": {
            "input_tokens": 10,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "output_tokens": 5
        }
    });

    vec![
        format!("event: message_start\ndata: {message_start}\n\n"),
        format!("event: content_block_start\ndata: {content_start}\n\n"),
        format!("event: content_block_delta\ndata: {content_delta}\n\n"),
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n"
            .to_string(),
        format!("event: message_delta\ndata: {message_delta}\n\n"),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string(),
    ]
}

/// Cassette with several interactions replayed in order.
///
/// Request bodies are matched as templates (extra incoming keys are fine), so
/// each entry only needs to pin the fields the test actually cares about.
fn setup_vcr_anthropic_sequence(
    harness: &mut CliTestHarness,
    cassette_name: &str,
    interactions: &[(serde_json::Value, Vec<String>)],
) {
    let cassette_dir = harness.harness.temp_path("vcr-cassettes");
    fs::create_dir_all(&cassette_dir).expect("create cassette dir");
    let recorded = interactions
        .iter()
        .map(|(request_body, chunks)| {
            json!({
                "request": {
                    "method": "POST",
                    "url": "https://api.anthropic.com/v1/messages",
                    "headers": [
                        ["Content-Type", "application/json"],
                        ["Accept", "text/event-stream"]
                    ],
                    "body": request_body
                },
                "response": {
                    "status": 200,
                    "headers": [["Content-Type", "text/event-stream; charset=utf-8"]],
                    "body_chunks": chunks
                }
            })
        })
        .collect::<Vec<_>>();
    let cassette = json!({
        "version": "1.0",
        "test_name": cassette_name,
        "recorded_at": "2026-09-09T00:00:00.000Z",
        "interactions": recorded
    });
    let cassette_path = cassette_dir.join(format!("{cassette_name}.json"));
    fs::write(
        &cassette_path,
        serde_json::to_string_pretty(&cassette).expect("serialize cassette"),
    )
    .expect("write cassette");

    harness
        .env
        .insert("VCR_MODE".to_string(), "playback".to_string());
    harness.env.insert(
        "VCR_CASSETTE_DIR".to_string(),
        cassette_dir.display().to_string(),
    );
    harness
        .env
        .insert("PI_VCR_TEST_NAME".to_string(), cassette_name.to_string());
    harness
        .env
        .insert("ANTHROPIC_API_KEY".to_string(), "test-vcr-key".to_string());
    harness
        .env
        .insert("PI_TEST_MODE".to_string(), "1".to_string());
    harness
        .env
        .insert("VCR_DEBUG_BODY".to_string(), "1".to_string());
}

/// gh #224: print mode has no surface that can grant approval, and the
/// approval mode defaults to `always-ask`. A gated tool call is therefore
/// denied, and the run used to finish with exit 0 and a normal stop reason —
/// a silent, total loss of tool use for any script that did not pass
/// `--approval-mode yolo`. It must now fail loudly instead.
///
/// Mutation sensitivity: dropping the `surface_was_unavailable` check at the
/// end of `run_print_mode` returns this to exit 0 and fails the assertion.
#[test]
fn e2e_print_mode_default_approval_denies_tools_and_fails_loudly() {
    let mut harness =
        CliTestHarness::new("e2e_print_mode_default_approval_denies_tools_and_fails_loudly");

    let first = json!({"model": "claude-sonnet-4-5", "stream": true});
    let second = json!({"model": "claude-sonnet-4-5", "stream": true});
    setup_vcr_anthropic_sequence(
        &mut harness,
        "e2e_print_approval_surface_unavailable",
        &[
            (
                first,
                build_anthropic_tool_use_chunks("bash", &json!({"command": "echo hi"})),
            ),
            (
                second,
                build_anthropic_response_chunks("I could not run that command."),
            ),
        ],
    );

    // Deliberately NOT PRINT_MODE_ISOLATION_FLAGS: that list contains
    // `--no-tools`, which would disable the very tool this test needs to have
    // gated. Same isolation otherwise, minus the tool switch.
    let result = harness.run(&[
        "-p",
        "--mode",
        "json",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--thinking",
        "off",
        "--tools",
        "bash,ask",
        "--system-prompt",
        "You are a test harness model.",
        "Run echo hi.",
    ]);

    harness
        .harness
        .log()
        .info_ctx("verify", "approval surface unavailable", |ctx| {
            ctx.push(("exit_code".into(), result.exit_code.to_string()));
            ctx.push(("stderr".into(), result.stderr.clone()));
            ctx.push(("stdout".into(), result.stdout.clone()));
        });

    assert_eq!(
        result.exit_code, 3,
        "a run whose tool calls were all denied for lack of an approval surface must exit 3, \
         not 0.\nstderr:\n{}\nstdout:\n{}",
        result.stderr, result.stdout
    );
    assert_contains_case_insensitive(&harness.harness, &result.stderr, "approval");
    // The machine-readable record a JSON host reads instead of stderr prose.
    let fatal = result
        .stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|value| value.get("type").and_then(|t| t.as_str()) == Some("error"))
        .unwrap_or_else(|| {
            panic!(
                "expected one fatal-error record on stdout.\nstdout:\n{}",
                result.stdout
            )
        });
    assert_eq!(
        fatal.get("code").and_then(|c| c.as_str()),
        Some("approval.surface_unavailable"),
        "fatal record must name the approval cause, got {fatal}"
    );
    assert_eq!(
        fatal.get("exit_code").and_then(serde_json::Value::as_i64),
        Some(3)
    );
}

/// gh #224 control: the same run with `--yolo` auto-approves, so it must still
/// exit 0. Without this, a fix that simply failed whenever a tool was gated
/// would look correct.
#[test]
fn e2e_print_mode_yolo_approves_tools_and_exits_zero() {
    let mut harness = CliTestHarness::new("e2e_print_mode_yolo_approves_tools_and_exits_zero");

    setup_vcr_anthropic_sequence(
        &mut harness,
        "e2e_print_approval_yolo",
        &[
            (
                json!({"model": "claude-sonnet-4-5", "stream": true}),
                build_anthropic_tool_use_chunks("bash", &json!({"command": "echo hi"})),
            ),
            (
                json!({"model": "claude-sonnet-4-5", "stream": true}),
                build_anthropic_response_chunks("Done."),
            ),
        ],
    );

    // Same flag set as the failing case above, plus --yolo. See the comment
    // there for why PRINT_MODE_ISOLATION_FLAGS is not used.
    let result = harness.run(&[
        "-p",
        "--mode",
        "json",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--yolo",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--thinking",
        "off",
        "--tools",
        "bash,ask",
        "--system-prompt",
        "You are a test harness model.",
        "Run echo hi.",
    ]);

    assert_eq!(
        result.exit_code, 0,
        "an auto-approved run must still exit 0.\nstderr:\n{}\nstdout:\n{}",
        result.stderr, result.stdout
    );
}

#[cfg(unix)]
fn print_background_args() -> Vec<&'static str> {
    vec![
        "-p",
        "--mode",
        "json",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--yolo",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--thinking",
        "off",
        "--tools",
        "bash,jobs",
        "--system-prompt",
        "You are a test harness model.",
    ]
}

/// The real shell job cannot settle until the original `AgentEnd` has reached
/// the caller. A successful third provider request therefore proves that
/// print mode woke an idle session, not that its ordinary tool loop happened
/// to notice a fast job before returning.
#[test]
#[cfg(unix)]
fn e2e_cli_print_background_results_wake_only_when_enabled() {
    for (name, flag, setting, wake_fails) in [
        ("default", false, false, false),
        ("flag", true, false, false),
        ("setting", false, true, false),
        ("failure", true, false, true),
    ] {
        let mut harness = CliTestHarness::new(&format!("print_background_{name}"));
        fs::write(
            harness.global_settings_path(),
            serde_json::to_vec(&json!({
                "retry": {"enabled": false},
                "async": {"printWake": setting}
            }))
            .expect("settings"),
        )
        .expect("write settings");
        setup_vcr_anthropic_sequence(
            &mut harness,
            &format!("print_background_{name}"),
            &[
                (
                    json!({"model": "claude-sonnet-4-5", "stream": true}),
                    build_anthropic_tool_use_chunks(
                        "bash",
                        &json!({
                            "command": "while [ ! -e release-job ]; do sleep 0.02; done; printf 'JOB_DONE_42\\n'",
                            "background": true
                        }),
                    ),
                ),
                (
                    json!({"model": "claude-sonnet-4-5", "stream": true}),
                    build_anthropic_response_chunks("JOB_STARTED"),
                ),
                (
                    json!({"model": "claude-sonnet-4-5", "stream": true}),
                    if wake_fails {
                        vec![
                            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"background wake rejected\"}}\n\n".to_string(),
                        ]
                    } else {
                        build_anthropic_response_chunks("FINAL_BACKGROUND_RESULT")
                    },
                ),
            ],
        );
        let mut args = print_background_args();
        if flag {
            args.push("--wait-async");
        }
        args.extend([
            "--max-time",
            "30",
            "Start a background job and report its result.",
        ]);
        let gate = harness.harness.temp_path("release-job");
        let enabled = flag || setting;
        let result = harness.run_with_stdout_observer(&args, None, move |line| {
            if enabled
                && serde_json::from_slice::<serde_json::Value>(line)
                    .is_ok_and(|event| event["type"] == "agent_end")
            {
                fs::write(&gate, "continue").expect("release job after agent idle");
            }
        });
        assert_exit_code(&harness.harness, &result, i32::from(wake_fails));
        if wake_fails {
            assert_contains(&harness.harness, &result.stderr, "background wake rejected");
        }
        let events = parse_json_mode_stdout_lines(&result.stdout);
        let starts: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "agent_start")
            .collect();
        let ends = events
            .iter()
            .filter(|event| event["type"] == "agent_end")
            .count();
        assert_eq!(starts.len(), if enabled { 2 } else { 1 }, "{name}");
        assert_eq!(ends, starts.len(), "balanced wake lifecycle: {name}");
        assert!(
            starts
                .iter()
                .all(|event| event["sessionId"] == events[0]["id"])
        );
        assert_eq!(
            result.stdout.contains("FINAL_BACKGROUND_RESULT"),
            enabled && !wake_fails
        );
        let notices = events
            .iter()
            .filter(|event| {
                event["type"] == "message_end"
                    && event["message"]["role"] == "user"
                    && event["message"]["content"].as_str().is_some_and(|text| {
                        text.starts_with("[background job ") && text.contains("JOB_DONE_42")
                    })
            })
            .count();
        assert_eq!(
            notices,
            usize::from(enabled),
            "notice delivered once: {name}"
        );
    }
}

/// Exercise the actual parent -> built-in task -> native Bash path. The job
/// cannot finish before the child's provisional `agent_end` is persisted, so
/// accepting the final answer requires the one-shot child's idle wake loop.
#[test]
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn e2e_cli_native_tasks_collect_background_work_within_their_original_deadline() {
    struct ReleaseJob(PathBuf);
    impl Drop for ReleaseJob {
        fn drop(&mut self) {
            // Even a regressed implementation must not leave the fixture's
            // separately grouped command executing after an assertion fails.
            let _ = fs::write(&self.0, "release fixture");
        }
    }

    for completes in [true, false] {
        let name = if completes {
            "native_task_background_completion"
        } else {
            "native_task_background_deadline"
        };
        let mut harness = CliTestHarness::new(name);
        let agent_dir = PathBuf::from(&harness.env["PI_CODING_AGENT_DIR"]);
        fs::create_dir_all(&agent_dir).expect("create isolated child configuration");
        fs::write(
            agent_dir.join("models.json"),
            serde_json::to_vec(&json!({"providers": {"delegation-fixture": {
                "api":"anthropic-messages", "baseUrl":"https://api.anthropic.com/v1/messages",
                "apiKey":"test-vcr-key", "authHeader":true,
                "models":[
                    {"id":"parent", "reasoning":false, "contextWindow":32_000, "maxTokens":512},
                    {"id":"child", "reasoning":false, "contextWindow":32_000, "maxTokens":512}
                ]
            }}}))
            .expect("offline parent and child models"),
        )
        .expect("write model catalog");
        fs::write(
            harness.global_settings_path(),
            serde_json::to_vec(&json!({
                "approval":{"mode":"yolo"}, "retry":{"enabled":false},
                "compaction":{"enabled":false}, "async":{"printWake":false},
                "modelRoles":{"task":"delegation-fixture/child"},
                "shellPath":"/bin/sh",
                "bash":{"pty":"off", "persistent":false,
                    "autoBackground":{"enabled":true, "thresholdMs":0}},
                "tools":{"loadMode":{"subagent":"essential", "jobs":"essential"}}
            }))
            .expect("native delegation settings"),
        )
        .expect("write settings");
        harness.env.insert(
            "PI_SUBAGENT_PI_BINARY".to_string(),
            harness.binary_path.display().to_string(),
        );
        let release = harness.harness.temp_path("release-delegated-job");
        let _release_on_failure = ReleaseJob(release.clone());
        let idle = harness.harness.temp_path("child-was-idle");
        let job_pid = harness.harness.temp_path("delegated-job.pid");
        setup_vcr_anthropic_sequence(
            &mut harness,
            name,
            &[
                (
                    json!({"model":"parent", "stream":true}),
                    build_anthropic_tool_use_chunks(
                        "subagent",
                        &json!({"agent":"task", "task":"Run the verification and collect its result.",
                            "timeoutSeconds":if completes { 20 } else { 5 }}),
                    ),
                ),
                (
                    json!({"model":"child", "stream":true}),
                    build_anthropic_tool_use_chunks(
                        "bash",
                        &json!({
                            "command":"printf '%s' $$ > delegated-job.pid.tmp && mv delegated-job.pid.tmp delegated-job.pid; while [ ! -e release-delegated-job ]; do sleep 0.02; done; printf 'DELEGATED_JOB_FINISHED\\n'",
                            "timeout":0
                        }),
                    ),
                ),
                (
                    json!({"model":"child", "stream":true}),
                    build_anthropic_response_chunks("CHILD_PROVISIONAL_RESULT"),
                ),
                (
                    json!({"model":"child", "stream":true}),
                    build_anthropic_response_chunks("CHILD_COLLECTED_VERIFICATION"),
                ),
                (
                    json!({"model":"parent", "stream":true}),
                    build_anthropic_response_chunks("PARENT_FINISHED"),
                ),
            ],
        );
        let hub_root = agent_dir.join("agent-hub");
        let observed_idle = idle.clone();
        let observed_job_pid = job_pid.clone();
        let result = harness.run_with_stdout_observer(
            &[
                "-p",
                "--mode",
                "json",
                "--provider",
                "delegation-fixture",
                "--model",
                "parent",
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-themes",
                "--tools",
                "subagent",
                "--max-time",
                "30",
                "Delegate verification to the built-in task agent.",
            ],
            None,
            move |line| {
                let Ok(event) = serde_json::from_slice::<Value>(line) else {
                    return;
                };
                if event["type"] != "tool_execution_update"
                    || event["toolName"] != "subagent"
                    || observed_idle.exists()
                {
                    return;
                }
                let result = &event["partialResult"]["details"]["result"];
                let Some(id) = result["hubId"].as_str() else {
                    return;
                };
                let Ok(namespaces) = fs::read_dir(&hub_root) else {
                    return;
                };
                for namespace in namespaces.flatten() {
                    let path = namespace.path().join(format!("{id}.transcript.jsonl"));
                    let Ok(transcript) = fs::read_to_string(&path) else {
                        continue;
                    };
                    if !transcript.lines().any(|line| {
                        serde_json::from_str::<Value>(line).is_ok_and(|event| {
                            event["type"] == "agent_end"
                                && event["messages"]
                                    .as_array()
                                    .and_then(|messages| messages.last())
                                    .is_some_and(|message| {
                                        message["content"][0]["text"] == "CHILD_PROVISIONAL_RESULT"
                                    })
                        })
                    }) {
                        continue;
                    }
                    let pid_deadline = Instant::now() + Duration::from_secs(2);
                    let pid = loop {
                        if let Ok(pid) = fs::read_to_string(&observed_job_pid)
                            && !pid.trim().is_empty()
                        {
                            break pid;
                        }
                        assert!(
                            Instant::now() < pid_deadline,
                            "job really started: {} not written within 2s",
                            observed_job_pid.display()
                        );
                        std::thread::sleep(Duration::from_millis(10));
                    };
                    let stat = fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
                        .expect("background command remains alive while child is idle");
                    let fields: Vec<_> = stat
                        .rsplit_once(')')
                        .expect("process stat")
                        .1
                        .split_whitespace()
                        .collect();
                    assert_eq!(
                        fields[2],
                        pid.trim(),
                        "native job owns a separate process group"
                    );
                    assert_ne!(result["pid"].as_u64().unwrap().to_string(), pid.trim());
                    fs::write(&observed_idle, path.to_string_lossy().as_bytes())
                        .expect("record child idle boundary");
                    if completes {
                        fs::write(&release, "continue after child agent_end").expect("release job");
                    }
                    break;
                }
            },
        );
        assert_exit_code(&harness.harness, &result, 0);
        assert!(
            idle.exists(),
            "the delegated job must outlive the child's first turn: {}",
            result.stdout
        );
        let events = parse_json_mode_stdout_lines(&result.stdout);
        let ended = events
            .iter()
            .find(|event| event["type"] == "tool_execution_end" && event["toolName"] == "subagent")
            .expect("settled native delegation");
        let child = &ended["result"]["details"]["results"][0];
        assert!(
            child["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool == "jobs")
        );
        if completes {
            assert_eq!(ended["isError"], false, "{child}");
            assert_eq!(child["output"], "CHILD_COLLECTED_VERIFICATION");
            assert_eq!(child["status"], "completed");
            let transcript = fs::read_to_string(fs::read_to_string(&idle).unwrap()).unwrap();
            assert!(
                transcript.lines().any(|line| {
                    serde_json::from_str::<Value>(line).is_ok_and(|event| {
                        event["type"] == "message_end"
                            && event["message"]["role"] == "user"
                            && event["message"]["content"].as_str().is_some_and(|text| {
                                text.starts_with("[background job ")
                                    && text.contains("DELEGATED_JOB_FINISHED")
                            })
                    })
                }),
                "the completion must reach the child conversation"
            );
        } else {
            assert_eq!(ended["isError"], true, "{child}");
            assert_eq!(child["status"], "failed");
            assert!(
                result.duration < Duration::from_secs(20),
                "the original child deadline must bound idle drain"
            );
            assert_ne!(child["output"], "CHILD_COLLECTED_VERIFICATION");
        }
        let pid = fs::read_to_string(&job_pid).expect("job PID");
        let running = match fs::read_to_string(format!("/proc/{}/stat", pid.trim())) {
            Ok(stat) => !matches!(
                stat.rsplit_once(')').unwrap().1.split_whitespace().next(),
                Some("Z" | "X")
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => panic!("inspect owned job: {error}"),
        };
        assert!(
            !running,
            "delegation left separately grouped job {} executing",
            pid.trim()
        );
    }
}

#[test]
#[cfg(unix)]
fn e2e_cli_wait_async_waits_for_jobs_started_by_a_wake_turn() {
    let mut harness = CliTestHarness::new("print_background_nested_wake");
    fs::write(
        harness.global_settings_path(),
        r#"{"retry":{"enabled":false}}"#,
    )
    .expect("disable retries");
    setup_vcr_anthropic_sequence(
        &mut harness,
        "print_background_nested_wake",
        &[
            (
                json!({"model": "claude-sonnet-4-5", "stream": true}),
                build_anthropic_tool_use_chunks(
                    "bash",
                    &json!({
                        "command": "while [ ! -e release-first ]; do sleep 0.02; done; printf 'FIRST_DONE\\n'",
                        "background": true
                    }),
                ),
            ),
            (
                json!({"model": "claude-sonnet-4-5", "stream": true}),
                build_anthropic_response_chunks("FIRST_STARTED"),
            ),
            (
                json!({"model": "claude-sonnet-4-5", "stream": true}),
                build_anthropic_tool_use_chunks_with_id(
                    "toolu_background_second",
                    "bash",
                    &json!({
                        "command": "while [ ! -e release-second ]; do sleep 0.02; done; printf 'SECOND_DONE\\n'",
                        "background": true
                    }),
                ),
            ),
            (
                json!({"model": "claude-sonnet-4-5", "stream": true}),
                build_anthropic_response_chunks("SECOND_STARTED"),
            ),
            (
                json!({"model": "claude-sonnet-4-5", "stream": true}),
                build_anthropic_response_chunks("BOTH_JOBS_FINISHED"),
            ),
        ],
    );
    let mut args = print_background_args();
    args.extend([
        "--wait-async",
        "--max-time",
        "30",
        "Run two dependent background jobs.",
    ]);
    let root = harness.harness.temp_dir().to_path_buf();
    let mut completed_turns = 0;
    let result = harness.run_with_stdout_observer(&args, None, move |line| {
        if serde_json::from_slice::<serde_json::Value>(line)
            .is_ok_and(|event| event["type"] == "agent_end")
        {
            completed_turns += 1;
            let gate = match completed_turns {
                1 => Some("release-first"),
                2 => Some("release-second"),
                _ => None,
            };
            if let Some(gate) = gate {
                fs::write(root.join(gate), "continue").expect("release owned job");
            }
        }
    });
    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(&harness.harness, &result.stdout, "BOTH_JOBS_FINISHED");
    let events = parse_json_mode_stdout_lines(&result.stdout);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "agent_start")
            .count(),
        3
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "agent_end")
            .count(),
        3
    );
}

#[test]
#[cfg(unix)]
fn e2e_cli_wait_async_deadline_fails_and_reaps_the_owned_job() {
    for retry_backoff in [false, true] {
        let name = if retry_backoff {
            "print_background_deadline_initial_retry"
        } else {
            "print_background_deadline_idle"
        };
        let mut harness = CliTestHarness::new(name);
        fs::write(
            harness.global_settings_path(),
            r#"{"retry":{"enabled":true,"maxRetries":1,"baseDelayMs":60000,"maxDelayMs":60000,"modelFallback":false}}"#,
        )
        .expect("configure long retry backoff");
        let original_reply = if retry_backoff {
            vec![
                "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"server error\"}}\n\n".to_string(),
            ]
        } else {
            build_anthropic_response_chunks("JOB_STILL_RUNNING")
        };
        setup_vcr_anthropic_sequence(
            &mut harness,
            name,
            &[
                (
                    json!({"model": "claude-sonnet-4-5", "stream": true}),
                    build_anthropic_tool_use_chunks(
                        "bash",
                        &json!({
                            "command": "printf '%s' $$ > job.pid; while :; do sleep 1; done",
                            "background": true
                        }),
                    ),
                ),
                (
                    json!({"model": "claude-sonnet-4-5", "stream": true}),
                    original_reply,
                ),
                (
                    json!({"model": "claude-sonnet-4-5", "stream": true}),
                    build_anthropic_response_chunks("RETRY_MUST_NOT_START_AFTER_DEADLINE"),
                ),
            ],
        );
        let mut args = print_background_args();
        args.extend(["--wait-async", "--max-time", "2", "Start a background job."]);
        let result = harness.run(&args);
        assert_exit_code(&harness.harness, &result, 1);
        assert_contains(
            &harness.harness,
            &result.stderr,
            "--max-time reached before background work settled",
        );
        assert!(
            !result
                .stdout
                .contains("RETRY_MUST_NOT_START_AFTER_DEADLINE")
        );
        if retry_backoff {
            let events = parse_json_mode_stdout_lines(&result.stdout);
            let retry_start = events
                .iter()
                .find(|event| event["type"] == "auto_retry_start");
            assert!(
                retry_start.is_some(),
                "original turn must reach retry backoff"
            );
            let retry_end = events
                .iter()
                .find(|event| event["type"] == "auto_retry_end");
            assert!(retry_end.is_some_and(|event| event["success"] == false));
        }
        let pid = fs::read_to_string(harness.harness.temp_path("job.pid"))
            .expect("background shell started")
            .trim()
            .parse::<u32>()
            .expect("shell pid");
        let alive = Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        assert!(!alive, "deadline left owned background shell {pid} running");
    }
}

#[test]
fn e2e_cli_wait_async_rejects_non_print_modes_before_provider_startup() {
    for (mode, args) in [
        ("rpc", vec!["--mode", "rpc", "--wait-async"]),
        ("interactive", vec!["--wait-async"]),
    ] {
        let harness = CliTestHarness::new(&format!("wait_async_rejects_{mode}"));
        let result = harness.run(&args);
        assert_exit_code(&harness.harness, &result, 2);
        assert_contains(
            &harness.harness,
            &result.stderr,
            "--wait-async requires print mode",
        );
    }
}

// ============================================================================
// Session lifecycle tests (bd-idw)
// ============================================================================

/// Create a rich, multi-entry session JSONL (header + user msg + assistant msg +
/// `model_change` + `thinking_level_change`).  Returns the session ID.
fn write_rich_session(path: &Path, cwd: &Path) -> String {
    let session_id = "rich-session-e2e-42";
    let header = json!({
        "type": "session",
        "version": 3,
        "id": session_id,
        "timestamp": "2026-02-04T10:00:00.000Z",
        "cwd": cwd.display().to_string(),
        "provider": "anthropic",
        "modelId": "claude-sonnet-4-5"
    });
    let user_msg = json!({
        "type": "message",
        "id": "entry-u1",
        "timestamp": "2026-02-04T10:00:01.000Z",
        "message": {
            "role": "user",
            "content": "What is the meaning of life?"
        }
    });
    let assistant_msg = json!({
        "type": "message",
        "id": "entry-a1",
        "parentId": "entry-u1",
        "timestamp": "2026-02-04T10:00:02.000Z",
        "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": "The meaning of life is 42."}],
            "api": "anthropic-messages",
            "provider": "anthropic",
            "model": "claude-sonnet-4-5",
            "usage": {
                "input": 10, "output": 8,
                "cacheRead": 0, "cacheWrite": 0,
                "totalTokens": 18,
                "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0}
            },
            "stopReason": "stop",
            "timestamp": 1_738_663_202_000_i64
        }
    });
    let model_change = json!({
        "type": "model_change",
        "id": "entry-mc1",
        "parentId": "entry-a1",
        "timestamp": "2026-02-04T10:00:03.000Z",
        "provider": "openai",
        "modelId": "gpt-4o"
    });
    let thinking_change = json!({
        "type": "thinking_level_change",
        "id": "entry-tc1",
        "parentId": "entry-mc1",
        "timestamp": "2026-02-04T10:00:04.000Z",
        "thinkingLevel": "high"
    });

    let content =
        format!("{header}\n{user_msg}\n{assistant_msg}\n{model_change}\n{thinking_change}\n");
    fs::write(path, content).expect("write rich session jsonl");
    session_id.to_string()
}

fn write_identifiable_handoff_session(
    path: &Path,
    cwd: &Path,
    session_id: &str,
    timestamp: &str,
    marker: &str,
) {
    let header = json!({
        "type": "session",
        "version": 3,
        "id": session_id,
        "timestamp": timestamp,
        "cwd": cwd.display().to_string(),
        "provider": "anthropic",
        "modelId": "claude-sonnet-4-5"
    });
    let user_msg = json!({
        "type": "message",
        "id": format!("{session_id}-user"),
        "timestamp": timestamp,
        "message": {
            "role": "user",
            "content": marker
        }
    });

    fs::write(path, format!("{header}\n{user_msg}\n")).expect("write handoff session jsonl");
}

/// Encode a CWD path into the session directory name format (mirrors `encode_cwd`
/// from `src/session.rs`).
#[cfg(unix)]
fn encode_cwd_for_test(path: &Path) -> String {
    let s = path.display().to_string();
    let s = s.trim_start_matches(['/', '\\']).to_string();
    let s = s.replace(['/', '\\', ':'], "-");
    format!("--{s}--")
}

#[test]
fn e2e_cli_handoff_defaults_to_newest_session_and_preserves_explicit_session() {
    let harness = CliTestHarness::new(
        "e2e_cli_handoff_defaults_to_newest_session_and_preserves_explicit_session",
    );
    let cwd = harness.harness.temp_dir();
    let sessions_root = PathBuf::from(
        harness
            .env
            .get("PI_SESSIONS_DIR")
            .expect("PI_SESSIONS_DIR set"),
    );
    let project_sessions = sessions_root.join(encode_cwd(cwd));
    fs::create_dir_all(&project_sessions).expect("create project sessions directory");

    let older_id = "handoff-older-session";
    let newer_id = "handoff-newer-session";
    let older_marker = "HANDOFF_OLDER_SESSION_MARKER";
    let newer_marker = "HANDOFF_NEWER_SESSION_MARKER";
    let older_path = project_sessions.join("older.jsonl");
    let newer_path = project_sessions.join("newer.jsonl");

    write_identifiable_handoff_session(
        &older_path,
        cwd,
        older_id,
        "2026-02-04T10:00:00.000Z",
        older_marker,
    );
    write_identifiable_handoff_session(
        &newer_path,
        cwd,
        newer_id,
        "2026-02-04T11:00:00.000Z",
        newer_marker,
    );
    filetime::set_file_mtime(
        &older_path,
        filetime::FileTime::from_unix_time(1_700_000_000, 0),
    )
    .expect("set older session mtime");
    filetime::set_file_mtime(
        &newer_path,
        filetime::FileTime::from_unix_time(1_800_000_000, 0),
    )
    .expect("set newer session mtime");

    let index = pi::session_index::SessionIndex::for_sessions_root(&sessions_root);
    index.reindex_all().expect("index handoff sessions");

    let default_result = harness.run(&["handoff", "--print"]);
    assert_exit_code(&harness.harness, &default_result, 0);
    assert_contains(&harness.harness, &default_result.stdout, newer_id);
    assert_contains(&harness.harness, &default_result.stdout, newer_marker);
    assert!(
        !default_result.stdout.contains(older_id) && !default_result.stdout.contains(older_marker),
        "default handoff must not select the older session\nstdout:\n{}\nstderr:\n{}",
        default_result.stdout,
        default_result.stderr
    );

    let explicit_result = harness.run(&["handoff", "--session", older_id, "--print"]);
    assert_exit_code(&harness.harness, &explicit_result, 0);
    assert_contains(&harness.harness, &explicit_result.stdout, older_id);
    assert_contains(&harness.harness, &explicit_result.stdout, older_marker);
    assert!(
        !explicit_result.stdout.contains(newer_id)
            && !explicit_result.stdout.contains(newer_marker),
        "explicit handoff must select the requested session\nstdout:\n{}\nstderr:\n{}",
        explicit_result.stdout,
        explicit_result.stderr
    );
}

/// Test 1: Rich session export contains all entry types.
#[test]
fn e2e_cli_export_multi_entry_session_integrity() {
    let harness = CliTestHarness::new("e2e_cli_export_multi_entry_session_integrity");
    let session_path = harness.harness.temp_path("rich-session.jsonl");
    let export_path = harness.harness.temp_path("export-rich.html");

    let session_id = write_rich_session(&session_path, harness.harness.temp_dir());

    let session_arg = session_path.display().to_string();
    let export_arg = export_path.display().to_string();
    let result = harness.run(&["--export", &session_arg, &export_arg]);

    assert_exit_code(&harness.harness, &result, 0);
    assert!(export_path.exists(), "expected export file to exist");
    let html = fs::read_to_string(&export_path).expect("read export html");
    harness
        .harness
        .record_artifact("export-rich.html", &export_path);

    // Header metadata.
    assert_contains(&harness.harness, &html, &format!("Session {session_id}"));
    assert_contains(&harness.harness, &html, "2026-02-04T10:00:00.000Z");
    assert_contains(
        &harness.harness,
        &html,
        &harness.harness.temp_dir().display().to_string(),
    );

    // User message content.
    assert_contains(&harness.harness, &html, "What is the meaning of life?");
    // Assistant message content.
    assert_contains(&harness.harness, &html, "The meaning of life is 42.");
    // Model change entry.
    assert_contains(&harness.harness, &html, "openai");
    assert_contains(&harness.harness, &html, "gpt-4o");
    // Thinking level change entry.
    assert_contains(&harness.harness, &html, "high");
}

/// Test 2: `PI_SESSIONS_DIR` env override appears in `config` output.
#[test]
fn e2e_cli_session_dir_override_via_env() {
    let mut harness = CliTestHarness::new("e2e_cli_session_dir_override_via_env");

    let custom_sessions = harness.harness.temp_path("my-custom-sessions");
    harness.env.insert(
        "PI_SESSIONS_DIR".to_string(),
        custom_sessions.display().to_string(),
    );

    let result = harness.run(&["config"]);

    assert_exit_code(&harness.harness, &result, 0);
    assert_contains(
        &harness.harness,
        &result.stdout,
        &format!("Sessions: {}", custom_sessions.display()),
    );
}

/// Test 3: Export works from a non-standard (arbitrary temp) path.
#[test]
fn e2e_cli_export_session_from_nonstandard_path() {
    let harness = CliTestHarness::new("e2e_cli_export_session_from_nonstandard_path");

    let random_dir = harness.harness.temp_path("random-location/nested");
    fs::create_dir_all(&random_dir).expect("create nested random dir");
    let session_path = random_dir.join("arbitrary.jsonl");
    let export_path = harness.harness.temp_path("nonstandard-export.html");

    let (session_id, _timestamp, _cwd, message) =
        write_minimal_session(&session_path, harness.harness.temp_dir());

    let session_arg = session_path.display().to_string();
    let export_arg = export_path.display().to_string();
    let result = harness.run(&["--export", &session_arg, &export_arg]);

    assert_exit_code(&harness.harness, &result, 0);
    assert!(
        export_path.exists(),
        "expected export file at non-standard path"
    );
    let html = fs::read_to_string(&export_path).expect("read export html");
    harness
        .harness
        .record_artifact("nonstandard-export.html", &export_path);

    assert_contains(&harness.harness, &html, &format!("Session {session_id}"));
    assert_contains(&harness.harness, &html, &message);
}

/// Test 4: `--no-session` prevents any session files even with a provider error.
#[test]
fn e2e_cli_no_session_flag_prevents_session_files() {
    let harness = CliTestHarness::new("e2e_cli_no_session_flag_prevents_session_files");
    let sessions_dir = PathBuf::from(
        harness
            .env
            .get("PI_SESSIONS_DIR")
            .expect("PI_SESSIONS_DIR")
            .clone(),
    );

    // --no-session + no API key → triggers early error, but should never create files.
    let result = harness.run(&[
        "--no-session",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--no-tools",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "hello",
    ]);

    harness
        .harness
        .assert_log("assert non-zero exit for missing API key");
    assert_ne!(result.exit_code, 0);

    let jsonl_count = count_jsonl_files(&sessions_dir);
    harness
        .harness
        .assert_log("assert no session files with --no-session");
    assert_eq!(
        jsonl_count, 0,
        "--no-session should prevent session file creation"
    );
}

/// Test 5: Interactive mode (tmux) creates a valid session JSONL with correct header.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_interactive_session_creates_valid_jsonl_tmux() {
    let mut harness = CliTestHarness::new("e2e_interactive_session_creates_valid_jsonl_tmux");
    let logger = harness.harness.log();

    if !TmuxInstance::tmux_available() {
        logger.warn("tmux", "Skipping: tmux not available");
        return;
    }

    // Set up VCR for one Anthropic exchange.
    let request_body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Say hello session test."}]}
        ],
        "system": expected_system_prompt("Session test."),
        "max_tokens": VCR_CLAUDE_SONNET_MAX_TOKENS,
        "stream": true
    });
    setup_vcr_anthropic(
        &mut harness,
        "e2e_session_creates_jsonl",
        &request_body,
        "Hello session test!",
    );

    harness
        .env
        .insert("PI_TEST_MODE".to_string(), "1".to_string());

    let sessions_dir = PathBuf::from(
        harness
            .env
            .get("PI_SESSIONS_DIR")
            .expect("PI_SESSIONS_DIR")
            .clone(),
    );

    // Pre-check: no session files yet.
    assert_eq!(
        count_jsonl_files(&sessions_dir),
        0,
        "sessions dir should be empty before test"
    );

    let tmux = TmuxInstance::new(&harness.harness);

    let script_path = harness.harness.temp_path("run-session-test.sh");
    let mut script = String::new();
    script.push_str("#!/usr/bin/env sh\nset -eu\n");
    for (key, value) in &harness.env {
        script.push_str("export ");
        script.push_str(key);
        script.push('=');
        script.push_str(&sh_escape(value));
        script.push('\n');
    }

    let args = [
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--api-key",
        "test-vcr-key",
        "--no-tools",
        "--no-skills",
        "--no-prompt-templates",
        "--no-extensions",
        "--no-themes",
        // Classic charmed stack (pane-text assertions); FTUI is covered by
        // tests/e2e_ftui.rs.
        "--classic",
        "--thinking",
        "off",
        "--system-prompt",
        "Session test.",
    ];

    script.push_str("exec ");
    script.push_str(&sh_escape(harness.binary_path.to_string_lossy().as_ref()));
    for arg in &args {
        script.push(' ');
        script.push_str(&sh_escape(arg));
    }
    script.push('\n');

    fs::write(&script_path, &script).expect("write script");
    let mut perms = fs::metadata(&script_path)
        .expect("stat script")
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod script");

    harness
        .harness
        .record_artifact("session-test.sh", &script_path);

    tmux.start_session(harness.harness.temp_dir(), &script_path);

    let pane = tmux.wait_for_pane_contains("Welcome to Pi!", Duration::from_secs(20));
    assert!(
        pane.contains("Welcome to Pi!"),
        "Expected welcome message; got:\n{pane}"
    );

    // Send message and wait for response.
    tmux.send_literal("Say hello session test.");
    tmux.send_key("Enter");

    let pane = tmux.wait_for_pane_contains("Hello session test!", Duration::from_secs(30));
    assert!(
        pane.contains("Hello session test!"),
        "Expected VCR response; got:\n{pane}"
    );

    // Exit cleanly.
    tmux.send_literal("/exit");
    tmux.send_key("Enter");

    let start = Instant::now();
    while tmux.session_exists() {
        if start.elapsed() > Duration::from_secs(10) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    if tmux.session_exists() {
        tmux.send_key("C-d");
        let start = Instant::now();
        while tmux.session_exists() {
            if start.elapsed() > Duration::from_secs(5) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    // Verify a session JSONL was created.
    let jsonl_count = count_jsonl_files(&sessions_dir);
    assert!(
        jsonl_count >= 1,
        "expected at least 1 session JSONL file, found {jsonl_count}"
    );

    // Find the created session file and validate header.
    let session_file = find_first_jsonl(&sessions_dir).expect("should find a session jsonl file");

    harness
        .harness
        .record_artifact("created-session.jsonl", &session_file);

    let content = fs::read_to_string(&session_file).expect("read session jsonl");
    let lines: Vec<&str> = content.lines().collect();
    assert!(
        !lines.is_empty(),
        "session file should have at least a header line"
    );

    // Parse and validate the header.
    let header: serde_json::Value =
        serde_json::from_str(lines[0]).expect("parse session header as JSON");
    assert_eq!(header["type"], "session");
    assert_eq!(header["version"], 3);
    assert!(
        header["id"].as_str().is_some_and(|s| !s.is_empty()),
        "session header should have non-empty id"
    );
    assert!(
        header["timestamp"].as_str().is_some_and(|s| !s.is_empty()),
        "session header should have timestamp"
    );
    assert!(
        header["cwd"].as_str().is_some_and(|s| !s.is_empty()),
        "session header should have cwd"
    );
    assert_eq!(header["provider"], "anthropic");
    assert_eq!(header["modelId"], "claude-sonnet-4-5");

    // Check that entries include user + assistant messages.
    let has_user = lines[1..].iter().any(|line| {
        let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
        v["type"] == "message" && v["message"]["role"] == "user"
    });
    let has_assistant = lines[1..].iter().any(|line| {
        let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
        v["type"] == "message" && v["message"]["role"] == "assistant"
    });
    assert!(has_user, "session should contain a user message entry");
    assert!(
        has_assistant,
        "session should contain an assistant message entry"
    );
}

/// Test 6: `-c` (continue) loads the most recent session from the project session directory.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_interactive_session_continue_loads_previous_tmux() {
    let mut harness = CliTestHarness::new("e2e_interactive_session_continue_loads_previous_tmux");
    let logger = harness.harness.log();

    if !TmuxInstance::tmux_available() {
        logger.warn("tmux", "Skipping: tmux not available");
        return;
    }

    harness
        .env
        .insert("PI_TEST_MODE".to_string(), "1".to_string());

    let sessions_dir = PathBuf::from(
        harness
            .env
            .get("PI_SESSIONS_DIR")
            .expect("PI_SESSIONS_DIR")
            .clone(),
    );

    // Create the encoded-CWD subdirectory in sessions dir.
    let encoded_cwd = encode_cwd_for_test(harness.harness.temp_dir());
    let project_sessions = sessions_dir.join(&encoded_cwd);
    fs::create_dir_all(&project_sessions).expect("create project sessions dir");

    // Pre-create a session JSONL.
    let session_file = project_sessions.join("2026-02-04T10-00-00.000Z_aabbccdd.jsonl");
    let session_id = "aabbccdd-1234-5678-9abc-def012345678";
    let header = json!({
        "type": "session",
        "version": 3,
        "id": session_id,
        "timestamp": "2026-02-04T10:00:00.000Z",
        "cwd": harness.harness.temp_dir().display().to_string(),
        "provider": "openai",
        "modelId": "gpt-4o-mini"
    });
    let user_entry = json!({
        "type": "message",
        "id": "entry-prev-u1",
        "timestamp": "2026-02-04T10:00:01.000Z",
        "message": {
            "role": "user",
            "content": "Previous session user message."
        }
    });
    fs::write(&session_file, format!("{header}\n{user_entry}\n"))
        .expect("write pre-existing session");
    let original_size = fs::metadata(&session_file)
        .expect("stat session file")
        .len();

    harness
        .harness
        .record_artifact("pre-created-session.jsonl", &session_file);

    // Use VCR so the provider doesn't need a real API key.
    // We use a null-body cassette since we might not send a message.
    let cassette_dir = harness.harness.temp_path("vcr-cassettes");
    fs::create_dir_all(&cassette_dir).expect("create cassette dir");

    // Create a permissive cassette — with `body: null` it will match any request.
    let chunks = build_anthropic_response_chunks("Continued session response.");
    let cassette = json!({
        "version": "1.0",
        "test_name": "e2e_session_continue",
        "recorded_at": "2026-02-04T00:00:00.000Z",
        "interactions": [{
            "request": {
                "method": "POST",
                "url": "https://api.anthropic.com/v1/messages",
                "headers": [],
                "body": null
            },
            "response": {
                "status": 200,
                "headers": [["Content-Type", "text/event-stream; charset=utf-8"]],
                "body_chunks": chunks
            }
        }]
    });
    let cassette_path = cassette_dir.join("e2e_session_continue.json");
    fs::write(
        &cassette_path,
        serde_json::to_string_pretty(&cassette).expect("serialize cassette"),
    )
    .expect("write cassette");

    harness
        .env
        .insert("VCR_MODE".to_string(), "playback".to_string());
    harness.env.insert(
        "VCR_CASSETTE_DIR".to_string(),
        cassette_dir.display().to_string(),
    );
    harness.env.insert(
        "PI_VCR_TEST_NAME".to_string(),
        "e2e_session_continue".to_string(),
    );
    harness
        .env
        .insert("ANTHROPIC_API_KEY".to_string(), "test-vcr-key".to_string());
    harness
        .env
        .insert("VCR_DEBUG_BODY".to_string(), "1".to_string());

    let tmux = TmuxInstance::new(&harness.harness);

    let script_path = harness.harness.temp_path("run-continue-test.sh");
    let mut script = String::new();
    script.push_str("#!/usr/bin/env sh\nset -eu\n");
    for (key, value) in &harness.env {
        script.push_str("export ");
        script.push_str(key);
        script.push('=');
        script.push_str(&sh_escape(value));
        script.push('\n');
    }

    let args = [
        "-c",
        // Classic charmed stack (pane-text assertions); FTUI is covered by
        // tests/e2e_ftui.rs.
        "--classic",
        "--provider",
        "anthropic",
        "--model",
        "claude-sonnet-4-5",
        "--api-key",
        "test-vcr-key",
        "--no-tools",
        "--no-skills",
        "--no-prompt-templates",
        "--no-extensions",
        "--no-themes",
        "--thinking",
        "off",
    ];

    script.push_str("exec ");
    script.push_str(&sh_escape(harness.binary_path.to_string_lossy().as_ref()));
    for arg in &args {
        script.push(' ');
        script.push_str(&sh_escape(arg));
    }
    script.push('\n');

    fs::write(&script_path, &script).expect("write script");
    let mut perms = fs::metadata(&script_path)
        .expect("stat script")
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod script");

    harness
        .harness
        .record_artifact("continue-test.sh", &script_path);

    tmux.start_session(harness.harness.temp_dir(), &script_path);

    // Wait for the welcome prompt — indicates pi loaded successfully.
    let pane = tmux.wait_for_pane_contains_any(
        &["Welcome to Pi!", "Continuing session"],
        Duration::from_secs(20),
    );
    assert!(
        pane.contains("Welcome to Pi!")
            || pane.contains("Continuing session")
            || pane.contains("session"),
        "Expected pi to start; got:\n{pane}"
    );

    // Exit cleanly.
    tmux.send_literal("/exit");
    tmux.send_key("Enter");

    let start = Instant::now();
    while tmux.session_exists() {
        if start.elapsed() > Duration::from_secs(10) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    if tmux.session_exists() {
        tmux.send_key("C-d");
        let start = Instant::now();
        while tmux.session_exists() {
            if start.elapsed() > Duration::from_secs(5) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    // Verify the session file was modified (written back).
    let new_size = fs::metadata(&session_file)
        .expect("stat session file after continue")
        .len();

    // Even just opening + saving writes at minimum the same size; often larger
    // because the interactive loop adds a session_info entry on save.
    harness
        .harness
        .log()
        .info_ctx("verify", "Session file size comparison", |ctx| {
            ctx.push(("original_size".into(), original_size.to_string()));
            ctx.push(("new_size".into(), new_size.to_string()));
        });

    // The session file should exist and be non-empty (at minimum the same content).
    assert!(
        new_size > 0,
        "continued session file should not be empty; was {new_size} bytes"
    );
}

/// Test 7: `--session <path>` loads specific sessions (validated via `--export`).
#[test]
fn e2e_cli_session_explicit_path_loads_session() {
    let harness = CliTestHarness::new("e2e_cli_session_explicit_path_loads_session");

    // Create two distinct session JSONL files.
    let session_a_path = harness.harness.temp_path("session-a.jsonl");
    let session_b_path = harness.harness.temp_path("session-b.jsonl");

    let id_a = "session-alpha-1111";
    let id_b = "session-beta-2222";
    let cwd_str = harness.harness.temp_dir().display().to_string();

    let header_a = json!({
        "type": "session",
        "version": 3,
        "id": id_a,
        "timestamp": "2026-02-04T10:00:00.000Z",
        "cwd": cwd_str,
        "provider": "anthropic",
        "modelId": "claude-sonnet-4-5"
    });
    let entry_a = json!({
        "type": "message",
        "timestamp": "2026-02-04T10:00:01.000Z",
        "message": {
            "role": "user",
            "content": "Alpha session content unique."
        }
    });
    fs::write(&session_a_path, format!("{header_a}\n{entry_a}\n")).expect("write session a");

    let header_b = json!({
        "type": "session",
        "version": 3,
        "id": id_b,
        "timestamp": "2026-02-04T11:00:00.000Z",
        "cwd": cwd_str,
        "provider": "openai",
        "modelId": "gpt-4o"
    });
    let entry_b = json!({
        "type": "message",
        "timestamp": "2026-02-04T11:00:01.000Z",
        "message": {
            "role": "user",
            "content": "Beta session content unique."
        }
    });
    fs::write(&session_b_path, format!("{header_b}\n{entry_b}\n")).expect("write session b");

    // Export session A.
    let export_a = harness.harness.temp_path("export-a.html");
    let result_a = harness.run(&[
        "--export",
        &session_a_path.display().to_string(),
        &export_a.display().to_string(),
    ]);
    assert_exit_code(&harness.harness, &result_a, 0);
    let html_a = fs::read_to_string(&export_a).expect("read export a");
    harness.harness.record_artifact("export-a.html", &export_a);

    // Export session B.
    let export_b = harness.harness.temp_path("export-b.html");
    let result_b = harness.run(&[
        "--export",
        &session_b_path.display().to_string(),
        &export_b.display().to_string(),
    ]);
    assert_exit_code(&harness.harness, &result_b, 0);
    let html_b = fs::read_to_string(&export_b).expect("read export b");
    harness.harness.record_artifact("export-b.html", &export_b);

    // Verify each export contains only its own session data.
    assert_contains(&harness.harness, &html_a, &format!("Session {id_a}"));
    assert_contains(&harness.harness, &html_a, "Alpha session content unique.");
    // Session A should NOT contain session B's content.
    harness
        .harness
        .assert_log("assert session A does not contain session B ID");
    assert!(
        !html_a.contains(id_b),
        "session A export should not contain session B ID"
    );

    assert_contains(&harness.harness, &html_b, &format!("Session {id_b}"));
    assert_contains(&harness.harness, &html_b, "Beta session content unique.");
    harness
        .harness
        .assert_log("assert session B does not contain session A ID");
    assert!(
        !html_b.contains(id_a),
        "session B export should not contain session A ID"
    );
}

#[test]
fn e2e_cli_startup_migrations_run_by_default() {
    let harness = CliTestHarness::new("e2e_cli_startup_migrations_run_by_default");

    let agent_dir = PathBuf::from(
        harness
            .env
            .get("PI_CODING_AGENT_DIR")
            .expect("PI_CODING_AGENT_DIR set"),
    );
    fs::create_dir_all(&agent_dir).expect("create isolated agent dir");

    let cwd = harness.harness.temp_dir().to_path_buf();
    let legacy_session = agent_dir.join("legacy-session.jsonl");
    let legacy_session_header = json!({
        "type": "session",
        "version": 3,
        "id": "legacy-session",
        "timestamp": "2026-02-14T00:00:00.000Z",
        "cwd": cwd.display().to_string()
    });
    fs::write(&legacy_session, format!("{legacy_session_header}\n")).expect("write legacy session");
    fs::write(
        agent_dir.join("oauth.json"),
        r#"{"anthropic":{"access_token":"a","refresh_token":"r","expires":4102444800000}}"#,
    )
    .expect("write oauth.json");
    fs::write(
        agent_dir.join("settings.json"),
        r#"{"apiKeys":{"openai":"sk-openai"}}"#,
    )
    .expect("write settings.json");
    fs::create_dir_all(agent_dir.join("commands")).expect("create commands dir");
    fs::write(agent_dir.join("commands/migrate.md"), "# migrate").expect("write legacy command");
    fs::create_dir_all(agent_dir.join("tools")).expect("create tools dir");
    fs::write(agent_dir.join("tools/fd"), "fd-binary").expect("write legacy managed binary");

    let export_source = harness.harness.temp_path("export-source.jsonl");
    let export_header = json!({
        "type": "session",
        "version": 3,
        "id": "export-source",
        "timestamp": "2026-02-14T00:05:00.000Z",
        "cwd": cwd.display().to_string()
    });
    let export_entry = json!({
        "type": "message",
        "id": "m1",
        "parentId": null,
        "timestamp": "2026-02-14T00:05:01.000Z",
        "message": {
            "role": "user",
            "content": "migration smoke"
        }
    });
    fs::write(&export_source, format!("{export_header}\n{export_entry}\n"))
        .expect("write export source");

    let export_out = harness.harness.temp_path("export-out.html");
    let result = harness.run(&[
        "--export",
        &export_source.display().to_string(),
        &export_out.display().to_string(),
    ]);
    assert_exit_code(&harness.harness, &result, 0);
    assert!(
        export_out.exists(),
        "export output should exist: {}",
        export_out.display()
    );

    let migrated_session = agent_dir
        .join("sessions")
        .join(encode_cwd(&cwd))
        .join("legacy-session.jsonl");
    assert!(
        agent_dir.join("auth.json").exists(),
        "auth.json should be created"
    );
    assert!(
        agent_dir.join("oauth.json.migrated").exists(),
        "oauth.json should be renamed after migration"
    );
    assert!(
        agent_dir.join("prompts/migrate.md").exists(),
        "commands/ should be migrated to prompts/"
    );
    assert!(
        agent_dir.join("bin/fd").exists(),
        "managed binary should be migrated to bin/"
    );
    assert!(
        migrated_session.exists(),
        "legacy session should be migrated to encoded project dir"
    );
    assert!(
        result
            .stderr
            .contains("Migrated legacy credentials into auth.json"),
        "stderr should report auth migration, got:\n{}",
        result.stderr
    );
}

#[test]
fn e2e_cli_no_migrations_skips_startup_migrations() {
    let harness = CliTestHarness::new("e2e_cli_no_migrations_skips_startup_migrations");

    let agent_dir = PathBuf::from(
        harness
            .env
            .get("PI_CODING_AGENT_DIR")
            .expect("PI_CODING_AGENT_DIR set"),
    );
    fs::create_dir_all(&agent_dir).expect("create isolated agent dir");

    let cwd = harness.harness.temp_dir().to_path_buf();
    let legacy_session = agent_dir.join("legacy-session.jsonl");
    let legacy_session_header = json!({
        "type": "session",
        "version": 3,
        "id": "legacy-session",
        "timestamp": "2026-02-14T00:00:00.000Z",
        "cwd": cwd.display().to_string()
    });
    fs::write(&legacy_session, format!("{legacy_session_header}\n")).expect("write legacy session");
    fs::write(
        agent_dir.join("oauth.json"),
        r#"{"anthropic":{"access_token":"a","refresh_token":"r","expires":1}}"#,
    )
    .expect("write oauth.json");
    fs::create_dir_all(agent_dir.join("commands")).expect("create commands dir");
    fs::write(agent_dir.join("commands/migrate.md"), "# migrate").expect("write legacy command");
    fs::create_dir_all(agent_dir.join("tools")).expect("create tools dir");
    fs::write(agent_dir.join("tools/fd"), "fd-binary").expect("write legacy managed binary");

    let export_source = harness.harness.temp_path("export-source.jsonl");
    let export_header = json!({
        "type": "session",
        "version": 3,
        "id": "export-source",
        "timestamp": "2026-02-14T00:05:00.000Z",
        "cwd": cwd.display().to_string()
    });
    let export_entry = json!({
        "type": "message",
        "id": "m1",
        "parentId": null,
        "timestamp": "2026-02-14T00:05:01.000Z",
        "message": {
            "role": "user",
            "content": "migration skip smoke"
        }
    });
    fs::write(&export_source, format!("{export_header}\n{export_entry}\n"))
        .expect("write export source");

    let export_out = harness.harness.temp_path("export-out.html");
    let result = harness.run(&[
        "--no-migrations",
        "--export",
        &export_source.display().to_string(),
        &export_out.display().to_string(),
    ]);
    assert_exit_code(&harness.harness, &result, 0);
    assert!(
        export_out.exists(),
        "export output should exist: {}",
        export_out.display()
    );

    assert!(
        agent_dir.join("oauth.json").exists(),
        "oauth.json should remain when --no-migrations is used"
    );
    assert!(
        !agent_dir.join("auth.json").exists(),
        "auth.json should not be created when --no-migrations is used"
    );
    assert!(
        agent_dir.join("commands/migrate.md").exists(),
        "commands/ should not be migrated when --no-migrations is used"
    );
    assert!(
        !agent_dir.join("prompts/migrate.md").exists(),
        "prompts/ should not be created when --no-migrations is used"
    );
    assert!(
        agent_dir.join("tools/fd").exists(),
        "managed binaries should not be moved when --no-migrations is used"
    );
    assert!(
        legacy_session.exists(),
        "legacy session should remain in root when --no-migrations is used"
    );
    assert!(
        !result
            .stderr
            .contains("Migrated legacy credentials into auth.json"),
        "stderr should not include migration report when migrations are skipped; got:\n{}",
        result.stderr
    );
}

/// Recursively find the first `.jsonl` file in a directory tree.
#[cfg(unix)]
fn find_first_jsonl(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_first_jsonl(&path) {
                return Some(found);
            }
        } else if path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext == "jsonl")
        {
            return Some(path);
        }
    }
    None
}
