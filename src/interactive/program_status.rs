//! OSC 7501 status and authenticated OSC 7577 saved-session resume reports.
//! Resume commands contain the saved session, cwd and bounded launch policy;
//! original prompts, arbitrary launch arguments and credentials stay in Pi.

use base64::Engine as _;
use sha2::{Digest as _, Sha256};
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::OnceLock;

static CLI_RESUME_ARGS: OnceLock<Option<Vec<String>>> = OnceLock::new();

pub(super) fn configure_cli_resume(raw_args: &[String]) {
    let args = if std::env::var_os("OSC7577_TOKEN").is_some()
        && resume_environment_supported(std::env::vars_os().map(|(name, _)| name))
    {
        resume_launch_args(raw_args.to_vec())
    } else {
        None
    };
    // Freeze authority at the genuine CLI entry. Library hosts do not inherit
    // permission to advertise their executable merely by opening a Pi UI.
    let _ = CLI_RESUME_ARGS.set(args);
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TerminalStatus {
    #[default]
    Idle,
    Working,
    Permission,
    Question,
    Auth,
    Done,
    Error,
}

impl TerminalStatus {
    const fn report(self) -> &'static [u8] {
        match self {
            Self::Idle => b"\x1b]7501;app=pi:state=idle\x1b\\",
            Self::Working => b"\x1b]7501;app=pi:state=working\x1b\\",
            Self::Permission => b"\x1b]7501;app=pi:state=blocked:kind=permission\x1b\\",
            Self::Question => b"\x1b]7501;app=pi:state=blocked:kind=question\x1b\\",
            Self::Auth => b"\x1b]7501;app=pi:state=blocked:kind=auth\x1b\\",
            Self::Done => b"\x1b]7501;app=pi:state=done\x1b\\",
            Self::Error => b"\x1b]7501;app=pi:state=error\x1b\\",
        }
    }
}

#[derive(Default)]
pub struct ProgramStatus {
    /// Only live UI launchers enable terminal writes.
    enabled: bool,
    last: Option<TerminalStatus>,
    /// Retain a completed result across spinner ticks, resizes and redraws.
    pub resting: TerminalStatus,
}

impl ProgramStatus {
    pub fn start(&mut self) {
        self.enabled = io::stdout().is_terminal()
            && io::stdin().is_terminal()
            && std::env::var_os("TERM").is_none_or(|value| value != "dumb");
        self.refresh(None);
    }

    pub fn refresh(&mut self, foreground: Option<TerminalStatus>) {
        let Some(report) = self.transition(foreground) else {
            return;
        };
        if self.enabled {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(report).and_then(|()| stdout.flush());
        }
    }

    #[cfg(test)]
    pub const fn reported(&self) -> Option<TerminalStatus> {
        self.last
    }

    fn transition(&mut self, foreground: Option<TerminalStatus>) -> Option<&'static [u8]> {
        if foreground.is_some() {
            self.resting = TerminalStatus::Idle;
        }
        let status = foreground.unwrap_or(self.resting);
        (self.last.replace(status) != Some(status)).then(|| status.report())
    }
}

/// Resume authority belongs to the foreground UI, never to a tool or a frame.
/// There is deliberately no Drop cleanup: terminal loss, SIGHUP and SIGTERM
/// must retain the record. Only an explicit user quit calls user_quit.
#[derive(Default)]
pub struct ProgramResume {
    // Never derive Debug: the terminal's authentication token is private.
    token: Option<String>,
    executable: Option<String>,
    launch_args: Option<Vec<String>>,
    approval_mode: Option<crate::approval::ApprovalMode>,
    target: Option<ResumeTarget>,
    last: Option<ResumeTarget>,
    force: bool,
    stopped: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ResumeTarget {
    session_id: String,
    path: String,
    cwd: String,
}

impl ProgramResume {
    pub fn start(&mut self, classic: bool, inline: bool, mouse_disabled: bool) {
        if !io::stdout().is_terminal()
            || !io::stdin().is_terminal()
            || std::env::var_os("TERM").is_some_and(|value| value == "dumb")
        {
            return;
        }
        let Some(Some(launch_args)) = CLI_RESUME_ARGS.get() else {
            return;
        };
        self.token = std::env::var("OSC7577_TOKEN")
            .ok()
            .filter(|token| valid_resume_token(token));
        self.executable = std::env::current_exe()
            .ok()
            .filter(|path| path.is_absolute())
            .and_then(|path| path.into_os_string().into_string().ok());
        self.launch_args = Some(launch_args.clone());
        if let Some(args) = self.launch_args.as_mut() {
            if classic {
                args.push(String::from("--classic"));
            } else if inline {
                args.push(String::from("--inline"));
            }
            if mouse_disabled {
                args.push(String::from("--no-mouse-capture"));
            }
        }
        self.regained_terminal();
    }

    /// Retain the live policy, including changes made after CLI startup.
    /// Unknown authority retires any advertised command until the UI can
    /// supply its actual shared approval state again.
    pub fn set_approval_mode(&mut self, mode: Option<crate::approval::ApprovalMode>) {
        if self.approval_mode != mode {
            self.approval_mode = mode;
            self.force = true;
            self.emit();
        }
    }

    /// The path must come from an accepted persistence receipt, not a filename
    /// reservation or a pending first save. This method does no filesystem I/O.
    pub fn refresh(&mut self, session_id: &str, path: Option<&Path>, cwd: &Path) {
        if self.stopped {
            return;
        }
        if self.target.as_ref().is_some_and(|target| {
            target.session_id == session_id
                && path.and_then(Path::to_str) == Some(target.path.as_str())
                && cwd.to_str() == Some(target.cwd.as_str())
        }) {
            self.emit();
            return;
        }
        self.target = path.and_then(|path| {
            if !path.is_absolute() || !cwd.is_absolute() {
                return None;
            }
            let path = path.to_str()?;
            let cwd = cwd.to_str()?;
            if !valid_resume_text(path) || !valid_resume_text(cwd) {
                return None;
            }
            Some(ResumeTarget {
                session_id: session_id.to_string(),
                path: path.to_string(),
                cwd: cwd.to_string(),
            })
        });
        self.emit();
    }

    /// Retire the old command before a different session is presented.
    pub fn clear_session(&mut self) {
        self.target = None;
        self.emit();
    }

    pub fn user_quit(&mut self) {
        self.clear_session();
        self.stopped = true;
    }

    /// An editor or suspended foreground job may have replaced our record.
    /// Rebuild its timestamp and MAC instead of replaying saved wire bytes.
    pub fn regained_terminal(&mut self) {
        self.force = true;
        self.emit();
    }

    fn emit(&mut self) {
        if self.token.is_none() || self.stopped || (!self.force && self.target == self.last) {
            return;
        }
        let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
            return;
        };
        let mut stdout = io::stdout().lock();
        let _ = self.write_to(&mut stdout, std::process::id(), now.as_secs());
    }

    fn write_to(&mut self, output: &mut impl Write, pid: u32, time: u64) -> io::Result<()> {
        let Some(token) = self
            .token
            .as_deref()
            .filter(|token| valid_resume_token(token))
        else {
            return Ok(());
        };
        if self.stopped || pid == 0 || time == 0 {
            return Ok(());
        }
        let report = self.target.as_ref().and_then(|target| {
            let approval_mode = self.approval_mode?;
            let mut argv = vec![self.executable.as_deref()?];
            let mut launch_args = self.launch_args.as_ref()?.iter();
            while let Some(arg) = launch_args.next() {
                if arg == "--approval-mode" {
                    // CLI normalization always uses a separate value. Replace
                    // it, never emit duplicate/conflicting policy switches.
                    launch_args.next()?;
                } else {
                    argv.push(arg.as_str());
                }
            }
            argv.extend(["--approval-mode", approval_mode.as_str()]);
            argv.extend(["--session", target.path.as_str()]);
            resume_report(pid, time, &argv, Some(&target.cwd), token)
        });
        let accepted = report.as_ref().and(self.target.as_ref());
        if accepted == self.last.as_ref() && !self.force {
            return Ok(());
        }
        // No initial report for ephemeral or not-yet-saved sessions. An
        // unrepresentable replacement clears an existing record, so the
        // terminal can never silently restore the old session instead.
        let Some(report) = report.or_else(|| {
            self.last
                .as_ref()
                .map(|_| signed_resume_report(&format!("pid={pid}:time={time}:clear=1"), token))
        }) else {
            self.force = false;
            return Ok(());
        };
        output.write_all(report.as_bytes())?;
        output.flush()?;
        self.last = accepted.cloned();
        self.force = false;
        Ok(())
    }

    #[cfg(test)]
    pub fn target_session(&self) -> Option<&str> {
        self.target
            .as_ref()
            .map(|target| target.session_id.as_str())
    }

    #[cfg(test)]
    pub const fn approval_mode(&self) -> Option<crate::approval::ApprovalMode> {
        self.approval_mode
    }
}

/// Environment values cannot be included in the protocol. Refuse unknown
/// application overrides rather than silently restoring broader permissions
/// or resolving a different configuration/resource root. Values are never read.
fn resume_environment_supported(mut names: impl Iterator<Item = std::ffi::OsString>) -> bool {
    names.all(|name| {
        let Some(name) = name.to_str() else {
            return true;
        };
        // Windows resolves environment names case-insensitively.
        let name = name.to_ascii_uppercase();
        !name.starts_with("PI_") && !name.starts_with("PIJS_")
            || matches!(
                name.as_str(),
                // The saved session owns model selection; Clap serializes the
                // other restrictions, and start captures the actual UI mode.
                "PI_PROVIDER"
                    | "PI_MODEL"
                    | "PI_HTTP_REQUEST_TIMEOUT_SECS"
                    | "PI_NO_CONTEXT_FILES"
                    | "PI_HIDE_CWD_IN_PROMPT"
                    | "PI_NO_MOUSE_CAPTURE"
                    | "PI_HARDWARE_CURSOR"
            )
    })
}

/// Parse with the real CLI grammar, then serialize only reviewed fields.
/// Dropping --tools or --no-extensions could silently grant new capabilities.
/// New or unsupported launch options decline restoration until reviewed.
fn resume_launch_args(raw_args: Vec<String>) -> Option<Vec<String>> {
    use clap::{CommandFactory as _, parser::ValueSource};

    let parsed = crate::cli::parse_with_extension_flags(raw_args.clone()).ok()?;
    if !parsed.extension_flags.is_empty() || parsed.cli.command.is_some() {
        return None;
    }
    let command = crate::cli::Cli::command();
    let matches = command.clone().try_get_matches_from(raw_args).ok()?;
    for argument in command.get_arguments() {
        let id = argument.get_id().as_str();
        if matches!(
            matches.value_source(id),
            Some(ValueSource::CommandLine | ValueSource::EnvVariable)
        ) && !supported_resume_option(id)
        {
            return None;
        }
    }
    let cli = parsed.cli;
    let mut args = Vec::new();
    for (enabled, flag) in [
        (cli.no_tools, "--no-tools"),
        (cli.no_implicit_tools, "--no-implicit-tools"),
        (cli.no_extensions, "--no-extensions"),
        (cli.no_mcp, "--no-mcp"),
        (cli.no_skills, "--no-skills"),
        (cli.no_context_files, "--no-context-files"),
        (cli.no_prompt_templates, "--no-prompt-templates"),
        (cli.no_themes, "--no-themes"),
        (cli.no_migrations, "--no-migrations"),
        (cli.no_prewalk, "--no-prewalk"),
        (cli.plan_mode, "--plan-mode"),
        (cli.plan_yolo, "--plan-yolo"),
        (cli.hide_cwd_in_prompt, "--hide-cwd-in-prompt"),
    ] {
        if enabled {
            args.push(flag.to_string());
        }
    }
    if let Some(tools) = cli.tools.as_deref() {
        let names = tools
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .collect::<Vec<_>>();
        if !crate::tools::unknown_tool_names(&names).is_empty() {
            return None;
        }
        args.extend([String::from("--tools"), names.join(",")]);
    }
    append_resume_policy(&mut args, &cli)?;
    for (value, flag) in [
        (
            cli.request_timeout.as_ref().map(ToString::to_string),
            "--request-timeout",
        ),
        (
            cli.max_tool_iterations.as_ref().map(ToString::to_string),
            "--max-tool-iterations",
        ),
        (cli.max_time.as_ref().map(ToString::to_string), "--max-time"),
        (
            cli.warn_cost.as_ref().map(ToString::to_string),
            "--warn-cost",
        ),
        (cli.max_cost.as_ref().map(ToString::to_string), "--max-cost"),
    ] {
        if let Some(value) = value {
            args.extend([flag.to_string(), value]);
        }
    }
    Some(args)
}

fn append_resume_policy(args: &mut Vec<String>, cli: &crate::cli::Cli) -> Option<()> {
    for (value, flag, allowed) in [
        (
            cli.extension_policy.as_deref(),
            "--extension-policy",
            &["safe", "balanced", "standard", "permissive"][..],
        ),
        (
            cli.repair_policy.as_deref(),
            "--repair-policy",
            &["off", "suggest", "auto-safe", "auto-strict"][..],
        ),
        (
            if cli.yolo {
                Some("yolo")
            } else {
                cli.approval_mode.as_deref()
            },
            "--approval-mode",
            &["always-ask", "write", "yolo"][..],
        ),
        (
            cli.session_durability.as_deref(),
            "--session-durability",
            &["strict", "balanced", "throughput"][..],
        ),
    ] {
        if let Some(value) = value {
            let value = value.trim().to_ascii_lowercase();
            if !allowed.contains(&value.as_str()) {
                return None;
            }
            args.extend([flag.to_string(), value]);
        }
    }
    Some(())
}

fn supported_resume_option(id: &str) -> bool {
    matches!(
        id,
        // Session/provider/model selection is resolved in the saved session.
        // Positional prompts are already recorded and must never run again.
        "args"
            | "provider"
            | "model"
            | "thinking"
            | "continue"
            | "resume"
            | "session"
            | "session_workdir"
            | "classic"
            | "ftui"
            | "inline"
            | "no_mouse_capture"
            | "verbose"
            | "no_tools"
            | "tools"
            | "no_implicit_tools"
            | "no_extensions"
            | "no_mcp"
            | "no_skills"
            | "no_context_files"
            | "no_prompt_templates"
            | "no_themes"
            | "no_migrations"
            | "no_prewalk"
            | "plan_mode"
            | "plan_yolo"
            | "hide_cwd_in_prompt"
            | "extension_policy"
            | "repair_policy"
            | "approval_mode"
            | "yolo"
            | "session_durability"
            | "request_timeout"
            | "max_tool_iterations"
            | "max_time"
            | "warn_cost"
            | "max_cost"
    )
}

fn valid_resume_token(token: &str) -> bool {
    (22..=64).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_resume_text(text: &str) -> bool {
    !text
        .chars()
        .any(|ch| matches!(ch, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}'))
}

fn resume_report(
    pid: u32,
    time: u64,
    argv: &[&str],
    cwd: Option<&str>,
    token: &str,
) -> Option<String> {
    let executable = argv.first()?;
    if pid == 0
        || time == 0
        || argv.len() > 64
        || executable.is_empty()
        || (!Path::new(executable).is_absolute()
            && (executable.starts_with('-') || executable.contains(['/', '\\'])))
        || argv.iter().any(|arg| !valid_resume_text(arg))
        || cwd.is_some_and(|cwd| !Path::new(cwd).is_absolute() || !valid_resume_text(cwd))
    {
        return None;
    }
    let encoded = argv
        .iter()
        .map(|arg| base64::engine::general_purpose::STANDARD.encode(arg))
        .collect::<Vec<_>>()
        .join(",");
    let mut body = format!("pid={pid}:time={time}:argv={encoded}");
    if let Some(cwd) = cwd {
        body.push_str(":cwd=");
        body.push_str(&base64::engine::general_purpose::STANDARD.encode(cwd));
    }
    let report = signed_resume_report(&body, token);
    (report.len() <= 2048).then_some(report)
}

fn signed_resume_report(body: &str, token: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(body.as_bytes());
    hash.update(b":");
    hash.update(token.as_bytes());
    let mac = crate::package_manager::hex_encode(&hash.finalize());
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "abcdefghijklmnopqrstuvwxyz012345";

    fn target(id: &str, file: &str) -> ResumeTarget {
        let cwd = std::env::temp_dir();
        ResumeTarget {
            session_id: id.to_string(),
            path: cwd
                .join(file)
                .to_str()
                .expect("UTF-8 temp path")
                .to_string(),
            cwd: cwd.to_str().expect("UTF-8 temp path").to_string(),
        }
    }

    fn reporter() -> ProgramResume {
        ProgramResume {
            token: Some(TOKEN.to_string()),
            executable: Some(String::from("pi")),
            launch_args: Some(Vec::new()),
            approval_mode: Some(crate::approval::ApprovalMode::AlwaysAsk),
            target: Some(target("first", "first.jsonl")),
            ..ProgramResume::default()
        }
    }

    fn launch_args(args: &[&str]) -> Option<Vec<String>> {
        resume_launch_args(args.iter().map(|arg| (*arg).to_string()).collect())
    }

    #[test]
    fn embedded_reporter_requires_explicit_cli_launch_authority() {
        let mut embedded = ProgramResume {
            token: Some(TOKEN.to_string()),
            executable: Some(String::from("embedding-host")),
            approval_mode: Some(crate::approval::ApprovalMode::AlwaysAsk),
            target: Some(target("saved", "saved.jsonl")),
            ..ProgramResume::default()
        };
        let mut output = Vec::new();
        embedded.write_to(&mut output, 7, 123).unwrap();
        assert!(
            output.is_empty(),
            "a token and saved session do not authorize host relaunch"
        );
        assert!(embedded.last.is_none());
    }

    #[test]
    fn resume_preserves_launch_capability_restrictions_and_policy() {
        let args = launch_args(&[
            "pi",
            "--tools=read,grep",
            "--no-implicit-tools",
            "--no-extensions",
            "--no-mcp",
            "--no-skills",
            "--no-context-files",
            "--no-prompt-templates",
            "--no-themes",
            "--extension-policy=safe",
            "--repair-policy",
            "off",
            "--approval-mode",
            "always-ask",
            "--max-tool-iterations=8",
            "--max-cost=1.25",
            "--plan-mode",
            "--no-prewalk",
            "--session",
            "old.jsonl",
            "private initial prompt",
        ])
        .expect("reviewed launch policy");
        let reparsed = crate::cli::parse_with_extension_flags(
            std::iter::once(String::from("pi"))
                .chain(args.iter().cloned())
                .collect(),
        )
        .expect("generated flags use the real CLI grammar")
        .cli;
        assert_eq!(reparsed.tools.as_deref(), Some("read,grep"));
        assert!(reparsed.no_implicit_tools);
        assert!(reparsed.no_extensions);
        assert!(reparsed.no_mcp);
        assert!(reparsed.no_skills);
        assert!(reparsed.no_context_files);
        assert!(reparsed.no_prompt_templates);
        assert!(reparsed.no_themes);
        assert!(reparsed.plan_mode);
        assert!(reparsed.no_prewalk);
        assert_eq!(reparsed.extension_policy.as_deref(), Some("safe"));
        assert_eq!(reparsed.repair_policy.as_deref(), Some("off"));
        assert_eq!(reparsed.approval_mode.as_deref(), Some("always-ask"));
        assert_eq!(reparsed.max_tool_iterations, Some(8));
        assert_eq!(reparsed.max_cost, Some(1.25));
        assert!(!args.iter().any(|arg| arg.contains("private")));
        assert!(!args.iter().any(|arg| arg == "old.jsonl"));

        let alias = launch_args(&["pi", "--auto-approve", "--no-tools"])
            .expect("aliases preserve the parsed policy");
        assert!(alias.iter().any(|arg| arg == "--no-tools"));
        assert!(
            alias
                .windows(2)
                .any(|args| args == ["--approval-mode", "yolo"])
        );
    }

    #[test]
    fn resume_reissues_same_session_with_tightened_live_approval_policy() {
        use crate::approval::ApprovalMode;

        let mut resume = reporter();
        resume.launch_args = launch_args(&["pi", "--yolo", "--no-extensions"]);
        resume.approval_mode = Some(ApprovalMode::Yolo);
        let mut first = Vec::new();
        resume.write_to(&mut first, 7, 123).unwrap();
        let original_target = resume.last.clone();

        // Pause automatic terminal I/O so the public setter's next report can
        // be captured through the same writer used by production emission.
        let token = resume.token.take();
        resume.set_approval_mode(Some(ApprovalMode::AlwaysAsk));
        resume.token = token;
        let mut tightened = Vec::new();
        resume.write_to(&mut tightened, 7, 124).unwrap();
        assert!(
            !tightened.is_empty(),
            "policy changes must bypass target deduplication"
        );
        assert_eq!(resume.last, original_target);
        assert_ne!(first, tightened);
        let wire = String::from_utf8(tightened.clone()).unwrap();
        let encoded = wire
            .split(":argv=")
            .nth(1)
            .and_then(|rest| rest.split(":cwd=").next())
            .expect("encoded argument vector");
        let argv: Vec<String> = encoded
            .split(',')
            .filter_map(|part| {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(part)
                    .ok()?;
                String::from_utf8(bytes).ok() // ubs:ignore[rust.parsing.strict-utf8]
            })
            .collect();
        assert_eq!(
            argv.len(),
            encoded.split(',').count(),
            "every argv entry must decode as valid UTF-8 base64"
        );
        assert_eq!(
            argv.iter().filter(|arg| *arg == "--approval-mode").count(),
            1
        );
        let reparsed = crate::cli::parse_with_extension_flags(argv).unwrap().cli;
        assert_eq!(reparsed.approval_mode.as_deref(), Some("always-ask"));
        assert!(!reparsed.yolo);
        assert!(reparsed.no_extensions);
        resume.set_approval_mode(Some(ApprovalMode::AlwaysAsk));
        resume.write_to(&mut tightened, 7, 125).unwrap();
        assert_eq!(tightened, wire.as_bytes(), "unchanged policy stays silent");

        let token = resume.token.take();
        resume.set_approval_mode(None);
        resume.token = token;
        let mut cleared = Vec::new();
        resume.write_to(&mut cleared, 7, 126).unwrap();
        assert_eq!(
            cleared,
            signed_resume_report("pid=7:time=126:clear=1", TOKEN).as_bytes()
        );
        assert!(resume.last.is_none());
        cleared.clear();
        resume.write_to(&mut cleared, 7, 127).unwrap();
        assert!(
            cleared.is_empty(),
            "unknown current policy cannot reuse launch-time yolo"
        );
    }

    #[test]
    fn resume_declines_unreplayable_launch_overrides_without_exposing_values() {
        for args in [
            vec!["pi", "--api-key", "private-credential"],
            vec!["pi", "--system-prompt", "private-system-prompt"],
            vec!["pi", "--append-system-prompt", "private-file.md"],
            vec!["pi", "--mcp-config", "private-servers.json"],
            vec!["pi", "--extension", "private-extension.ts"],
            vec!["pi", "--skill", "private-skill.md"],
            vec!["pi", "--add-dir", "extra-root"],
            vec!["pi", "--smol", "private-provider/model"],
            vec!["pi", "--session-dir", "alternate-sessions"],
            vec!["pi", "--trust"],
            vec!["pi", "--unreviewed-extension-flag", "value"],
            vec!["pi", "--tools", "unregistered-extension-tool"],
            vec!["pi", "--extension-policy", "unknown-policy"],
        ] {
            assert!(launch_args(&args).is_none(), "{args:?}");
        }
        let mut resume = reporter();
        let mut output = Vec::new();
        resume.write_to(&mut output, 7, 123).unwrap();
        output.clear();
        resume.launch_args = None;
        resume.write_to(&mut output, 7, 124).unwrap();
        assert_eq!(
            output,
            signed_resume_report("pid=7:time=124:clear=1", TOKEN).as_bytes()
        );
        assert!(resume.last.is_none());
    }

    #[test]
    fn resume_declines_unrecorded_environment_policy_and_resource_overrides() {
        for variable in [
            "PI_EXTENSION_POLICY",
            "PI_REPAIR_POLICY",
            "PI_EXTENSION_HOOKS_FAIL_CLOSED",
            "PI_EXTENSION_ALLOW_DANGEROUS",
            "PI_EXTENSION_RISK_ENFORCE",
            "PI_CONFIG_PATH",
            "PI_MAX_TOOL_ITERATIONS",
            "PI_AGENT_DIR",
            "PIJS_UNKNOWN_FUTURE_OVERRIDE",
            "PI_UNKNOWN_FUTURE_POLICY",
            "pi_extension_policy",
            "PiJs_Unknown_Future_Override",
        ] {
            assert!(
                !resume_environment_supported(
                    ["PATH", "OSC7577_TOKEN", variable]
                        .into_iter()
                        .map(std::ffi::OsString::from)
                ),
                "{variable} must not silently disappear on restoration"
            );
        }
        assert!(resume_environment_supported(
            [
                "PATH",
                "OSC7577_TOKEN",
                "PI_PROVIDER",
                "PI_MODEL",
                "PI_HTTP_REQUEST_TIMEOUT_SECS",
                "PI_NO_CONTEXT_FILES",
                "PI_HIDE_CWD_IN_PROMPT",
                "PI_NO_MOUSE_CAPTURE",
                "PI_HARDWARE_CURSOR",
            ]
            .into_iter()
            .map(std::ffi::OsString::from)
        ));
    }

    #[test]
    fn resume_matches_the_protocols_published_sha256_examples() {
        // The spec's illustrative token is shorter than a real terminal token.
        // Test its published MAC vectors separately from admission validation.
        let token = "dummy-token-replace-me";
        assert_eq!(
            signed_resume_report("pid=74877:time=1795543200:clear=1", token),
            "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
        assert_eq!(
            resume_report(
                74877,
                1_795_543_200,
                &[
                    "nvim",
                    "-S",
                    "/home/user/.local/state/nvim/sessions/8f2c1d.vim",
                ],
                None,
                token,
            )
            .expect("published vector"),
            "\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\"
        );
    }

    #[test]
    fn resume_encodes_each_utf8_argument_without_shell_interpretation() {
        let argv = ["pi", "", "café 日本語", "space ; $(touch nope),:quote\""];
        let report = resume_report(7, 123, &argv, None, TOKEN).expect("valid report");
        let encoded = report
            .split(":argv=")
            .nth(1)
            .and_then(|rest| rest.split(":mac=").next())
            .expect("argv field");
        let decoded: Vec<String> = encoded
            .split(',')
            .map(|part| {
                String::from_utf8(
                    base64::engine::general_purpose::STANDARD
                        .decode(part)
                        .expect("standard base64"),
                )
                .expect("UTF-8")
            })
            .collect();
        assert_eq!(decoded, argv);
        assert!(!report.contains(TOKEN));
        for bad in ["\0", "\n", "\x1b", "\u{7f}", "\u{80}", "\u{9f}"] {
            assert!(resume_report(7, 123, &["pi", bad], None, TOKEN).is_none());
        }
        for bad in ["", "-pi", "./pi", "bin/pi", "bin\\pi"] {
            assert!(resume_report(7, 123, &[bad], None, TOKEN).is_none());
        }
        assert!(resume_report(0, 123, &["pi"], None, TOKEN).is_none());
        assert!(resume_report(7, 0, &["pi"], None, TOKEN).is_none());
        assert!(resume_report(7, 123, &["pi"], Some("relative"), TOKEN).is_none());
    }

    #[test]
    fn resume_rejects_missing_malformed_and_non_ascii_terminal_tokens() {
        for token in [
            None,
            Some(""),
            Some("short"),
            Some("abcdefghijklmnopqrstuvwxyz!"),
            Some("abcdefghijklmnopqrstuvwxyzé"),
        ] {
            let mut resume = reporter();
            resume.token = token.map(str::to_string);
            let mut output = Vec::new();
            resume.write_to(&mut output, 7, 123).unwrap();
            assert!(output.is_empty());
            assert!(resume.last.is_none());
        }
        assert!(valid_resume_token(&"a".repeat(22)));
        assert!(valid_resume_token(&"_".repeat(64)));
        assert!(!valid_resume_token(&"a".repeat(21)));
        assert!(!valid_resume_token(&"a".repeat(65)));
    }

    #[test]
    fn resume_reports_saved_session_transitions_and_clears_unresumable_replacements() {
        let mut resume = reporter();
        resume.target = None;
        let mut output = Vec::new();
        resume.write_to(&mut output, 7, 123).unwrap();
        assert!(
            output.is_empty(),
            "unsaved sessions do not advertise a command"
        );
        resume.target = Some(target("first", "first.jsonl"));
        resume.write_to(&mut output, 7, 123).unwrap();
        let first = output.len();
        resume.write_to(&mut output, 7, 124).unwrap();
        assert_eq!(output.len(), first, "unchanged redraws are silent");
        resume.target = Some(target("fork", "fork.jsonl"));
        resume.write_to(&mut output, 7, 125).unwrap();
        assert!(output.len() > first);
        assert_eq!(resume.last.as_ref().unwrap().session_id, "fork");
        let second = output.len();
        resume.target = None;
        resume.write_to(&mut output, 7, 126).unwrap();
        assert_eq!(
            &output[second..],
            signed_resume_report("pid=7:time=126:clear=1", TOKEN).as_bytes()
        );
        assert!(resume.last.is_none());
        let cleared = output.len();
        resume.write_to(&mut output, 7, 127).unwrap();
        assert_eq!(output.len(), cleared);
        resume.target = Some(target("new-saved", "new.jsonl"));
        resume.write_to(&mut output, 7, 128).unwrap();
        let saved = output.len();
        resume.target = Some(target("too-long", &"x".repeat(2048)));
        resume.write_to(&mut output, 7, 129).unwrap();
        assert_eq!(
            &output[saved..],
            signed_resume_report("pid=7:time=129:clear=1", TOKEN).as_bytes()
        );
        assert!(resume.last.is_none());
    }

    #[test]
    fn resume_reacquisition_uses_a_fresh_time_and_failed_writes_are_retryable() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut resume = reporter();
        assert!(resume.write_to(&mut Broken, 7, 123).is_err());
        assert!(resume.last.is_none());
        let mut output = Vec::new();
        resume.write_to(&mut output, 7, 124).unwrap();
        assert!(String::from_utf8_lossy(&output).contains(":time=124:"));
        output.clear();
        resume.force = true;
        resume.write_to(&mut output, 7, 130).unwrap();
        assert!(String::from_utf8_lossy(&output).contains(":time=130:"));
        assert!(!String::from_utf8_lossy(&output).contains(":clear="));
    }

    #[test]
    fn resume_enforces_wire_limits_and_does_not_rearm_after_user_quit() {
        assert!(resume_report(7, 123, &["x"; 64], None, TOKEN).is_some());
        assert!(resume_report(7, 123, &["x"; 65], None, TOKEN).is_none());
        let mut resume = ProgramResume::default();
        let cwd = std::env::temp_dir();
        let path = cwd.join("saved.jsonl");
        resume.refresh("saved", Some(&path), &cwd);
        assert_eq!(resume.target_session(), Some("saved"));
        resume.refresh("invalid", Some(Path::new("relative.jsonl")), &cwd);
        assert!(resume.target_session().is_none());
        resume.refresh("saved", Some(&path), &cwd);
        resume.user_quit();
        resume.refresh("late-save", Some(&path), &cwd);
        resume.regained_terminal();
        assert!(resume.target_session().is_none());
        assert!(resume.stopped);
    }

    #[test]
    fn program_status_emits_only_transitions_and_preserves_unseen_results() {
        let mut status = ProgramStatus::default();
        assert_eq!(
            status.transition(None),
            Some(&b"\x1b]7501;app=pi:state=idle\x1b\\"[..])
        );
        assert!(status.transition(None).is_none());
        assert_eq!(
            status.transition(Some(TerminalStatus::Working)),
            Some(TerminalStatus::Working.report())
        );
        for (blocked, kind) in [
            (TerminalStatus::Permission, "permission"),
            (TerminalStatus::Question, "question"),
            (TerminalStatus::Auth, "auth"),
        ] {
            assert_eq!(
                status.transition(Some(blocked)),
                Some(format!("\x1b]7501;app=pi:state=blocked:kind={kind}\x1b\\").as_bytes())
            );
            assert!(status.transition(Some(blocked)).is_none());
        }
        for result in [TerminalStatus::Done, TerminalStatus::Error] {
            status.resting = result;
            assert_eq!(status.transition(None), Some(result.report()));
            assert!(status.transition(None).is_none());
            assert_eq!(
                status.transition(Some(TerminalStatus::Working)),
                Some(TerminalStatus::Working.report())
            );
            assert_eq!(status.transition(None), Some(TerminalStatus::Idle.report()));
        }
    }
}
