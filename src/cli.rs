//! CLI argument parsing using Clap.

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionCliFlag {
    pub name: String,
    pub value: Option<String>,
}

impl ExtensionCliFlag {
    pub fn display_name(&self) -> String {
        format!("--{}", self.name)
    }
}

#[derive(Debug)]
pub struct ParsedCli {
    pub cli: Cli,
    pub extension_flags: Vec<ExtensionCliFlag>,
}

#[derive(Debug, Clone, Copy)]
struct LongOptionSpec {
    takes_value: bool,
    optional_value: bool,
}

const ROOT_SUBCOMMANDS: &[&str] = &[
    "install",
    "remove",
    "update",
    "update-index",
    "context-preview",
    "swarm-progress",
    "swarm-replay-preview",
    "validation-broker",
    "search",
    "info",
    "list",
    "config",
    "doctor",
    "migrate",
    "usage",
    "gc",
    "review",
    "rules",
    "handoff",
    "commit",
    "worktree",
    "completions",
    "__complete",
    "token",
    "stats",
    "profile",
    "import",
    "recover",
    "grievances",
    "self-update",
    "web",
    "gallery",
];

struct CliPreprocessCatalog {
    long_options: HashMap<Box<str>, LongOptionSpec>,
    subcommands: HashSet<Box<str>>,
}

fn cli_preprocess_catalog() -> &'static CliPreprocessCatalog {
    static CATALOG: OnceLock<CliPreprocessCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let always_bool_spec = LongOptionSpec {
            takes_value: false,
            optional_value: false,
        };
        let cmd = <Cli as CommandFactory>::command();
        // ftui migration flags (bd-cv653.9.1) + help: listed unconditionally so
        // on non-ftui builds clap still rejects `--ftui` / `--inline` with a
        // proper error instead of silently diverting them to extension flags,
        // and `--my-ext-flag --help` preserves `--help` for Clap.
        let long_options = [
            "help",
            "ftui",
            "classic",
            "classic-tui",
            "charmed",
            "bubbletea",
            "inline",
        ]
        .into_iter()
        .map(|name| (Box::<str>::from(name), always_bool_spec))
        .chain(cmd.get_arguments().flat_map(|arg| {
            let takes_value = arg.get_action().takes_values();
            let optional_value = takes_value
                && arg
                    .get_num_args()
                    .is_some_and(|range| range.min_values() == 0);
            let spec = LongOptionSpec {
                takes_value,
                optional_value,
            };
            arg.get_long()
                .into_iter()
                .chain(arg.get_all_aliases().into_iter().flatten())
                .map(move |name| (Box::<str>::from(name), spec))
        }))
        .collect();

        let subcommands = cmd
            .get_subcommands()
            .flat_map(|subcommand| {
                std::iter::once(subcommand.get_name()).chain(subcommand.get_all_aliases())
            })
            .map(Box::<str>::from)
            .collect();

        CliPreprocessCatalog {
            long_options,
            subcommands,
        }
    })
}

fn known_long_option(name: &str) -> Option<LongOptionSpec> {
    cli_preprocess_catalog().long_options.get(name).copied()
}

fn is_known_short_flag(token: &str) -> bool {
    if !token.starts_with('-') || token.starts_with("--") {
        return false;
    }
    let body = &token[1..];
    if body.is_empty() {
        return false;
    }
    body.chars()
        .all(|ch| matches!(ch, 'v' | 'c' | 'r' | 'p' | 'e'))
}

fn short_flag_expects_value(token: &str) -> bool {
    if !is_known_short_flag(token) {
        return false;
    }

    let body = &token[1..];
    body.find('e')
        .is_some_and(|index| index.eq(&(body.len() - 1)))
}

fn is_negative_numeric_token(token: &str) -> bool {
    if !token.starts_with('-') || token.eq("-") || token.starts_with("--") {
        return false;
    }
    token.parse::<i64>().is_ok() || token.parse::<f64>().is_ok_and(f64::is_finite)
}

fn recovery_entry_id(value: &str) -> Result<String, String> {
    if value.trim().is_empty() || value.len() > 1024 {
        return Err(
            "branch ID must be nonempty and at most 1024 UTF-8 bytes; use --root for a new path"
                .to_string(),
        );
    }
    Ok(value.to_string())
}

#[allow(clippy::too_many_lines)] // Argument normalization needs single-pass stateful parsing.
fn preprocess_extension_flags(raw_args: &[String]) -> (Vec<String>, Vec<ExtensionCliFlag>) {
    if raw_args.is_empty() {
        return (vec!["pi".to_string()], Vec::new());
    }
    let mut filtered = Vec::with_capacity(raw_args.len());
    filtered.push(raw_args[0].clone());
    let mut extracted = Vec::new();
    let mut expecting_value = false;
    let mut in_subcommand = false;
    let mut index = 1usize;
    while index < raw_args.len() {
        let token = &raw_args[index];
        if token.eq("--") {
            filtered.extend(raw_args[index..].iter().cloned());
            break;
        }
        if expecting_value {
            filtered.push(token.clone());
            expecting_value = false;
            index += 1;
            continue;
        }
        if in_subcommand {
            filtered.push(token.clone());
            index += 1;
            continue;
        }
        if token.starts_with("--") && token.len() > 2 {
            let without_prefix = &token[2..];
            let (name, has_inline_value) = without_prefix
                .split_once('=')
                .map_or((without_prefix, false), |(name, _)| (name, true));
            if let Some(spec) = known_long_option(name) {
                filtered.push(token.clone());
                if spec.takes_value && !has_inline_value && !spec.optional_value {
                    expecting_value = true;
                } else if spec.takes_value && !has_inline_value && spec.optional_value {
                    let has_value = raw_args
                        .get(index + 1)
                        .is_some_and(|next| !next.starts_with('-') || next.eq("-"));
                    expecting_value = has_value;
                }
                index += 1;
                continue;
            }
            let (name, inline_value) = without_prefix
                .split_once('=')
                .map_or((without_prefix, None), |(name, value)| {
                    (name, Some(value.to_string()))
                });
            if name.is_empty() {
                filtered.push(token.clone());
                index += 1;
                continue;
            }
            let mut value = inline_value;
            if value.is_none() {
                let next = raw_args.get(index + 1);
                if let Some(next) = next
                    && next.ne("--")
                    && (!next.starts_with('-') || next.eq("-") || is_negative_numeric_token(next))
                {
                    value = Some(next.clone());
                    index += 1;
                }
            }
            extracted.push(ExtensionCliFlag {
                name: name.to_string(),
                value,
            });
            index += 1;
            continue;
        }
        if token.eq("-e") {
            filtered.push(token.clone());
            expecting_value = true;
            index += 1;
            continue;
        }
        if is_known_short_flag(token) {
            filtered.push(token.clone());
            expecting_value = short_flag_expects_value(token);
            index += 1;
            continue;
        }
        if token.starts_with('-') {
            filtered.push(token.clone());
            index += 1;
            continue;
        }
        if is_root_subcommand_or_alias(token) {
            in_subcommand = true;
        }
        filtered.push(token.clone());
        index += 1;
    }
    (filtered, extracted)
}

fn is_root_subcommand_or_alias(token: &str) -> bool {
    cli_preprocess_catalog().subcommands.contains(token)
}

pub fn parse_with_extension_flags(raw_args: Vec<String>) -> Result<ParsedCli, clap::Error> {
    if raw_args.is_empty() {
        let cli = Cli::try_parse_from(["pi"])?;
        return Ok(ParsedCli {
            cli,
            extension_flags: Vec::new(),
        });
    }

    // We do NOT return early on `Ok` here because `Cli` has trailing varargs for `message`.
    // If the user provided `pi hello --unknown flag`, clap might happily parse
    // `--unknown flag` into `message`. We preprocess extension flags first and
    // reuse `first_parse` whenever no extension flags were extracted.
    let first_parse = match Cli::try_parse_from(&raw_args) {
        Ok(cli) => Some(cli),
        Err(err) => {
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                return Err(err);
            }
            None
        }
    };

    let (filtered_args, extension_flags) = preprocess_extension_flags(&raw_args);
    if extension_flags.is_empty() {
        let cli = match first_parse {
            Some(cli) => cli,
            None => Cli::try_parse_from(raw_args)?,
        };
        return Ok(ParsedCli {
            cli,
            extension_flags: Vec::new(),
        });
    }

    let cli = Cli::try_parse_from(filtered_args)?;
    Ok(ParsedCli {
        cli,
        extension_flags,
    })
}

/// Pi - AI coding agent CLI
#[derive(Parser, Debug)]
#[allow(clippy::struct_excessive_bools)] // CLI flags are naturally boolean
#[command(name = "pi")]
#[command(version, about, long_about = None, disable_version_flag = true)]
#[command(after_help = "Examples:
  pi \"explain this code\"              Start new session with message
  pi @file.rs \"review this\"           Include file in context
  pi -c                                Continue previous session
  pi -r                                Resume from session picker
  pi -p \"what is 2+2\"                 Print mode (non-interactive)
  pi --model claude-opus-4 \"help\"     Use specific model
")]
pub struct Cli {
    // === Help & Version ===
    /// Print version information
    #[arg(short = 'v', long)]
    pub version: bool,

    // === Model Configuration ===
    /// LLM provider (e.g., anthropic, openai, google).
    /// Run --list-providers for canonical IDs + aliases.
    #[arg(long, env = "PI_PROVIDER")]
    pub provider: Option<String>,

    /// Model ID (e.g., claude-opus-4, gpt-4o)
    #[arg(long, env = "PI_MODEL")]
    pub model: Option<String>,

    /// API key (overrides environment variable)
    #[arg(long)]
    pub api_key: Option<String>,

    /// Model patterns for Ctrl+P cycling (comma-separated, supports globs)
    #[arg(long)]
    pub models: Option<String>,

    /// Model spec for the `smol` role (cheap/fast work, e.g. subagent fan-out).
    /// Format: provider/model with optional :thinking suffix (bd-cv653.3.1).
    #[arg(long, value_name = "PROVIDER/MODEL")]
    pub smol: Option<String>,

    /// Model spec for the `slow` role (deep reasoning).
    #[arg(long, value_name = "PROVIDER/MODEL")]
    pub slow: Option<String>,

    /// Model spec for the `plan` role (plan mode).
    #[arg(long, value_name = "PROVIDER/MODEL")]
    pub plan: Option<String>,

    /// Model spec for the `advisor` role (turn-review second model).
    #[arg(long, value_name = "PROVIDER/MODEL")]
    pub advisor: Option<String>,

    /// Frozen host routing policy for an admitted native child process.
    #[arg(long, hide = true)]
    pub subagent_fallback_policy: Option<crate::failover::ChildFallbackPolicy>,

    /// Plan with the initial model, then hand off to prewalk.into (default @smol).
    #[arg(long, conflicts_with = "no_prewalk")]
    pub prewalk: bool,

    /// Override prewalk.into: provider/model[:thinking] or an explicit @role.
    #[arg(long, value_name = "MODEL_OR_ROLE", conflicts_with = "no_prewalk")]
    pub prewalk_into: Option<String>,

    /// Disable prewalk for this launch, overriding prewalk.enabled in settings.
    #[arg(long, conflicts_with_all = ["prewalk", "prewalk_into"])]
    pub no_prewalk: bool,

    /// Start in plan mode: read-only planning until a plan is approved
    /// (bd-cv653.3.5).
    #[arg(long)]
    pub plan_mode: bool,

    /// Auto-approve submitted plans without review (unattended runs).
    #[arg(long)]
    pub plan_yolo: bool,

    /// Tool approval mode: always-ask (default), write, or yolo (bd-cv653.3.19).
    #[arg(long, value_parser = ["always-ask", "write", "yolo"])]
    pub approval_mode: Option<String>,

    /// Shorthand alias for --approval-mode yolo (bd-cv653.3.19).
    #[arg(long, alias = "auto-approve")]
    pub yolo: bool,

    /// HTTP request timeout in seconds for provider API calls.
    ///
    /// Bounds connect + request + first-response-header latency for each
    /// provider request. `0` disables the timeout entirely (unbounded).
    ///
    /// When unset, the default is provider-aware: 60s for cloud providers and
    /// 600s (10 minutes) for local providers (Ollama, LM Studio) where the
    /// first request can block while the model loads into memory. Raise this if
    /// a local model's cold start exceeds the default. Equivalent to the
    /// `PI_HTTP_REQUEST_TIMEOUT_SECS` env var and the `requestTimeoutSecs`
    /// setting. See pi_agent_rust#90.
    #[arg(long, value_name = "SECONDS", env = "PI_HTTP_REQUEST_TIMEOUT_SECS")]
    pub request_timeout: Option<u64>,

    // === Thinking/Reasoning ===
    /// Extended thinking level
    #[arg(long, value_parser = ["off", "minimal", "low", "medium", "high", "xhigh", "max"])]
    pub thinking: Option<String>,

    // === System Prompt ===
    /// Override system prompt
    #[arg(long)]
    pub system_prompt: Option<String>,

    /// Append to system prompt (text or file path)
    #[arg(long)]
    pub append_system_prompt: Option<String>,

    // === Session Management ===
    /// Continue previous session
    #[arg(short = 'c', long)]
    pub r#continue: bool,

    /// Select session from picker UI
    #[arg(short = 'r', long)]
    pub resume: bool,

    /// Use specific session file path
    #[arg(long)]
    pub session: Option<String>,

    /// Explicitly attach an existing --session to this workspace before resuming
    #[arg(
        long,
        value_name = "PATH",
        requires = "session",
        conflicts_with_all = [
            "no_session", "export", "acp", "list_models", "list_providers",
            "fetch_models", "explain_extension_policy", "explain_repair_policy"
        ]
    )]
    pub session_workdir: Option<PathBuf>,

    /// Directory for session storage/lookup
    #[arg(long)]
    pub session_dir: Option<String>,

    /// Don't save session (ephemeral)
    #[arg(long)]
    pub no_session: bool,

    /// Launch the FrankenTUI interactive stack (default when built with `ftui`).
    ///
    /// Conflicts with `--classic`: the two select opposite stacks, and until
    /// this conflict was declared, nothing read this flag at all — `--ftui`
    /// appeared to work only because it names the default, and
    /// `pi --classic --ftui` silently gave you classic.
    #[cfg(feature = "ftui")]
    #[arg(long, conflicts_with = "classic")]
    pub ftui: bool,

    /// Force the classic charmed_rust TUI stack instead of the default ftui stack.
    #[arg(long, aliases = ["classic-tui", "charmed", "bubbletea"])]
    pub classic: bool,

    /// With ftui: run inline (UI at the bottom, shell scrollback
    /// preserved) instead of the alternate screen.
    #[cfg(feature = "ftui")]
    #[arg(long)]
    pub inline: bool,

    /// Session durability mode: strict, balanced, or throughput
    #[arg(
        long,
        value_parser = ["strict", "balanced", "throughput"]
    )]
    pub session_durability: Option<String>,

    /// Skip startup migrations for legacy config/session/layout paths
    #[arg(long)]
    pub no_migrations: bool,

    /// Disable terminal mouse capture in the interactive TUI.
    ///
    /// Pi normally captures all mouse motion to enable in-app wheel scrolling.
    /// On Windows / CMD.exe / Windows Terminal that capture blocks the
    /// terminal-native click-to-select / right-click-paste / Shift-Insert
    /// behaviour, making it effectively impossible to copy out the OAuth
    /// authorization URL (which is ~600 characters). Setting this flag (or
    /// `disable_mouse_capture: true` in settings, or `PI_NO_MOUSE_CAPTURE=1`)
    /// turns the capture off so terminal-native copy/paste keeps working.
    /// In-app mouse wheel scrolling is sacrificed; users can still scroll
    /// with Page Up/Down or arrow keys.
    ///
    /// Note: the env-var path is intentionally read in `run_interactive`
    /// (not via `#[arg(env = "...")]` here) so the truthiness semantics
    /// stay "only `=1` is truthy", matching how `PI_HARDWARE_CURSOR`
    /// behaves and avoiding clap's bool-env ambiguity where `=0` /
    /// `=false` may otherwise set the flag to true.
    #[arg(long)]
    pub no_mouse_capture: bool,

    // === Mode & Output ===
    /// Output mode for print mode (text, json, rpc)
    #[arg(long, value_parser = ["text", "json", "rpc"])]
    pub mode: Option<String>,

    /// Non-interactive mode (process & exit)
    #[arg(short = 'p', long)]
    pub print: bool,

    /// In print mode, wait for background jobs and let the agent handle their results.
    /// --max-time also bounds idle waiting and subsequent completion turns.
    #[arg(long, conflicts_with_all = ["rpc", "acp"])]
    pub wait_async: bool,

    /// Start in RPC mode (alias for --mode rpc)
    #[arg(long, conflicts_with_all = ["mode", "print"])]
    pub rpc: bool,

    /// Install the native grouped-worker receipt helper in RPC mode.
    #[arg(long, hide = true)]
    pub worker_yield: bool,

    /// Start in ACP (Agent Client Protocol) mode for Zed editor integration.
    /// Reads JSON-RPC 2.0 requests from stdin and writes responses to stdout.
    #[arg(long)]
    pub acp: bool,

    /// Force verbose startup
    #[arg(long)]
    pub verbose: bool,

    // === Tools ===
    /// Disable all built-in tools
    #[arg(long)]
    pub no_tools: bool,

    /// Specific tools to enable (comma-separated), overriding `defaultTools`
    /// and optional-tool activation in settings. When omitted, use the
    /// configured defaultTools list, or the built-in defaults plus configured
    /// opt-ins when no list is configured.
    #[arg(long, value_name = "TOOLS")]
    pub tools: Option<String>,

    /// Keep the explicit built-in tool list as the native child's ceiling.
    #[arg(long, hide = true, requires = "tools")]
    pub no_implicit_tools: bool,

    // === Extensions ===
    /// Load extension file (can use multiple times)
    #[arg(short = 'e', long, action = clap::ArgAction::Append)]
    pub extension: Vec<String>,

    /// Extra MCP server config file (can be repeated; highest precedence
    /// over .pi/mcp.json, .agents/mcp.json, ~/.pi/agent/mcp.json, and
    /// discovered foreign configs)
    #[arg(long, value_name = "PATH", action = clap::ArgAction::Append)]
    pub mcp_config: Vec<PathBuf>,

    /// Disable MCP discovery, server startup and tool mounting for this run.
    /// ACP clients cannot attach MCP servers while this flag is set.
    #[arg(long)]
    pub no_mcp: bool,

    /// Disable extension discovery
    #[arg(long)]
    pub no_extensions: bool,

    /// Trust this workspace: allow project-local .pi/settings.json packages
    /// and .pi/extensions to load and execute (persisted for the current
    /// content digest; content changes re-prompt)
    #[arg(long)]
    pub trust: bool,

    /// Extension capability policy: safe, balanced, or permissive (legacy alias: standard)
    #[arg(long, value_name = "PROFILE")]
    pub extension_policy: Option<String>,

    /// Print the resolved extension policy with per-capability decisions and exit
    #[arg(long)]
    pub explain_extension_policy: bool,

    /// Repair policy mode: off, suggest, auto-safe, or auto-strict
    #[arg(long, value_name = "MODE")]
    pub repair_policy: Option<String>,

    /// Print the resolved repair policy and exit
    #[arg(long)]
    pub explain_repair_policy: bool,

    // === Skills ===
    /// Load skill file/directory (can use multiple times)
    #[arg(long, action = clap::ArgAction::Append)]
    pub skill: Vec<String>,

    /// Disable skill discovery and configured skills (explicit --skill paths still load)
    #[arg(long)]
    pub no_skills: bool,

    // === Context files ===
    /// Disable AGENTS.md / CLAUDE.md discovery and loading (the global
    /// agent-dir file, the cwd, and every ancestor directory), plus the
    /// foreign-format workspace rules import. Use it when a host composes the
    /// whole system prompt itself (`--system-prompt`) and must not pick up
    /// ambient project instructions. Separate from `--no-skills` (gh #216).
    #[arg(long, env = "PI_NO_CONTEXT_FILES")]
    pub no_context_files: bool,

    // === Prompt Templates ===
    /// Load prompt template file/directory (can use multiple times)
    #[arg(long, action = clap::ArgAction::Append)]
    pub prompt_template: Vec<String>,

    /// Disable prompt template discovery
    #[arg(long)]
    pub no_prompt_templates: bool,

    // === Themes ===
    /// Select active theme (built-in name, discovered theme name, or theme JSON path)
    #[arg(long)]
    pub theme: Option<String>,

    /// Add theme file/directory to discovery (can use multiple times)
    #[arg(long = "theme-path", action = clap::ArgAction::Append)]
    pub theme_path: Vec<String>,

    /// Disable theme discovery
    #[arg(long)]
    pub no_themes: bool,

    // === System prompt modifiers ===
    /// Hide the current working directory from the system prompt.
    #[arg(long, env = "PI_HIDE_CWD_IN_PROMPT")]
    pub hide_cwd_in_prompt: bool,

    /// Maximum tool-call iterations per agent turn before stopping.
    /// Default: 50. Clamped to [1, 1000]; values outside the range fall back
    /// to 50 with a warning. Pairs with the iteration-aware-handoff protocol —
    /// at 80% of the cap, a one-shot steering message is injected so the agent
    /// can begin a graceful handoff rather than being silently killed at the
    /// ceiling. Override per-invocation via this flag, or globally via the
    /// `PI_MAX_TOOL_ITERATIONS` env var (read at agent start; invalid values
    /// fall back to the default with a warning, never abort startup).
    //
    // NOTE: `env =` is intentionally NOT set here. Clap's env wiring is strict
    // (an unparseable value aborts startup with a clap error), which would
    // defeat the lenient resolver semantics expected for this knob. The env
    // var is read inside `resolve_max_tool_iterations` instead, where bad
    // values warn-and-fall-back rather than fail the run.
    #[arg(long, value_name = "N")]
    pub max_tool_iterations: Option<usize>,

    /// Wall-clock cap for a run in seconds (bd-cv653.3.7): the agent pauses
    /// politely at the NEXT TURN BOUNDARY with a 'time cap reached' marker
    /// (never mid-tool-call), flushes session state, and exits 0 in print
    /// mode. Distinct from --request-timeout (per-request) and
    /// --max-tool-iterations (per-turn count).
    #[arg(long, value_name = "SECONDS")]
    pub max_time: Option<u64>,

    /// Warn once when recorded session-tree model spend reaches this USD amount.
    #[arg(long, value_name = "USD", value_parser = crate::cost::parse_threshold)]
    pub warn_cost: Option<f64>,

    /// Refuse further model requests after recorded session-tree spend reaches
    /// this USD amount. In-flight requests may exceed the cap.
    #[arg(long, value_name = "USD", value_parser = crate::cost::parse_threshold)]
    pub max_cost: Option<f64>,

    /// Additional workspace roots (bd-cv653.3.12): grant the agent access to
    /// extra directories beyond the primary cwd. Repeatable. Tools and the
    /// extension filesystem connector can then touch paths under ANY root;
    /// paths outside all roots stay fail-closed.
    #[arg(long = "add-dir", value_name = "DIR")]
    pub add_dir: Vec<std::path::PathBuf>,

    /// Native parent's bounded canonical-root manifest. This carries path
    /// access only and never grants trust to additional project configuration.
    #[arg(long, value_name = "FILE", hide = true)]
    pub workspace_roots_file: Option<std::path::PathBuf>,
    // === Export & Listing ===
    /// Export session file to HTML

    /// Inject an intentional panic to verify the crash-bundle pipeline
    /// (bd-cv653.7.12). Hidden smoke hook.
    #[arg(long, hide = true)]
    pub crash_test: bool,
    /// Start the sampling profiler for this run and write folded stacks
    /// under <agent-dir>/profiles/ (bd-cv653.7.12.1). Requires the
    /// `profiler` feature.
    #[arg(long)]
    pub profile: bool,

    // === Export & Listing ===
    /// Export session file to HTML
    #[arg(long)]
    pub export: Option<String>,

    /// List available models (optional fuzzy search pattern)
    #[arg(long)]
    #[allow(clippy::option_option)]
    // This is intentional: None = not set, Some(None) = set without value, Some(Some(x)) = set with value
    pub list_models: Option<Option<String>>,

    /// List all supported providers with aliases and auth env keys
    #[arg(long)]
    pub list_providers: bool,

    /// Fetch the live model catalog from a provider's `/v1/models` endpoint
    /// (Anthropic, Google Gemini, and OpenAI-compatible providers). Falls back to the static registry
    /// when the live call fails. Long-lived library callers reuse successful
    /// results in-process for 5 minutes; separate CLI invocations do not share
    /// that cache. Set `PI_DISABLE_MODEL_CACHE=1` to bypass it.
    #[arg(long, value_name = "PROVIDER")]
    pub fetch_models: Option<String>,

    /// When used with `--fetch-models`, ignore any cached entry and require a
    /// successful fresh network call. Live-refresh failures are reported
    /// instead of being disguised as static-registry results.
    #[arg(long, requires = "fetch_models")]
    pub refresh_models: bool,

    /// Persist a verified live or same-process cached `--fetch-models` catalog
    /// to `models.fetched.json`. Static fallback results are never persisted.
    #[arg(long, requires = "fetch_models")]
    pub persist_models: bool,

    // === Subcommands ===
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Validated `pi web` launch state. The CLI normalizes the subcommand
    /// before ordinary session discovery, trust, and FTUI startup.
    #[arg(skip)]
    pub web_companion: Option<crate::web_remote::WebRemoteSettings>,

    /// Browser surface selected while normalizing the `web` subcommand.
    #[arg(skip)]
    pub web_remote_mode: crate::web_remote::WebRemoteMode,

    // === Positional Arguments ===
    /// Messages and @file references
    #[arg(trailing_var_arg = true)]
    pub args: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::{
        Cli, Commands, ExtensionCliFlag, ROOT_SUBCOMMANDS, known_long_option,
        parse_with_extension_flags, preprocess_extension_flags,
    };
    use clap::{CommandFactory, Parser, error::ErrorKind};
    use std::path::PathBuf;

    // ── 1. Basic flag parsing ────────────────────────────────────────

    #[test]
    fn parse_resource_flags_and_mode() {
        let cli = Cli::parse_from([
            "pi",
            "--mode",
            "rpc",
            "--models",
            "gpt-4*,claude*",
            "--extension",
            "ext1",
            "--skill",
            "skill.md",
            "--prompt-template",
            "prompt.md",
            "--theme",
            "dark",
            "--theme-path",
            "dark.ini",
            "--no-themes",
        ]);

        assert_eq!(cli.mode.as_deref(), Some("rpc"));
        assert_eq!(cli.models.as_deref(), Some("gpt-4*,claude*"));
        assert_eq!(cli.extension, vec!["ext1".to_string()]);
        assert_eq!(cli.skill, vec!["skill.md".to_string()]);
        assert_eq!(cli.prompt_template, vec!["prompt.md".to_string()]);
        assert_eq!(cli.theme.as_deref(), Some("dark"));
        assert_eq!(cli.theme_path, vec!["dark.ini".to_string()]);
        assert!(cli.no_themes);
    }

    #[test]
    fn child_workspace_manifest_is_hidden_native_input_without_implied_trust() {
        let parsed = parse_with_extension_flags(
            [
                "pi",
                "--workspace-roots-file",
                "native roots.json",
                "--add-dir",
                "explicit-root",
                "--custom-feature",
                "enabled",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        )
        .expect("native manifest flag survives extension extraction");
        assert_eq!(
            parsed.cli.workspace_roots_file,
            Some(PathBuf::from("native roots.json"))
        );
        assert_eq!(parsed.cli.add_dir, vec![PathBuf::from("explicit-root")]);
        assert!(!parsed.cli.trust);
        assert_eq!(parsed.extension_flags.len(), 1);
        assert_eq!(parsed.extension_flags[0].name, "custom-feature");
        let help = Cli::command().render_long_help().to_string();
        assert!(!help.contains("--workspace-roots-file"));
        assert!(help.contains("--add-dir"));
        assert!(known_long_option("workspace-roots-file").is_some());
    }

    #[test]
    fn parse_continue_short_flag() {
        let cli = Cli::parse_from(["pi", "-c"]);
        assert!(cli.r#continue);
        assert!(!cli.resume);
        assert!(!cli.print);
    }

    #[test]
    fn parse_continue_long_flag() {
        let cli = Cli::parse_from(["pi", "--continue"]);
        assert!(cli.r#continue);
    }

    #[test]
    fn parse_resume_short_flag() {
        let cli = Cli::parse_from(["pi", "-r"]);
        assert!(cli.resume);
        assert!(!cli.r#continue);
    }

    #[test]
    fn parse_session_path() {
        let cli = Cli::parse_from(["pi", "--session", "/tmp/session.jsonl"]);
        assert_eq!(cli.session.as_deref(), Some("/tmp/session.jsonl"));
    }

    #[test]
    fn session_workdir_is_explicit_and_survives_extension_flag_parsing() {
        let parsed = parse_with_extension_flags(
            [
                "pi",
                "--session",
                "saved.jsonl",
                "--session-workdir",
                "../moved project",
                "--custom-feature",
                "enabled",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        )
        .expect("parse explicit attachment with an extension flag");
        assert_eq!(parsed.cli.session.as_deref(), Some("saved.jsonl"));
        assert_eq!(
            parsed.cli.session_workdir.as_deref(),
            Some(std::path::Path::new("../moved project"))
        );
        assert_eq!(parsed.extension_flags.len(), 1);
        assert_eq!(parsed.extension_flags[0].name, "custom-feature");
        assert!(Cli::try_parse_from(["pi", "--session-workdir", "/new/project"]).is_err());
        for conflicting in ["--no-session", "--acp"] {
            assert!(
                Cli::try_parse_from([
                    "pi",
                    "--session",
                    "saved.jsonl",
                    "--session-workdir",
                    "/new/project",
                    conflicting,
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn parse_session_dir() {
        let cli = Cli::parse_from(["pi", "--session-dir", "/tmp/sessions"]);
        assert_eq!(cli.session_dir.as_deref(), Some("/tmp/sessions"));
    }

    /// bd-print-session-path-persists-nothing: the exact print-mode argv, since
    /// `parse_session_path` above proves only the two-token form.
    ///
    /// `args` is `trailing_var_arg`, so everything from the first positional on
    /// is a message — including things that look like flags. This pins that
    /// `--session` placed BEFORE the message still binds, and that the message
    /// does not end up in `session`.
    /// `--ftui` and `--classic` pick opposite stacks, so asking for both is a
    /// mistake worth reporting rather than resolving silently. Before this,
    /// `pi --classic --ftui` ran classic and said nothing.
    #[cfg(feature = "ftui")]
    #[test]
    fn ftui_and_classic_cannot_both_be_requested() {
        let cli = Cli::parse_from(["pi", "--ftui"]);
        assert!(cli.ftui);
        assert!(!cli.classic);

        let cli = Cli::parse_from(["pi", "--classic"]);
        assert!(!cli.ftui);
        assert!(cli.classic);

        assert!(
            Cli::try_parse_from(["pi", "--classic", "--ftui"]).is_err(),
            "two stack selectors at once must be refused, not silently ordered"
        );
        assert!(
            Cli::try_parse_from(["pi", "--ftui", "--classic"]).is_err(),
            "and in the other order too"
        );
        // The documented aliases for --classic conflict as well.
        assert!(Cli::try_parse_from(["pi", "--ftui", "--classic-tui"]).is_err());
    }

    #[test]
    fn parse_session_path_in_a_full_print_mode_argv() {
        let cli = Cli::parse_from([
            "pi",
            "--print",
            "--mode",
            "json",
            "--session",
            "/tmp/session.jsonl",
            "--provider",
            "e2eprimary",
            "--model",
            "primary-model",
            "hello",
        ]);
        assert_eq!(cli.session.as_deref(), Some("/tmp/session.jsonl"));
        assert!(cli.print);
        assert_eq!(cli.mode.as_deref(), Some("json"));
        assert_eq!(cli.message_args(), vec!["hello".to_string()]);
    }

    /// The same argv without the trailing message, which is the shape that
    /// showed `--session` having no effect at runtime.
    #[test]
    fn parse_session_path_without_a_message() {
        let cli = Cli::parse_from([
            "pi",
            "--print",
            "--mode",
            "json",
            "--session",
            "/tmp/s.jsonl",
        ]);
        assert_eq!(cli.session.as_deref(), Some("/tmp/s.jsonl"));
        assert!(cli.message_args().is_empty());
    }

    #[test]
    fn parse_no_session() {
        let cli = Cli::parse_from(["pi", "--no-session"]);
        assert!(cli.no_session);
    }

    #[test]
    fn parse_session_durability() {
        let cli = Cli::parse_from(["pi", "--session-durability", "throughput"]);
        assert_eq!(cli.session_durability.as_deref(), Some("throughput"));
    }

    #[test]
    fn parse_no_migrations() {
        let cli = Cli::parse_from(["pi", "--no-migrations"]);
        assert!(cli.no_migrations);
    }

    #[test]
    fn parse_print_short_flag() {
        let cli = Cli::parse_from(["pi", "-p", "what is 2+2"]);
        assert!(cli.print);
        assert_eq!(cli.message_args(), vec!["what is 2+2"]);
    }

    #[test]
    fn parse_print_long_flag() {
        let cli = Cli::parse_from(["pi", "--print", "question"]);
        assert!(cli.print);
    }

    #[test]
    fn parse_rpc_alias_sets_rpc_flag() {
        let cli = Cli::parse_from(["pi", "--rpc"]);
        assert!(cli.rpc);
    }

    #[test]
    fn parse_rpc_alias_conflicts_with_print() {
        let result = Cli::try_parse_from(["pi", "--rpc", "--print", "question"]);
        assert!(result.is_err());
    }

    #[test]
    fn parse_model_flag() {
        let cli = Cli::parse_from(["pi", "--model", "claude-opus-4"]);
        assert_eq!(cli.model.as_deref(), Some("claude-opus-4"));
    }

    /// bd-cv653.3.1: role model flags parse independently and together.
    #[test]
    fn parse_role_model_flags() {
        let cli = Cli::parse_from(["pi", "--smol", "openai/gpt-5-mini"]);
        assert_eq!(cli.smol.as_deref(), Some("openai/gpt-5-mini"));
        assert!(cli.slow.is_none());
        assert!(cli.plan.is_none());

        let cli = Cli::parse_from([
            "pi",
            "--smol",
            "openai/gpt-5-mini",
            "--slow",
            "anthropic/claude-opus-4-7:max",
            "--plan",
            "google/gemini-3-pro",
        ]);
        assert_eq!(cli.smol.as_deref(), Some("openai/gpt-5-mini"));
        assert_eq!(cli.slow.as_deref(), Some("anthropic/claude-opus-4-7:max"));
        assert_eq!(cli.plan.as_deref(), Some("google/gemini-3-pro"));
    }

    /// bd-cv653.3.1: role flags compose with the classic model flags.
    #[test]
    fn parse_role_flags_compose_with_model_flag() {
        let cli = Cli::parse_from(["pi", "--model", "gpt-5.5", "--smol", "openai/gpt-5-mini"]);
        assert_eq!(cli.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(cli.smol.as_deref(), Some("openai/gpt-5-mini"));
    }

    #[test]
    fn parse_provider_flag() {
        let cli = Cli::parse_from(["pi", "--provider", "openai"]);
        assert_eq!(cli.provider.as_deref(), Some("openai"));
    }

    #[test]
    fn parse_api_key_flag() {
        let cli = Cli::parse_from(["pi", "--api-key", "sk-ant-test123"]);
        assert_eq!(cli.api_key.as_deref(), Some("sk-ant-test123"));
    }

    #[test]
    fn parse_version_short_flag() {
        let cli = Cli::parse_from(["pi", "-v"]);
        assert!(cli.version);
    }

    #[test]
    fn parse_version_long_flag() {
        let cli = Cli::parse_from(["pi", "--version"]);
        assert!(cli.version);
    }

    #[test]
    fn parse_with_extension_flags_preserves_help_error() {
        let err = parse_with_extension_flags(vec!["pi".into(), "--help".into()])
            .expect_err("`--help` should stay a clap help path");
        assert!(matches!(err.kind(), clap::error::ErrorKind::DisplayHelp));
    }

    #[test]
    fn parse_verbose_flag() {
        let cli = Cli::parse_from(["pi", "--verbose"]);
        assert!(cli.verbose);
    }

    #[test]
    fn parse_system_prompt_flags() {
        let cli = Cli::parse_from([
            "pi",
            "--system-prompt",
            "You are a helper",
            "--append-system-prompt",
            "Be concise",
        ]);
        assert_eq!(cli.system_prompt.as_deref(), Some("You are a helper"));
        assert_eq!(cli.append_system_prompt.as_deref(), Some("Be concise"));
    }

    #[test]
    fn parse_export_flag() {
        let cli = Cli::parse_from(["pi", "--export", "output.html"]);
        assert_eq!(cli.export.as_deref(), Some("output.html"));
    }

    // ── 2. Thinking level parsing ────────────────────────────────────

    #[test]
    fn parse_all_thinking_levels() {
        for level in &["off", "minimal", "low", "medium", "high", "xhigh", "max"] {
            let cli = Cli::parse_from(["pi", "--thinking", level]);
            assert_eq!(cli.thinking.as_deref(), Some(*level));
        }
    }

    #[test]
    fn invalid_thinking_level_rejected() {
        let result = Cli::try_parse_from(["pi", "--thinking", "ultra"]);
        assert!(result.is_err());
    }

    // ── 3. @file expansion ───────────────────────────────────────────

    #[test]
    fn file_and_message_args_split() {
        let cli = Cli::parse_from(["pi", "@a.txt", "hello", "@b.md", "world"]);
        assert_eq!(cli.file_args(), vec!["a.txt", "b.md"]);
        assert_eq!(cli.message_args(), vec!["hello", "world"]);
    }

    #[test]
    fn file_args_empty_when_none() {
        let cli = Cli::parse_from(["pi", "hello", "world"]);
        assert!(cli.file_args().is_empty());
        assert_eq!(cli.message_args(), vec!["hello", "world"]);
    }

    #[test]
    fn message_args_empty_when_only_files() {
        let cli = Cli::parse_from(["pi", "@src/main.rs", "@Cargo.toml"]);
        assert_eq!(cli.file_args(), vec!["src/main.rs", "Cargo.toml"]);
        assert!(cli.message_args().is_empty());
    }

    #[test]
    fn no_positional_args_yields_empty() {
        let cli = Cli::parse_from(["pi"]);
        assert!(cli.file_args().is_empty());
        assert!(cli.message_args().is_empty());
    }

    #[test]
    fn at_prefix_stripped_from_file_paths() {
        let cli = Cli::parse_from(["pi", "@/absolute/path.rs"]);
        assert_eq!(cli.file_args(), vec!["/absolute/path.rs"]);
    }

    // ── 4. Subcommand parsing ────────────────────────────────────────

    #[test]
    fn parse_install_subcommand() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "install", "npm:@org/pkg"]);
        let Some(Commands::Install { source, local }) = cli.command else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert_eq!(source, "npm:@org/pkg");
        assert!(!local);
        Ok(())
    }

    #[test]
    fn parse_install_local_flag() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "install", "--local", "git:https://example.com"]);
        let Some(Commands::Install { source, local }) = cli.command else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert_eq!(source, "git:https://example.com");
        assert!(local);
        Ok(())
    }

    #[test]
    fn parse_install_local_short_flag() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "install", "-l", "./local-ext"]);
        let Some(Commands::Install { local, .. }) = cli.command else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert!(local);
        Ok(())
    }

    #[test]
    fn parse_remove_subcommand() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "remove", "npm:pkg"]);
        let Some(Commands::Remove { source, local }) = cli.command else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert_eq!(source, "npm:pkg");
        assert!(!local);
        Ok(())
    }

    #[test]
    fn parse_remove_local_flag() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "remove", "--local", "npm:pkg"]);
        let Some(Commands::Remove { local, .. }) = cli.command else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert!(local);
        Ok(())
    }

    #[test]
    fn parse_update_with_source() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "update", "npm:pkg"]);
        let Some(Commands::Update { source }) = cli.command else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert_eq!(source.as_deref(), Some("npm:pkg"));
        Ok(())
    }

    #[test]
    fn parse_update_all() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "update"]);
        let Some(Commands::Update { source }) = cli.command else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert!(source.is_none());
        Ok(())
    }

    #[test]
    fn parse_list_subcommand() {
        let cli = Cli::parse_from(["pi", "list"]);
        assert!(matches!(cli.command, Some(Commands::List)));
    }

    #[test]
    fn parse_config_subcommand() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "config"]);
        let Some(Commands::Config { show, paths, json }) = cli.command else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert!(!show);
        assert!(!paths);
        assert!(!json);
        Ok(())
    }

    #[test]
    fn parse_config_show_flag() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "config", "--show"]);
        let Some(Commands::Config { show, paths, json }) = cli.command else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert!(show);
        assert!(!paths);
        assert!(!json);
        Ok(())
    }

    #[test]
    fn parse_config_paths_flag() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "config", "--paths"]);
        let Some(Commands::Config { show, paths, json }) = cli.command else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert!(!show);
        assert!(paths);
        assert!(!json);
        Ok(())
    }

    #[test]
    fn parse_config_json_flag() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "config", "--json"]);
        let Some(Commands::Config { show, paths, json }) = cli.command else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert!(!show);
        assert!(!paths);
        assert!(json);
        Ok(())
    }

    #[test]
    fn parse_update_index_subcommand() {
        let cli = Cli::parse_from(["pi", "update-index"]);
        assert!(matches!(cli.command, Some(Commands::UpdateIndex)));
    }

    #[test]
    fn parse_validation_broker_plan_subcommand() -> Result<(), String> {
        let cli = Cli::parse_from([
            "pi",
            "validation-broker",
            "plan",
            "--request",
            "request.json",
            "--inputs",
            "inputs.json",
            "--store",
            "slots.jsonl",
            "--format",
            "json",
        ]);
        let Some(Commands::ValidationBroker {
            command:
                super::ValidationBrokerCommand::Plan {
                    request,
                    inputs,
                    store,
                    format,
                    ..
                },
        }) = cli.command
        else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert_eq!(request, "request.json");
        assert_eq!(inputs, "inputs.json");
        assert_eq!(store, "slots.jsonl");
        assert_eq!(format, "json");
        Ok(())
    }

    #[test]
    fn parse_swarm_progress_subcommand() -> Result<(), String> {
        let cli = Cli::parse_from([
            "pi",
            "swarm-progress",
            "--input",
            "progress-input.json",
            "--since",
            "HEAD~1",
            "--format",
            "json",
            "--out-json",
            "progress.json",
        ]);
        let Some(Commands::SwarmProgress {
            input,
            since,
            format,
            out_json,
            out_text,
        }) = cli.command
        else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert_eq!(input, "progress-input.json");
        assert_eq!(since.as_deref(), Some("HEAD~1"));
        assert_eq!(format, "json");
        assert_eq!(out_json.as_deref(), Some("progress.json"));
        assert!(out_text.is_none());
        Ok(())
    }

    #[test]
    fn parse_info_subcommand() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "info", "auto-commit-on-exit"]);
        let Some(Commands::Info { name }) = cli.command else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert_eq!(name, "auto-commit-on-exit");
        Ok(())
    }

    #[test]
    fn parse_recover_inspection_and_session_copy_modes() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "recover", "saved.jsonl", "--active"]);
        let Some(Commands::Recover {
            source,
            output,
            session_output,
            json,
            active,
            branch,
            root,
            allow_torn_tail,
        }) = cli.command
        else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert_eq!(source, PathBuf::from("saved.jsonl"));
        assert!(output.is_none() && session_output.is_none() && !json && active);
        assert!(branch.is_none() && !root && !allow_torn_tail);

        let cli = Cli::parse_from([
            "pi",
            "recover",
            "saved.jsonl",
            "--session-output",
            "copy.jsonl",
            "--branch",
            "answer",
            "--allow-torn-tail",
        ]);
        let Some(Commands::Recover {
            session_output,
            branch,
            allow_torn_tail: true,
            ..
        }) = cli.command
        else {
            return Err(format!("unexpected command: {:?}", cli.command));
        };
        assert_eq!(session_output, Some(PathBuf::from("copy.jsonl")));
        assert_eq!(branch.as_deref(), Some("answer"));
        Ok(())
    }

    #[test]
    fn recover_rejects_ambiguous_or_destructive_mode_combinations() {
        for argv in [
            vec!["pi", "recover", "saved.jsonl", "--root"],
            vec!["pi", "recover", "saved.jsonl", "--branch", ""],
            vec!["pi", "recover", "saved.jsonl", "--active", "--branch", "id"],
            vec!["pi", "recover", "saved.jsonl", "--json", "--branch", "id"],
            vec![
                "pi",
                "recover",
                "saved.jsonl",
                "--session-output",
                "copy.jsonl",
                "--output",
                "report.txt",
            ],
            vec![
                "pi",
                "recover",
                "saved.jsonl",
                "--session-output",
                "copy.jsonl",
                "--root",
                "--branch",
                "id",
            ],
        ] {
            assert!(Cli::try_parse_from(argv).is_err());
        }
    }

    #[test]
    fn recover_is_not_misclassified_as_an_extension_flag() {
        let parsed = parse_with_extension_flags(
            ["pi", "recover", "saved.jsonl", "--json"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        )
        .expect("recover subcommand");
        assert!(matches!(
            parsed.cli.command,
            Some(Commands::Recover { json: true, .. })
        ));
        assert!(parsed.extension_flags.is_empty());
    }

    #[test]
    fn no_subcommand_when_only_message() {
        let cli = Cli::parse_from(["pi", "hello"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.message_args(), vec!["hello"]);
    }

    // ── 5. --list-models (Option<Option<String>>) ────────────────────

    #[test]
    fn list_models_not_set() {
        let cli = Cli::parse_from(["pi"]);
        assert!(cli.list_models.is_none());
    }

    #[test]
    fn list_models_without_pattern() {
        let cli = Cli::parse_from(["pi", "--list-models"]);
        assert!(matches!(cli.list_models, Some(None)));
    }

    #[test]
    fn list_models_with_pattern() -> Result<(), String> {
        let cli = Cli::parse_from(["pi", "--list-models", "claude*"]);
        let Some(Some(ref pat)) = cli.list_models else {
            return Err(format!("unexpected list_models: {:?}", cli.list_models));
        };
        assert_eq!(pat, "claude*");
        Ok(())
    }

    #[test]
    fn wait_async_survives_extension_flag_preprocessing() {
        let parsed = parse_with_extension_flags(
            ["pi", "-p", "--wait-async", "--max-time", "37", "run tests"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        )
        .expect("parse background completion mode");
        assert!(parsed.cli.print);
        assert!(parsed.cli.wait_async);
        assert_eq!(parsed.cli.max_time, Some(37));
        assert_eq!(parsed.cli.message_args(), vec!["run tests"]);
        assert!(parsed.extension_flags.is_empty());
        assert!(!Cli::parse_from(["pi", "-p", "hello"]).wait_async);
        assert!(Cli::try_parse_from(["pi", "--rpc", "--wait-async"]).is_err());
        assert!(Cli::try_parse_from(["pi", "--acp", "--wait-async"]).is_err());
    }

    #[test]
    fn fetch_models_flags_survive_extension_flag_preprocessing() {
        let parsed = parse_with_extension_flags(
            [
                "pi",
                "--fetch-models",
                "openrouter",
                "--refresh-models",
                "--persist-models",
                "--request-timeout",
                "17",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        )
        .expect("parse fetch-models flags");

        assert_eq!(parsed.cli.fetch_models.as_deref(), Some("openrouter"));
        assert!(parsed.cli.refresh_models);
        assert!(parsed.cli.persist_models);
        assert_eq!(parsed.cli.request_timeout, Some(17));
        assert!(
            parsed.extension_flags.is_empty(),
            "built-in model flags must not be reclassified as extension flags"
        );
    }

    #[test]
    fn formerly_omitted_builtin_flags_survive_production_preprocessing() {
        let parsed = parse_with_extension_flags(
            [
                "pi",
                "--smol",
                "openai/smol",
                "--slow",
                "anthropic/slow",
                "--plan",
                "openai/plan",
                "--advisor",
                "openai/advisor",
                "--plan-mode",
                "--plan-yolo",
                "--approval-mode",
                "write",
                "--yolo",
                "--mcp-config",
                "project.mcp.json",
                "--max-time",
                "37",
                "hello",
                "--extension-answer",
                "ship-it",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        )
        .expect("parse built-in and extension flags through the production pre-parser");

        assert_eq!(parsed.cli.message_args(), vec!["hello"]);
        assert_eq!(parsed.cli.smol.as_deref(), Some("openai/smol"));
        assert_eq!(parsed.cli.slow.as_deref(), Some("anthropic/slow"));
        assert_eq!(parsed.cli.plan.as_deref(), Some("openai/plan"));
        assert_eq!(parsed.cli.advisor.as_deref(), Some("openai/advisor"));
        assert!(parsed.cli.plan_mode);
        assert!(parsed.cli.plan_yolo);
        assert_eq!(parsed.cli.approval_mode.as_deref(), Some("write"));
        assert!(parsed.cli.yolo);
        assert_eq!(
            parsed.cli.mcp_config,
            vec![PathBuf::from("project.mcp.json")]
        );
        assert_eq!(parsed.cli.max_time, Some(37));
        assert_eq!(
            parsed.extension_flags,
            vec![ExtensionCliFlag {
                name: "extension-answer".to_string(),
                value: Some("ship-it".to_string()),
            }]
        );

        let alias = parse_with_extension_flags(
            ["pi", "--auto-approve"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        )
        .expect("parse yolo alias through the production pre-parser");
        assert!(alias.cli.yolo);
        assert!(alias.extension_flags.is_empty());
    }

    #[test]
    fn extension_preparser_classifies_every_top_level_clap_long_option_and_alias() {
        let mut missing = Vec::new();
        for arg in Cli::command().get_arguments() {
            let mut names = arg.get_long().into_iter().collect::<Vec<_>>();
            if let Some(aliases) = arg.get_all_aliases() {
                names.extend(aliases);
            }
            for name in names {
                // Clap's generated help flag is handled by the early DisplayHelp
                // return in parse_with_extension_flags, before preprocessing.
                if name != "help" && known_long_option(name).is_none() {
                    missing.push(name.to_string());
                }
            }
        }
        missing.sort();
        missing.dedup();
        assert!(
            missing.is_empty(),
            "top-level Clap options missing from extension pre-parser: {missing:?}"
        );
    }

    #[test]
    fn command_factory_preparser_preserves_arity_subcommands_and_unknown_extension_flags() {
        let wait_spec = known_long_option("wait-async").expect("wait-async derived from Clap");
        assert!(!wait_spec.takes_value && !wait_spec.optional_value);
        let model_spec = known_long_option("model").expect("model derived from Clap");
        assert!(model_spec.takes_value && !model_spec.optional_value);
        let list_models_spec =
            known_long_option("list-models").expect("list-models derived from Clap");
        assert!(list_models_spec.takes_value && list_models_spec.optional_value);
        assert!(known_long_option("unknown-ext-flag").is_none());

        // Mixed native `--wait-async` + unknown `--custom-ext=42` flag:
        let mixed = parse_with_extension_flags(
            [
                "pi",
                "-p",
                "--wait-async",
                "--custom-ext=42",
                "check background jobs",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        )
        .expect("mixed wait-async + extension flag");
        assert!(mixed.cli.wait_async);
        assert_eq!(
            mixed.extension_flags,
            vec![ExtensionCliFlag {
                name: "custom-ext".to_string(),
                value: Some("42".to_string()),
            }]
        );

        // Subcommand options (`doctor --only`) must never be extracted as extension flags:
        let doctor_parsed = parse_with_extension_flags(
            ["pi", "doctor", "--only", "config"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        )
        .expect("doctor --only subcommand");
        assert!(doctor_parsed.extension_flags.is_empty());
        assert!(matches!(
            doctor_parsed.cli.command,
            Some(Commands::Doctor { .. })
        ));
    }

    #[test]
    fn persist_models_requires_fetch_models() {
        let error = Cli::try_parse_from(["pi", "--persist-models"])
            .expect_err("persist-models without fetch-models must be rejected");
        assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
    }

    // ── 5b. --list-providers (bool) ────────────────────────────────────

    #[test]
    fn list_providers_not_set() {
        let cli = Cli::parse_from(["pi"]);
        assert!(!cli.list_providers);
    }

    #[test]
    fn list_providers_set() {
        let cli = Cli::parse_from(["pi", "--list-providers"]);
        assert!(cli.list_providers);
    }

    // ── 6. enabled_tools() method ────────────────────────────────────

    #[test]
    fn default_tools() {
        let cli = Cli::parse_from(["pi"]);
        assert_eq!(
            cli.enabled_tools(&crate::config::Config::default()),
            vec![
                "read",
                "bash",
                "edit",
                "write",
                "grep",
                "find",
                "ls",
                "hashline_edit",
                "web_search",
                "ast_grep",
                "ast_edit",
                "lsp",
                "debug",
                "ask",
                "todo",
                "submit_plan",
                "jobs",
                "hub",
                "current_time",
            ]
        );
    }

    #[test]
    fn custom_tools_list() {
        let cli = Cli::parse_from(["pi", "--tools", "read,grep,find,ls"]);
        assert_eq!(
            cli.enabled_tools(&crate::config::Config::default()),
            vec!["read", "grep", "find", "ls"]
        );
    }

    #[test]
    fn no_tools_flag_returns_empty() {
        let cli = Cli::parse_from(["pi", "--no-tools"]);
        assert!(
            cli.enabled_tools(&crate::config::Config::default())
                .is_empty()
        );
    }

    #[test]
    fn tools_with_spaces_trimmed() {
        let cli = Cli::parse_from(["pi", "--tools", "read, bash, edit"]);
        assert_eq!(
            cli.enabled_tools(&crate::config::Config::default()),
            vec!["read", "bash", "edit"]
        );
    }

    #[test]
    fn tools_ignore_empty_entries_and_duplicates() {
        let cli = Cli::parse_from(["pi", "--tools", "read,, bash,read, ,grep,bash"]);
        assert_eq!(
            cli.enabled_tools(&crate::config::Config::default()),
            vec!["read", "bash", "grep"]
        );
    }

    const OPTIONAL_TOOL_SETTINGS: [(&str, &str); 4] = [
        ("enableEval", "eval"),
        ("enableGithub", "github"),
        ("enableSecurityScan", "security_scan"),
        ("enableSubagent", "subagent"),
    ];

    fn optional_tool_config(enabled: bool) -> crate::config::Config {
        crate::config::Config {
            tools: Some(crate::config::ToolSettings {
                enable_eval: Some(enabled),
                enable_github: Some(enabled),
                enable_security_scan: Some(enabled),
                enable_subagent: Some(enabled),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn configured_default_tools_replace_defaults_and_optional_flags_in_all_modes() {
        let config = serde_json::from_value(serde_json::json!({
            "defaultTools": [" read ", "eval", "read", "", " subagent ", "eval"],
            "tools": {
                "enableEval": false,
                "enableGithub": true,
                "enableSecurityScan": true,
                "enableSubagent": false
            }
        }))
        .expect("configured tool list");
        for args in [
            vec!["pi"],
            vec!["pi", "-p"],
            vec!["pi", "--rpc"],
            vec!["pi", "--acp"],
        ] {
            let cli = Cli::parse_from(args);
            assert_eq!(cli.enabled_tools(&config), ["read", "eval", "subagent"]);
            assert!(!cli.builtin_tools_disabled(&config));
            assert!(!cli.implicit_tools_allowed(&config));
            assert!(
                cli.explicit_tools().is_empty(),
                "settings selection does not promote discoverable tools"
            );
        }
    }

    #[test]
    fn configured_default_tools_respect_off_modes_until_cli_selects_them() {
        let config = serde_json::from_value(serde_json::json!({
            "defaultTools": ["read", "eval", "subagent", "lsp"],
            "tools": {
                "loadMode": {
                    "eval": " OFF ",
                    "subagent": "off",
                    "lsp": "discoverable"
                }
            }
        }))
        .expect("configured tool modes");
        let cli = Cli::parse_from(["pi"]);
        assert_eq!(cli.enabled_tools(&config), ["read", "lsp"]);
        assert!(!cli.implicit_tools_allowed(&config));
        assert!(cli.explicit_tools().is_empty());

        let explicit = Cli::parse_from(["pi", "--tools", "eval,subagent"]);
        assert_eq!(explicit.enabled_tools(&config), ["eval", "subagent"]);
        assert_eq!(explicit.explicit_tools(), ["eval", "subagent"]);
        assert!(explicit.implicit_tools_allowed(&config));
    }

    #[test]
    fn empty_configured_default_tools_disable_builtins_and_implicit_additions() {
        for names in [vec![], vec![" ", "\t", "\n"]] {
            let config = crate::config::Config {
                default_tools: Some(names.into_iter().map(str::to_string).collect()),
                ..optional_tool_config(true)
            };
            let cli = Cli::parse_from(["pi"]);
            assert!(cli.enabled_tools(&config).is_empty());
            assert!(cli.builtin_tools_disabled(&config));
            assert!(!cli.implicit_tools_allowed(&config));

            let explicit = Cli::parse_from(["pi", "--tools", "read,bash"]);
            assert_eq!(explicit.enabled_tools(&config), ["read", "bash"]);
            assert!(!explicit.builtin_tools_disabled(&config));
            assert!(explicit.implicit_tools_allowed(&config));
        }
    }

    #[test]
    fn explicit_cli_lists_and_disable_flags_override_default_tools() {
        let config = crate::config::Config {
            default_tools: Some(vec!["eval".to_string(), "subagent".to_string()]),
            ..optional_tool_config(true)
        };
        for (args, expected) in [
            (
                vec!["pi", "--tools", "read, read,grep"],
                vec!["read", "grep"],
            ),
            (vec!["pi", "--tools=github"], vec!["github"]),
            (vec!["pi", "--tools", " ,\t, "], vec![]),
            (vec!["pi", "--no-tools"], vec![]),
            (vec!["pi", "--no-tools", "--tools", "read"], vec![]),
        ] {
            let cli = Cli::parse_from(args);
            assert_eq!(cli.enabled_tools(&config), expected);
            assert_eq!(cli.builtin_tools_disabled(&config), expected.is_empty());
            assert_eq!(cli.implicit_tools_allowed(&config), !expected.is_empty());
        }
    }

    #[test]
    fn default_tool_selection_does_not_weaken_native_child_ceilings() {
        let config = crate::config::Config {
            default_tools: Some(vec!["eval".to_string(), "github".to_string()]),
            ..optional_tool_config(true)
        };
        let cli = Cli::parse_from(["pi", "--tools", "read", "--no-implicit-tools"]);
        assert_eq!(cli.enabled_tools(&config), ["read"]);
        assert!(!cli.builtin_tools_disabled(&config));
        assert!(!cli.implicit_tools_allowed(&config));
        assert!(cli.explicit_tools().is_empty());

        let ordinary = Cli::parse_from(["pi"]);
        let config = optional_tool_config(true);
        assert!(ordinary.implicit_tools_allowed(&config));
        assert!(!ordinary.builtin_tools_disabled(&config));
    }

    #[test]
    fn optional_tools_remain_disabled_unless_configured() {
        let cli = Cli::parse_from(["pi"]);
        for config in [
            crate::config::Config::default(),
            optional_tool_config(false),
        ] {
            assert_eq!(
                cli.enabled_tools(&config),
                crate::xdev::default_enabled_tools()
            );
        }
    }

    #[test]
    fn each_optional_tool_can_be_enabled_independently() {
        let cli = Cli::parse_from(["pi"]);
        for (setting, name) in OPTIONAL_TOOL_SETTINGS {
            let config = serde_json::from_value(serde_json::json!({
                "tools": { (setting): true }
            }))
            .expect("optional tool config");
            let mut expected = crate::xdev::default_enabled_tools();
            expected.push(name);
            assert_eq!(cli.enabled_tools(&config), expected, "{setting}");
        }
    }

    #[test]
    fn explicit_tools_override_configured_opt_ins_even_when_equal_to_defaults() {
        let config = optional_tool_config(true);
        let defaults = crate::xdev::default_enabled_tools().join(",");
        let cli = Cli::parse_from(["pi", "--tools", defaults.as_str()]);
        assert!(cli.tools.is_some());
        assert_eq!(
            cli.enabled_tools(&config),
            crate::xdev::default_enabled_tools()
        );

        for args in [vec!["pi", "--tools", "read"], vec!["pi", "--tools=read"]] {
            let cli = Cli::parse_from(args);
            assert_eq!(cli.enabled_tools(&config), ["read"]);
        }
    }

    #[test]
    fn explicit_optional_tools_override_disabled_settings_and_are_deduplicated() {
        let config = optional_tool_config(false);
        let cli = Cli::parse_from([
            "pi",
            "--tools",
            "eval, github,security_scan,subagent,eval, ,github",
        ]);
        assert_eq!(
            cli.enabled_tools(&config),
            ["eval", "github", "security_scan", "subagent"]
        );
    }

    #[test]
    fn empty_and_disabled_cli_selections_suppress_configured_opt_ins() {
        let config = optional_tool_config(true);
        for args in [
            vec!["pi", "--tools", ""],
            vec!["pi", "--tools=,"],
            vec!["pi", "--no-tools"],
            vec![
                "pi",
                "--no-tools",
                "--tools",
                "eval,github,security_scan,subagent",
            ],
        ] {
            let cli = Cli::parse_from(args);
            assert!(cli.enabled_tools(&config).is_empty());
        }
    }

    #[test]
    fn extension_flag_preprocessing_preserves_explicit_tool_selection() {
        let config = optional_tool_config(true);
        let defaults = crate::xdev::default_enabled_tools().join(",");
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--custom-extension-flag".to_string(),
            format!("--tools={defaults}"),
        ])
        .expect("parse explicit selection with extension flag");
        assert_eq!(parsed.extension_flags.len(), 1);
        assert_eq!(
            parsed.cli.enabled_tools(&config),
            crate::xdev::default_enabled_tools()
        );
    }

    #[test]
    fn configured_optional_tools_reach_the_existing_registry_once() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let config = optional_tool_config(true);
        let cli = Cli::parse_from(["pi"]);
        let registry =
            crate::tools::ToolRegistry::new(&cli.enabled_tools(&config), cwd.path(), Some(&config));

        for (_, name) in OPTIONAL_TOOL_SETTINGS {
            assert!(registry.get(name).is_some(), "{name} must be registered");
            assert_eq!(
                registry
                    .tools()
                    .iter()
                    .filter(|tool| tool.name() == name)
                    .count(),
                1,
                "{name} must be registered once"
            );
        }
        for name in ["eval", "github", "security_scan"] {
            assert!(registry.is_discoverable(name), "{name}");
        }

        // The registry must not independently add configured tools to an
        // explicit restricted selection (SDKs and native children use this).
        let cli = Cli::parse_from(["pi", "--tools", "read"]);
        let registry =
            crate::tools::ToolRegistry::new(&cli.enabled_tools(&config), cwd.path(), Some(&config));
        for (_, name) in OPTIONAL_TOOL_SETTINGS {
            assert!(registry.get(name).is_none(), "{name} must remain excluded");
        }
    }

    #[test]
    fn load_modes_do_not_grant_optional_tool_activation() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let cli = Cli::parse_from(["pi"]);
        for (setting, name) in OPTIONAL_TOOL_SETTINGS {
            for tools in [
                serde_json::json!({ "loadMode": { (name): "essential" } }),
                serde_json::json!({ (setting): false, "loadMode": { (name): "essential" } }),
            ] {
                let config = serde_json::from_value(serde_json::json!({ "tools": tools }))
                    .expect("load mode config");
                let enabled = cli.enabled_tools(&config);
                assert!(!enabled.contains(&name), "{setting}");
                let registry = crate::tools::ToolRegistry::new(&enabled, cwd.path(), Some(&config));
                assert!(registry.get(name).is_none(), "{name}");
            }
        }
    }

    #[test]
    fn native_tool_ceiling_requires_and_preserves_explicit_selection() {
        let error = Cli::try_parse_from(["pi", "--no-implicit-tools"])
            .expect_err("a child tool ceiling requires a selected list");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert!(error.to_string().contains("--tools"));
        assert!(!Cli::parse_from(["pi"]).no_implicit_tools);

        let config = optional_tool_config(true);
        for tools in ["read", "eval,github", "", " , , "] {
            let cli = Cli::parse_from(["pi", "--no-implicit-tools", "--tools", tools]);
            assert!(cli.no_implicit_tools);
            let ordinary = Cli::parse_from(["pi", "--tools", tools]);
            assert_eq!(cli.enabled_tools(&config), ordinary.enabled_tools(&config));
        }
        let cli = Cli::parse_from([
            "pi",
            "--no-implicit-tools",
            "--tools",
            "read,eval",
            "--no-tools",
        ]);
        assert!(cli.builtin_tools_disabled(&config));
        assert!(cli.enabled_tools(&config).is_empty());
    }

    #[test]
    fn native_tool_ceiling_survives_extension_flag_preprocessing() {
        for extension in [None, Some("--fixture-mode=fast")] {
            let mut args = vec!["pi", "--tools", "read", "--no-implicit-tools"];
            if let Some(flag) = extension {
                args.push(flag);
            }
            args.push("inspect");
            let parsed = parse_with_extension_flags(args.into_iter().map(str::to_string).collect())
                .expect("native tool policy must survive the real parser");
            assert!(parsed.cli.no_implicit_tools);
            assert_eq!(parsed.cli.tools.as_deref(), Some("read"));
            assert_eq!(parsed.cli.message_args(), ["inspect"]);
            let expected = extension.map(|_| ExtensionCliFlag {
                name: "fixture-mode".to_string(),
                value: Some("fast".to_string()),
            });
            assert_eq!(
                parsed.extension_flags,
                expected.into_iter().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn explicit_builtin_disable_policy_normalizes_empty_lists() {
        let config = optional_tool_config(true);
        for (args, disabled) in [
            (vec!["pi"], false),
            (vec!["pi", "--tools", "read, ,"], false),
            (vec!["pi", "--tools", "unknown-tool"], false),
            (vec!["pi", "--tools", ""], true),
            (vec!["pi", "--tools", " ,\t,\n "], true),
            (vec!["pi", "--tools=, ,"], true),
            (vec!["pi", "--no-tools", "--tools", "read"], true),
        ] {
            let cli = Cli::parse_from(args);
            assert_eq!(cli.builtin_tools_disabled(&config), disabled);
            if disabled {
                assert!(cli.enabled_tools(&config).is_empty());
            }
        }
    }

    #[test]
    fn configured_off_removes_default_tools_unless_cli_selects_them() {
        let cwd = tempfile::tempdir().expect("tempdir");
        let config = serde_json::from_value(serde_json::json!({
            "tools": { "loadMode": { "bash": "off" } }
        }))
        .expect("load mode config");
        let cli = Cli::parse_from(["pi"]);
        let enabled = cli.enabled_tools(&config);
        assert!(!enabled.contains(&"bash"));
        let registry = crate::tools::ToolRegistry::new(&enabled, cwd.path(), Some(&config));
        assert!(registry.get("bash").is_none());

        let defaults = crate::xdev::default_enabled_tools().join(",");
        for explicit in ["bash", defaults.as_str()] {
            let cli = Cli::parse_from(["pi", "--tools", explicit]);
            let enabled = cli.enabled_tools(&config);
            assert!(enabled.contains(&"bash"));
            let registry = crate::tools::ToolRegistry::new(&enabled, cwd.path(), Some(&config));
            assert!(registry.get("bash").is_some());
            if explicit == defaults.as_str() {
                assert_eq!(enabled, crate::xdev::default_enabled_tools());
            }
        }
    }

    #[test]
    fn configured_off_optional_tools_are_unavailable_unless_cli_selects_them() {
        let cwd = tempfile::tempdir().expect("tempdir");
        for (setting, name) in OPTIONAL_TOOL_SETTINGS {
            let config = serde_json::from_value(serde_json::json!({
                "tools": { (setting): true, "loadMode": { (name): " OFF " } }
            }))
            .expect("optional tool off config");
            let cli = Cli::parse_from(["pi"]);
            let enabled = cli.enabled_tools(&config);
            assert!(!enabled.contains(&name), "{name}");
            let registry = crate::tools::ToolRegistry::new(&enabled, cwd.path(), Some(&config));
            assert!(registry.get(name).is_none(), "{name}");
            assert!(!registry.tools().iter().any(|tool| tool.name() == name));
            assert!(
                !registry
                    .discoverable_index()
                    .iter()
                    .any(|(tool, _)| tool == name)
            );

            let explicit = format!("read,{name}");
            let cli = Cli::parse_from(["pi", "--tools", explicit.as_str()]);
            assert_eq!(cli.enabled_tools(&config), ["read", name]);
            let registry = crate::tools::ToolRegistry::new(
                &cli.enabled_tools(&config),
                cwd.path(),
                Some(&config),
            );
            assert!(registry.get(name).is_some(), "explicit {name}");
        }
    }

    #[test]
    fn absent_and_unknown_load_modes_do_not_cancel_opt_in_activation() {
        let cli = Cli::parse_from(["pi"]);
        let mut config = optional_tool_config(true);
        let expected = cli
            .enabled_tools(&config)
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        assert!(
            expected.iter().any(|name| name == "subagent"),
            "default Off is not a settings veto"
        );
        config.tools.as_mut().expect("tool settings").load_mode = Some(
            ["bash", "eval", "github", "security_scan", "subagent"]
                .into_iter()
                .map(|name| (name.to_string(), "not-a-load-mode".to_string()))
                .collect(),
        );
        assert_eq!(cli.enabled_tools(&config), expected);
    }

    #[test]
    fn implicit_off_modes_are_distinct_from_disabling_all_builtins() {
        let cli = Cli::parse_from(["pi"]);
        let config = crate::config::Config {
            tools: Some(crate::config::ToolSettings {
                load_mode: Some(
                    crate::xdev::default_enabled_tools()
                        .into_iter()
                        .map(|name| (name.to_string(), "off".to_string()))
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(cli.enabled_tools(&config).is_empty());
        assert!(!cli.builtin_tools_disabled(&config));
    }

    // ── 7. Invalid inputs ────────────────────────────────────────────

    #[test]
    fn unknown_flag_rejected() {
        let result = Cli::try_parse_from(["pi", "--nonexistent"]);
        assert!(result.is_err());
    }

    #[test]
    fn invalid_mode_rejected() {
        let result = Cli::try_parse_from(["pi", "--mode", "xml"]);
        assert!(result.is_err());
    }

    #[test]
    fn install_without_source_rejected() {
        let result = Cli::try_parse_from(["pi", "install"]);
        assert!(result.is_err());
    }

    #[test]
    fn remove_without_source_rejected() {
        let result = Cli::try_parse_from(["pi", "remove"]);
        assert!(result.is_err());
    }

    #[test]
    fn invalid_subcommand_option_rejected() {
        let result = Cli::try_parse_from(["pi", "install", "--bogus", "npm:pkg"]);
        assert!(result.is_err());
    }

    #[test]
    fn extension_flags_are_extracted_in_second_pass_parse() {
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--extension-plan".to_string(),
            "ship it".to_string(),
            "--model".to_string(),
            "gpt-4o".to_string(),
        ])
        .expect("parse with extension flags");

        assert_eq!(parsed.cli.model.as_deref(), Some("gpt-4o"));
        assert_eq!(parsed.extension_flags.len(), 1);
        assert_eq!(parsed.extension_flags[0].name, "extension-plan");
        assert_eq!(parsed.extension_flags[0].value.as_deref(), Some("ship it"));
    }

    #[test]
    fn extension_bool_flag_without_value_is_supported() {
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--dry-run".to_string(),
            "--print".to_string(),
            "hello".to_string(),
        ])
        .expect("parse extension bool flag");

        assert!(parsed.cli.print);
        assert_eq!(parsed.extension_flags.len(), 1);
        assert_eq!(parsed.extension_flags[0].name, "dry-run");
        assert!(parsed.extension_flags[0].value.is_none());
    }

    #[test]
    fn extension_flag_accepts_negative_integer_value() {
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--temperature".to_string(),
            "-1".to_string(),
            "--print".to_string(),
            "hello".to_string(),
        ])
        .expect("parse negative integer value");

        assert!(parsed.cli.print);
        assert_eq!(parsed.extension_flags.len(), 1);
        assert_eq!(parsed.extension_flags[0].name, "temperature");
        assert_eq!(parsed.extension_flags[0].value.as_deref(), Some("-1"));
    }

    #[test]
    fn extension_flag_accepts_negative_float_value() {
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--temperature".to_string(),
            "-0.25".to_string(),
            "--print".to_string(),
            "hello".to_string(),
        ])
        .expect("parse negative float value");

        assert!(parsed.cli.print);
        assert_eq!(parsed.extension_flags.len(), 1);
        assert_eq!(parsed.extension_flags[0].name, "temperature");
        assert_eq!(parsed.extension_flags[0].value.as_deref(), Some("-0.25"));
    }

    #[test]
    fn parse_with_extension_flags_recognizes_session_durability_as_builtin() {
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--session-durability".to_string(),
            "throughput".to_string(),
            "--print".to_string(),
            "hello".to_string(),
        ])
        .expect("parse with session durability");

        assert_eq!(parsed.cli.session_durability.as_deref(), Some("throughput"));
        assert!(parsed.extension_flags.is_empty());
        assert!(parsed.cli.print);
    }

    #[test]
    fn cost_limits_are_validated_builtin_flags_and_preserve_the_prompt() {
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--warn-cost".to_string(),
            "0.25".to_string(),
            "--max-cost=2.50".to_string(),
            "--print".to_string(),
            "hello".to_string(),
        ])
        .expect("cost flags");
        assert_eq!(parsed.cli.warn_cost, Some(0.25));
        assert_eq!(parsed.cli.max_cost, Some(2.5));
        assert_eq!(parsed.cli.message_args(), vec!["hello"]);
        assert!(parsed.extension_flags.is_empty());
        for flag in ["--warn-cost", "--max-cost"] {
            for amount in ["0", "-1", "NaN", "inf", "1e999", "money"] {
                assert!(Cli::try_parse_from(["pi", &format!("{flag}={amount}")]).is_err());
            }
        }
    }

    #[test]
    fn parse_with_extension_flags_recognizes_no_mouse_capture_as_builtin() {
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--no-mouse-capture".to_string(),
            "--extension-plan".to_string(),
            "ship-it".to_string(),
            "--print".to_string(),
            "hello".to_string(),
        ])
        .expect("parse with no-mouse-capture and extension flag");

        assert!(parsed.cli.no_mouse_capture);
        assert!(parsed.cli.print);
        assert_eq!(parsed.cli.message_args(), vec!["hello"]);
        assert_eq!(parsed.extension_flags.len(), 1);
        assert_eq!(parsed.extension_flags[0].name, "extension-plan");
        assert_eq!(parsed.extension_flags[0].value.as_deref(), Some("ship-it"));
    }

    #[test]
    fn extension_flag_parser_does_not_bypass_subcommand_validation() {
        let result = parse_with_extension_flags(vec![
            "pi".to_string(),
            "install".to_string(),
            "--bogus".to_string(),
            "pkg".to_string(),
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn extension_flags_survive_short_cluster_ending_in_e() {
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "-pe".to_string(),
            "ext.js".to_string(),
            "--extension-plan".to_string(),
            "ship-it".to_string(),
            "hello".to_string(),
        ])
        .expect("parse short cluster with extension");

        assert!(parsed.cli.print);
        assert_eq!(parsed.cli.extension, vec!["ext.js".to_string()]);
        assert_eq!(parsed.cli.message_args(), vec!["hello"]);
        assert_eq!(parsed.extension_flags.len(), 1);
        assert_eq!(parsed.extension_flags[0].name, "extension-plan");
        assert_eq!(parsed.extension_flags[0].value.as_deref(), Some("ship-it"));
    }

    #[test]
    fn extension_flags_after_message_args_are_extracted() {
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "hello".to_string(),
            "--extension-plan".to_string(),
            "ship-it".to_string(),
        ])
        .expect("parse extension flag after message");

        assert_eq!(parsed.cli.message_args(), vec!["hello"]);
        assert_eq!(parsed.extension_flags.len(), 1);
        assert_eq!(parsed.extension_flags[0].name, "extension-plan");
        assert_eq!(parsed.extension_flags[0].value.as_deref(), Some("ship-it"));
    }

    #[test]
    fn extension_flag_inline_value_matches_separate_value() {
        let separate = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--extension-plan".to_string(),
            "ship-it".to_string(),
            "--print".to_string(),
            "hello".to_string(),
        ])
        .expect("parse separate extension flag");

        let inline = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--extension-plan=ship-it".to_string(),
            "--print".to_string(),
            "hello".to_string(),
        ])
        .expect("parse inline extension flag");

        assert_eq!(separate.cli.print, inline.cli.print);
        assert_eq!(separate.cli.message_args(), inline.cli.message_args());
        assert_eq!(separate.extension_flags, inline.extension_flags);
    }

    #[test]
    fn root_subcommands_constant_matches_clap_parser() {
        let mut actual = Cli::command()
            .get_subcommands()
            .map(|command| command.get_name().to_string())
            .collect::<Vec<_>>();
        actual.sort();

        let mut expected = ROOT_SUBCOMMANDS
            .iter()
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>();
        expected.sort();

        assert_eq!(expected, actual);
    }

    // ── 8. Multiple append flags ─────────────────────────────────────

    #[test]
    fn multiple_extensions() {
        let cli = Cli::parse_from([
            "pi",
            "--extension",
            "ext1.js",
            "-e",
            "ext2.js",
            "--extension",
            "ext3.js",
        ]);
        assert_eq!(
            cli.extension,
            vec!["ext1.js", "ext2.js", "ext3.js"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn multiple_skills() {
        let cli = Cli::parse_from(["pi", "--skill", "a.md", "--skill", "b.md"]);
        assert_eq!(
            cli.skill,
            vec!["a.md", "b.md"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn multiple_theme_paths() {
        let cli = Cli::parse_from(["pi", "--theme-path", "a/", "--theme-path", "b/"]);
        assert_eq!(
            cli.theme_path,
            vec!["a/", "b/"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
    }

    // ── 9. Disable-discovery flags ───────────────────────────────────

    #[test]
    fn no_extensions_flag() {
        let cli = Cli::parse_from(["pi", "--no-extensions"]);
        assert!(cli.no_extensions);
    }

    #[test]
    fn no_mcp_survives_preprocessing_and_keeps_other_tools_enabled() {
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--no-mcp".to_string(),
            "--mcp-config".to_string(),
            "ignored.json".to_string(),
            "-p".to_string(),
            "hello".to_string(),
        ])
        .expect("parse --no-mcp");
        assert!(parsed.cli.no_mcp);
        assert!(!parsed.cli.no_tools);
        assert!(!parsed.cli.no_extensions);
        assert!(parsed.extension_flags.is_empty());
        assert!(!Cli::parse_from(["pi"]).no_mcp);
    }

    #[test]
    fn native_child_fallback_policy_survives_extension_flag_preprocessing() {
        let policy = crate::failover::ChildFallbackPolicy::capture(
            &crate::config::Config::default(),
            crate::models::ModelRole::Task,
            &[],
        )
        .to_cli_arg()
        .unwrap();
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--subagent-fallback-policy".to_string(),
            policy,
            "--mode".to_string(),
            "json".to_string(),
            "--print".to_string(),
            "Task: finish delegated work".to_string(),
        ])
        .unwrap();
        assert!(parsed.extension_flags.is_empty());
        assert!(parsed.cli.subagent_fallback_policy.is_some());
        assert!(Cli::try_parse_from(["pi", "--subagent-fallback-policy", "{}"]).is_err());
    }

    #[test]
    fn trust_flag() {
        let cli = Cli::parse_from(["pi", "--trust"]);
        assert!(cli.trust);
        let cli = Cli::parse_from(["pi"]);
        assert!(!cli.trust);
    }

    #[test]
    fn trust_flag_is_builtin_not_extension_flag() {
        let parsed = parse_with_extension_flags(vec![
            "pi".to_string(),
            "--trust".to_string(),
            "-p".to_string(),
            "hello".to_string(),
        ])
        .expect("parse --trust with print mode");
        assert!(parsed.cli.trust, "--trust must survive preprocessing");
        assert!(
            parsed.extension_flags.is_empty(),
            "--trust must not be extracted as an extension flag"
        );
    }

    #[test]
    fn no_skills_flag() {
        let cli = Cli::parse_from(["pi", "--no-skills"]);
        assert!(cli.no_skills);
        // gh #216: skills and context files are independent switches.
        assert!(!cli.no_context_files);
    }

    #[test]
    fn no_context_files_flag() {
        let cli = Cli::parse_from(["pi", "--no-context-files"]);
        assert!(cli.no_context_files);
        assert!(!cli.no_skills);
    }

    #[test]
    fn no_context_files_flag_is_not_diverted_to_extension_flags() {
        let args: Vec<String> = vec!["pi".to_string(), "--no-context-files".to_string()];
        let (kept, extracted) = preprocess_extension_flags(&args);
        assert!(extracted.is_empty());
        assert_eq!(kept, args);
    }

    #[test]
    fn no_prompt_templates_flag() {
        let cli = Cli::parse_from(["pi", "--no-prompt-templates"]);
        assert!(cli.no_prompt_templates);
    }

    // ── 10. Defaults ─────────────────────────────────────────────────

    #[test]
    fn bare_invocation_defaults() {
        let cli = Cli::parse_from(["pi"]);
        assert!(!cli.version);
        assert!(!cli.r#continue);
        assert!(!cli.resume);
        assert!(!cli.print);
        assert!(!cli.verbose);
        assert!(!cli.no_session);
        assert!(!cli.no_migrations);
        assert!(!cli.no_tools);
        assert!(!cli.no_extensions);
        assert!(!cli.no_skills);
        assert!(!cli.no_context_files);
        assert!(!cli.no_prompt_templates);
        assert!(!cli.no_themes);
        assert!(cli.provider.is_none());
        assert!(cli.model.is_none());
        assert!(cli.api_key.is_none());
        assert!(cli.thinking.is_none());
        assert!(cli.session.is_none());
        assert!(cli.session_dir.is_none());
        assert!(cli.mode.is_none());
        assert!(cli.export.is_none());
        assert!(cli.system_prompt.is_none());
        assert!(cli.append_system_prompt.is_none());
        assert!(cli.list_models.is_none());
        assert!(cli.command.is_none());
        assert!(cli.args.is_empty());
        // The bare-invocation default must stay in lockstep with the
        // canonical default-enabled tool list.
        assert!(cli.tools.is_none());
        assert_eq!(
            cli.enabled_tools(&crate::config::Config::default()),
            crate::xdev::default_enabled_tools()
        );
    }

    // ── 11. Combined flags ───────────────────────────────────────────

    #[test]
    fn print_mode_with_model_and_thinking() {
        let cli = Cli::parse_from([
            "pi",
            "-p",
            "--model",
            "gpt-4o",
            "--thinking",
            "high",
            "solve this problem",
        ]);
        assert!(cli.print);
        assert_eq!(cli.model.as_deref(), Some("gpt-4o"));
        assert_eq!(cli.thinking.as_deref(), Some("high"));
        assert_eq!(cli.message_args(), vec!["solve this problem"]);
    }

    // ── 12. Extension policy flag ───────────────────────────────────

    #[test]
    fn extension_policy_flag_parses() {
        let cli = Cli::parse_from(["pi", "--extension-policy", "safe"]);
        assert_eq!(cli.extension_policy.as_deref(), Some("safe"));
    }

    #[test]
    fn extension_policy_flag_permissive() {
        let cli = Cli::parse_from(["pi", "--extension-policy", "permissive"]);
        assert_eq!(cli.extension_policy.as_deref(), Some("permissive"));
    }

    #[test]
    fn extension_policy_flag_balanced() {
        let cli = Cli::parse_from(["pi", "--extension-policy", "balanced"]);
        assert_eq!(cli.extension_policy.as_deref(), Some("balanced"));
    }

    #[test]
    fn extension_policy_flag_absent() {
        let cli = Cli::parse_from(["pi"]);
        assert!(cli.extension_policy.is_none());
    }

    #[test]
    fn explain_extension_policy_flag_parses() {
        let cli = Cli::parse_from(["pi", "--explain-extension-policy"]);
        assert!(cli.explain_extension_policy);
    }

    // ── 13. Repair policy flag ──────────────────────────────────────

    #[test]
    fn repair_policy_flag_parses() {
        let cli = Cli::parse_from(["pi", "--repair-policy", "auto-safe"]);
        assert_eq!(cli.repair_policy.as_deref(), Some("auto-safe"));
    }

    #[test]
    fn repair_policy_flag_off() {
        let cli = Cli::parse_from(["pi", "--repair-policy", "off"]);
        assert_eq!(cli.repair_policy.as_deref(), Some("off"));
    }

    #[test]
    fn repair_policy_flag_absent() {
        let cli = Cli::parse_from(["pi"]);
        assert!(cli.repair_policy.is_none());
    }

    #[test]
    fn explain_repair_policy_flag_parses() {
        let cli = Cli::parse_from(["pi", "--explain-repair-policy"]);
        assert!(cli.explain_repair_policy);
    }

    // ── 14. CLI parity: every TS flag is parseable ──────────────────
    //
    // Reference: legacy_pi_mono_code/.../cli/args.ts
    // This test validates that all flags from the TypeScript CLI are
    // accepted by the Rust CLI parser (DROPIN-141 / bd-3meug).

    #[test]
    fn ts_parity_all_shared_flags_parse() {
        // Every flag from the TS args.ts that Rust must support.
        let cli = Cli::parse_from([
            "pi",
            "--provider",
            "anthropic",
            "--model",
            "claude-sonnet-4-5",
            "--api-key",
            "sk-test",
            "--system-prompt",
            "You are helpful.",
            "--append-system-prompt",
            "Extra context.",
            "--continue",
            "--session",
            "/tmp/sess",
            "--session-dir",
            "/tmp/sessdir",
            "--no-session",
            "--mode",
            "json",
            "--print",
            "--verbose",
            "--no-tools",
            "--tools",
            "read,bash",
            "--thinking",
            "high",
            "--extension",
            "ext.js",
            "--no-extensions",
            "--skill",
            "skill.md",
            "--no-skills",
            "--prompt-template",
            "tmpl.md",
            "--no-prompt-templates",
            "--theme",
            "dark",
            "--no-themes",
            "--export",
            "/tmp/out.html",
            "--models",
            "claude*,gpt*",
        ]);

        assert_eq!(cli.provider.as_deref(), Some("anthropic"));
        assert_eq!(cli.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(cli.api_key.as_deref(), Some("sk-test"));
        assert_eq!(cli.system_prompt.as_deref(), Some("You are helpful."));
        assert_eq!(cli.append_system_prompt.as_deref(), Some("Extra context."));
        assert!(cli.r#continue);
        assert_eq!(cli.session.as_deref(), Some("/tmp/sess"));
        assert_eq!(cli.session_dir.as_deref(), Some("/tmp/sessdir"));
        assert!(cli.no_session);
        assert_eq!(cli.mode.as_deref(), Some("json"));
        assert!(cli.print);
        assert!(cli.verbose);
        assert!(cli.no_tools);
        assert_eq!(cli.tools.as_deref(), Some("read,bash"));
        assert_eq!(cli.thinking.as_deref(), Some("high"));
        assert_eq!(cli.extension, vec!["ext.js"]);
        assert!(cli.no_extensions);
        assert_eq!(cli.skill, vec!["skill.md"]);
        assert!(cli.no_skills);
        assert_eq!(cli.prompt_template, vec!["tmpl.md"]);
        assert!(cli.no_prompt_templates);
        assert_eq!(cli.theme.as_deref(), Some("dark"));
        assert!(cli.no_themes);
        assert_eq!(cli.export.as_deref(), Some("/tmp/out.html"));
        assert_eq!(cli.models.as_deref(), Some("claude*,gpt*"));
    }

    #[test]
    fn ts_parity_short_flags_match() {
        // TS short flags: -c (continue), -r (resume), -p (print),
        // -e (extension), -v (version), -h (help)
        let cli = Cli::parse_from(["pi", "-c", "-p", "-e", "ext.js"]);
        assert!(cli.r#continue);
        assert!(cli.print);
        assert_eq!(cli.extension, vec!["ext.js"]);

        let cli2 = Cli::parse_from(["pi", "-r"]);
        assert!(cli2.resume);
    }

    #[test]
    fn ts_parity_subcommands() {
        // TS subcommands: install, remove, update, list, config
        let cli = Cli::parse_from(["pi", "install", "npm:my-ext"]);
        assert!(matches!(cli.command, Some(Commands::Install { .. })));

        let cli = Cli::parse_from(["pi", "remove", "npm:my-ext"]);
        assert!(matches!(cli.command, Some(Commands::Remove { .. })));

        let cli = Cli::parse_from(["pi", "update"]);
        assert!(matches!(cli.command, Some(Commands::Update { .. })));

        let cli = Cli::parse_from(["pi", "list"]);
        assert!(matches!(cli.command, Some(Commands::List)));

        let cli = Cli::parse_from(["pi", "config"]);
        assert!(matches!(cli.command, Some(Commands::Config { .. })));
    }

    #[test]
    fn ts_parity_at_file_expansion() {
        let cli = Cli::parse_from(["pi", "-p", "@readme.md", "summarize this"]);
        assert_eq!(cli.file_args(), vec!["readme.md"]);
        assert_eq!(cli.message_args(), vec!["summarize this"]);
    }

    #[test]
    fn ts_parity_list_models_optional_search() {
        // --list-models with optional search term (TS parity)
        let cli = Cli::parse_from(["pi", "--list-models"]);
        assert_eq!(cli.list_models, Some(None));

        let cli = Cli::parse_from(["pi", "--list-models", "sonnet"]);
        assert_eq!(cli.list_models, Some(Some("sonnet".to_string())));
    }

    // ── Property tests ──────────────────────────────────────────────────

    mod proptest_cli {
        use crate::cli::{
            ExtensionCliFlag, ROOT_SUBCOMMANDS, is_known_short_flag, is_negative_numeric_token,
            known_long_option, preprocess_extension_flags, short_flag_expects_value,
        };
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn is_known_short_flag_accepts_known_char_combos(
                combo in prop::sample::select(vec![
                    "-v", "-c", "-r", "-p", "-e",
                    "-vc", "-vp", "-cr", "-vcr", "-vcrpe",
                ]),
            ) {
                assert!(
                    is_known_short_flag(combo),
                    "'{combo}' should be a known short flag"
                );
            }

            #[test]
            fn is_known_short_flag_rejects_unknown_chars(
                c in prop::sample::select(vec!['a', 'b', 'd', 'f', 'g', 'h', 'x', 'z']),
            ) {
                let token  = format!("-{c}");
                assert!(
                    !is_known_short_flag(&token),
                    "'-{c}' should not be a known short flag"
                );
            }

            #[test]
            fn is_known_short_flag_rejects_non_dash_prefix(
                body in "[a-z]{1,5}",
            ) {
                assert!(
                    !is_known_short_flag(&body),
                    "'{body}' without dash should not be a short flag"
                );
            }

            #[test]
            fn is_known_short_flag_rejects_double_dash(
                body in "[vcr]{1,5}",
            ) {
                let token  = format!("--{body}");
                assert!(
                    !is_known_short_flag(&token),
                    "'--{body}' should not be a short flag"
                );
            }

            #[test]
            fn short_flag_expects_value_when_cluster_ends_with_e(
                prefix in prop::sample::select(vec!["", "p", "c", "vp"]),
            ) {
                let token = format!("-{prefix}e");
                assert!(
                    short_flag_expects_value(&token),
                    "'{token}' should expect a following value"
                );
            }

            #[test]
            fn short_flag_does_not_expect_value_when_e_has_inline_value(
                suffix in prop::sample::select(vec!["v", "c", "r", "p", "vc"]),
            ) {
                let token = format!("-e{suffix}");
                assert!(
                    !short_flag_expects_value(&token),
                    "'{token}' should treat '{suffix}' as the inline -e value"
                );
            }

            #[test]
            fn is_negative_numeric_token_accepts_negative_integers(
                n in 1..10_000i64,
            ) {
                let token  = format!("-{n}");
                assert!(
                    is_negative_numeric_token(&token),
                    "'{token}' should be a negative numeric token"
                );
            }

            #[test]
            fn is_negative_numeric_token_accepts_negative_floats(
                whole in 0..100u32,
                frac in 1..100u32,
            ) {
                let token  = format!("-{whole}.{frac}");
                assert!(
                    is_negative_numeric_token(&token),
                    "'{token}' should be a negative numeric token"
                );
            }

            #[test]
            fn is_negative_numeric_token_rejects_positive_numbers(
                n in 0..10_000u64,
            ) {
                let token  = n.to_string();
                assert!(
                    !is_negative_numeric_token(&token),
                    "'{token}' (positive) should not be a negative numeric token"
                );
            }

            #[test]
            fn is_negative_numeric_token_rejects_non_numeric(
                s in "[a-z]{1,5}",
            ) {
                let token  = format!("-{s}");
                assert!(
                    !is_negative_numeric_token(&token),
                    "'-{s}' should not be a negative numeric token"
                );
            }

            #[test]
            fn preprocess_empty_returns_pi_program_name(_dummy in Just(())) {
                let result = preprocess_extension_flags(&[]);
                assert_eq!(result.0, vec!["pi"]);
                let extracted: &[ExtensionCliFlag] = &result.1;
                assert!(extracted.is_empty());
            }

            #[test]
            fn preprocess_known_flags_never_extracted(
                flag in prop::sample::select(vec![
                    "--version", "--verbose", "--print", "--no-tools",
                    "--no-extensions", "--no-skills", "--no-context-files",
                    "--no-prompt-templates",
                    "--no-mouse-capture", "--rpc", "--list-providers",
                ]),
            ) {
                let args: Vec<String> = vec!["pi".to_string(), flag.to_string()];
                let result = preprocess_extension_flags(&args);
                let extracted: &[ExtensionCliFlag] = &result.1;
                assert!(
                    extracted.is_empty(),
                    "known flag '{flag}' should not be extracted"
                );
                assert!(
                    result.0.contains(&flag.to_string()),
                    "known flag '{flag}' should be in filtered"
                );
            }

            #[test]
            fn preprocess_unknown_flags_are_extracted(
                name in "[a-z]{3,10}".prop_filter(
                    "must not be a known option",
                    |n| known_long_option(n).is_none()
                        && !ROOT_SUBCOMMANDS.contains(&n.as_str()),
                ),
            ) {
                let flag = format!("--{name}");
                let args: Vec<String> = vec!["pi".to_string(), flag.clone()];
                let result = preprocess_extension_flags(&args);
                assert!(
                    !result.0.contains(&flag),
                    "unknown flag '{flag}' should not be in filtered"
                );
                assert_eq!(
                    result.1.len(), 1,
                    "should extract exactly one extension flag"
                );
                assert_eq!(result.1[0].name, name);
            }

            #[test]
            fn preprocess_double_dash_terminates(
                tail_count in 0..5usize,
                tail_token in "[a-z]{1,5}",
            ) {
                let mut args = vec!["pi".to_string(), "--".to_string()];
                for i in 0..tail_count {
                    args.push(format!("--{tail_token}{i}"));
                }
                let result = preprocess_extension_flags(&args);
                let extracted: &[ExtensionCliFlag] = &result.1;
                assert!(
                    extracted.is_empty(),
                    "after --, nothing should be extracted"
                );
                // All tokens should be in filtered
                assert_eq!(result.0.len(), args.len());
            }

            #[test]
            fn preprocess_subcommand_barrier(
                subcommand in prop::sample::select(vec![
                    "install", "remove", "update", "search", "info", "list", "config", "doctor",
                    "migrate", "swarm-progress",
                ]),
            ) {
                let args: Vec<String> = vec![
                    "pi".to_string(),
                    subcommand.to_string(),
                    "--unknown-flag".to_string(),
                ];
                let result = preprocess_extension_flags(&args);
                let extracted: &[ExtensionCliFlag] = &result.1;
                assert!(
                    extracted.is_empty(),
                    "after subcommand '{subcommand}', flags should not be extracted"
                );
                assert_eq!(result.0.len(), 3);
            }

            #[test]
            fn extension_flag_display_name_format(
                name in "[a-z]{1,10}",
            ) {
                let flag = ExtensionCliFlag {
                    name: name.clone(),
                    value: None,
                };
                assert_eq!(
                    flag.display_name(),
                    format!("--{name}"),
                    "display_name should be --name"
                );
            }
        }
    }
}

/// Package management subcommands
#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Install extension/skill/prompt/theme from source
    Install {
        /// Package source (npm:pkg, git:url, or local path)
        source: String,
        /// Install locally (project) instead of globally
        #[arg(short = 'l', long)]
        local: bool,
    },

    /// Remove package from settings
    Remove {
        /// Package source to remove
        source: String,
        /// Remove from local (project) settings
        #[arg(short = 'l', long)]
        local: bool,
    },

    /// Update packages
    Update {
        /// Specific source to update (or all if omitted)
        source: Option<String>,
    },

    /// Refresh extension index cache from remote sources
    #[command(name = "update-index")]
    UpdateIndex,

    /// Manage pi-iso agent worktrees (bd-cv653.5.2)
    #[command(name = "worktree")]
    Worktree {
        /// `list` live agent worktrees or `clean` stale ones
        #[arg(value_parser = ["list", "clean"])]
        action: String,
        /// Reap worktrees older than this many days (clean only, default 1)
        #[arg(long, default_value = "1")]
        older_than_days: u64,
    },

    /// Print shell completion script from the live CLI graph (bd-cv653.7.2)
    #[command(name = "completions")]
    Completions {
        /// bash | zsh | fish
        #[arg(value_parser = ["bash", "zsh", "fish"])]
        shell: String,
    },

    /// Dynamic completion protocol (bd-cv653.7.2): answer candidates for a
    /// value-taking flag from the live registry/session index.
    #[command(name = "__complete", hide = true)]
    Complete {
        /// The flag being completed (`--model`, `--session`, ...). Hyphen
        /// values are allowed because the completed token IS a flag.
        #[arg(allow_hyphen_values = true)]
        flag: String,
        /// Prefix typed so far (may be empty)
        #[arg(default_value = "", allow_hyphen_values = true)]
        prefix: String,
    },

    /// Count tokens in text (or @file) against the active counter
    /// (bd-cv653.7.1) — price a prompt before sending it.
    #[command(name = "token")]
    Token {
        /// Text to count, or @file to read from disk
        input: String,
    },

    /// Render folded profiler stacks (bd-cv653.7.12.1): top functions by
    /// inclusive samples from a `.folded` snapshot.
    #[command(name = "profile")]
    Profile {
        /// Path to a `.folded` snapshot (defaults to the newest under
        /// <agent-dir>/profiles/)
        #[arg(long)]
        input: Option<PathBuf>,
        /// How many top rows to print
        #[arg(long, default_value_t = 25)]
        top: usize,
    },

    /// Aggregate local session usage: tokens/cost by provider, model, day;
    /// tool-call frequency; compactions (bd-cv653.7.7). All local — no
    /// network.
    #[command(name = "stats")]
    Stats {
        /// Only entries at/after this RFC 3339 timestamp (day prefixes work)
        #[arg(long)]
        since: Option<String>,
        /// Only entries at/before this RFC 3339 timestamp (day prefixes work)
        #[arg(long)]
        until: Option<String>,
        /// Only sessions under project dirs whose name contains this text
        #[arg(long)]
        project: Option<String>,
        /// Only assistant messages from this provider
        #[arg(long)]
        provider: Option<String>,
        /// Only assistant messages from this model
        #[arg(long)]
        model: Option<String>,
        /// Output format: text | json | markdown
        #[arg(long, default_value = "text")]
        format: String,
    },

    /// Import a foreign session into a native continuable pi session
    /// (bd-cv653.6.4): Claude Code or Codex JSONL.
    #[command(name = "import")]
    Import {
        /// Import from Claude Code (~/.claude/projects/**/*.jsonl)
        #[arg(long, conflicts_with = "from_codex")]
        from_claude: Option<String>,
        /// Import from Codex (~/.codex/sessions/**/*.jsonl)
        #[arg(long, conflicts_with = "from_claude")]
        from_codex: Option<String>,
    },

    /// Recover readable text from a v3 JSONL session without opening media sidecars.
    ///
    /// Inspection is read-only by default. --session-output explicitly creates a
    /// separate text-only native session with a new identity; it never repairs or
    /// overwrites the source.
    #[command(name = "recover")]
    Recover {
        /// Authoritative version-3 JSONL source.
        source: PathBuf,
        /// Omit one incomplete final JSON object and report its line, byte offset, and size.
        #[arg(long)]
        allow_torn_tail: bool,
        /// Create a new report file. Existing destinations are never replaced.
        #[arg(long, conflicts_with = "session_output")]
        output: Option<PathBuf>,
        /// Create a NEW resumable text-only .jsonl session. Existing files and sidecars are refused.
        #[arg(long, conflicts_with_all = ["output", "json"])]
        session_output: Option<PathBuf>,
        /// Emit the complete machine-readable recovery report.
        #[arg(long, conflicts_with_all = ["active", "branch", "root", "session_output"])]
        json: bool,
        /// Inspect only the source's saved active path. Default inspection shows all records.
        #[arg(long, conflicts_with_all = ["branch", "root", "session_output"])]
        active: bool,
        /// Inspect this exact root-to-entry path, or select it in a new session copy.
        #[arg(long, conflicts_with = "root", value_parser = recovery_entry_id)]
        branch: Option<String>,
        /// Start a new session copy at the root while preserving source history off-path.
        #[arg(
            long,
            requires = "session_output",
            conflicts_with_all = ["active", "branch", "json"]
        )]
        root: bool,
    },

    /// Generate structured cross-session/cross-agent handoff brief (bd-cv653.3.17)
    #[command(name = "handoff")]
    Handoff {
        /// Delivery target: human | bead:<id> | agent:<thread_id>
        #[arg(long, default_value = "human")]
        to: String,
        /// Output file path for markdown brief (sidecar .json written alongside)
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Session ID or session file path (defaults to latest active session)
        #[arg(short, long)]
        session: Option<String>,
        /// Print generated handoff markdown directly to stdout
        #[arg(long)]
        print: bool,
    },

    /// Manage time-traveling stream rules (TTSR) (bd-cv653.3.4)
    #[command(name = "rules")]
    Rules {
        #[command(subcommand)]
        command: RulesCommands,
    },

    /// Manage per-project grievances ledger (bd-cv653.3.4)
    #[command(name = "grievances")]
    Grievances {
        #[command(subcommand)]
        command: GrievancesCommands,
    },

    /// Create dependency-ordered atomic commits from working tree changes (bd-cv653.3.14)
    #[command(name = "commit")]
    Commit {
        /// Dry-run mode: plan and preview atomic commits without writing to git
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Include lockfiles (Cargo.lock, etc.) in commit planning (excluded by default)
        #[arg(long)]
        include_lockfiles: bool,
        /// Automatically stage all untracked files
        #[arg(short = 'a', long)]
        all: bool,
        /// Optional bead / issue reference to annotate conventional commit messages
        #[arg(short = 'b', long)]
        bead: Option<String>,
        /// Optional custom commit message prefix
        #[arg(short = 'm', long)]
        message: Option<String>,
    },

    /// Verified in-place self-updater for Pi binary (bd-cv653.7.10)
    #[command(name = "self-update")]
    SelfUpdate {
        /// Target version to update to (e.g. v0.2.0 or 0.2.0; defaults to latest release)
        #[arg(long)]
        version: Option<String>,
        /// Check for available updates without applying any binary changes
        #[arg(long)]
        check: bool,
    },

    /// Parallel model code review with prioritized findings and a ship verdict
    #[command(name = "review")]
    Review {
        /// Optional checkout, then a Git target / PR / MR, then review focus. Hosted targets accept HTTPS URLs, OWNER/REPO#N, or #N / !N in a checkout
        #[arg(value_name = "CHECKOUT_TARGET_FOCUS")]
        target: Vec<String>,
        /// Additional review instructions (model review only)
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        focus: Option<String>,
        /// Run only local heuristics; do not send code to a model
        #[arg(long)]
        offline: bool,
        /// Fail with non-zero exit code if findings meet or exceed severity (P0, P1, P2)
        #[arg(long, value_name = "SEVERITY")]
        fail_on: Option<String>,
        /// Output format: text (default), json, or markdown
        #[arg(long, default_value = "text", value_parser = ["text", "json", "markdown"])]
        format: String,
        /// Minimum confidence threshold for findings (0.0 to 1.0)
        #[arg(long, default_value_t = 0.70)]
        confidence_threshold: f64,
        /// Maximum number of findings to report
        #[arg(long, default_value_t = 50)]
        max_findings: usize,
        /// Optional path to write output report to
        #[arg(short, long)]
        out: Option<PathBuf>,
    },

    /// Prune stale sessions, artifacts, and caches per retention policy (bd-cv653.7.11)
    #[command(name = "gc")]
    Gc {
        /// Retention window (e.g. 30d, 7d, 24h, or integer days; default: 30d)
        #[arg(long, default_value = "30d")]
        older_than: String,
        /// Number of most recent prunable sessions to preserve per project; named/pinned sessions are always kept and do not consume a slot (default: 5)
        #[arg(long, default_value_t = 5)]
        keep_last: usize,
        /// Include extension transpile caches and temporary runtime caches
        #[arg(long, default_value_t = true)]
        caches: bool,
        /// Perform dry run: analyze and print the reclamation plan without modifying disk (default: true)
        #[arg(long)]
        dry_run: bool,
        /// Confirm destructive sweep and move pruned items to trash
        #[arg(long, short = 'y')]
        yes: bool,
        /// Empty the trash directory permanently
        #[arg(long)]
        empty_trash: bool,
        /// Restore a previously trashed session by filename or ID
        #[arg(long)]
        restore: Option<String>,
        /// Output format: text (default) or json
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
    },

    /// Preview the semantic context bundle Pi would use for a task
    #[command(name = "context-preview")]
    ContextPreview {
        /// Output format: text (default) or json
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
        /// Bead ID to anchor the preview around
        #[arg(long)]
        bead: Option<String>,
        /// Changed path to anchor related context; repeatable
        #[arg(long = "changed-path", action = clap::ArgAction::Append)]
        changed_paths: Vec<String>,
        /// Failing command to match validation context
        #[arg(long = "failing-command")]
        failing_command: Option<String>,
        /// Maximum selected bundle items
        #[arg(long, default_value_t = 24)]
        max_items: usize,
        /// Maximum selected bundle bytes
        #[arg(long, default_value_t = 32 * 1024)]
        max_bytes: u64,
        /// Task query text used to score candidate context
        #[arg(trailing_var_arg = true)]
        query: Vec<String>,
    },

    /// Evaluate a normalized swarm progress SLO snapshot without live mutations
    #[command(name = "swarm-progress")]
    SwarmProgress {
        /// Normalized ProgressSloEvaluationInput JSON to evaluate
        #[arg(long)]
        input: String,
        /// Optional operator baseline; must match input.time_window.comparison_baseline
        #[arg(long)]
        since: Option<String>,
        /// Output format for stdout when no output path is supplied
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
        /// Write schema-governed progress SLO JSON; refuses to overwrite
        #[arg(long = "out-json")]
        out_json: Option<String>,
        /// Write concise progress SLO text; refuses to overwrite
        #[arg(long = "out-text")]
        out_text: Option<String>,
    },

    /// Preview an offline swarm replay trace and policy comparison
    #[command(name = "swarm-replay-preview")]
    SwarmReplayPreview {
        /// Normalized pi.swarm.replay_trace.v1 JSON to replay
        #[arg(long)]
        trace: String,
        /// Baseline policy to compare; repeatable, defaults to all built-in policies
        #[arg(long = "policy", action = clap::ArgAction::Append)]
        policies: Vec<String>,
        /// Output format for stdout when no output path is supplied
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
        /// Write schema-governed preview JSON; refuses to overwrite
        #[arg(long = "out-json")]
        out_json: Option<String>,
        /// Write concise preview text; refuses to overwrite
        #[arg(long = "out-text")]
        out_text: Option<String>,
        /// Override generation timestamp for deterministic fixtures
        #[arg(long = "generated-at")]
        generated_at: Option<String>,
    },

    /// Inspect and mutate validation-broker slot leases
    #[command(name = "validation-broker")]
    ValidationBroker {
        #[command(subcommand)]
        command: ValidationBrokerCommand,
    },

    /// Show detailed information about an extension
    Info {
        /// Extension name or id to look up
        name: String,
    },

    /// Search available extensions by keyword
    Search {
        /// Search query (e.g. "git", "auto commit")
        query: String,
        /// Filter results by tag
        #[arg(long)]
        tag: Option<String>,
        /// Sort results: relevance, name
        #[arg(long, default_value = "relevance")]
        sort: String,
        /// Maximum number of results
        #[arg(long, default_value = "25")]
        limit: usize,
    },

    /// List installed packages
    List,

    /// Open configuration UI
    Config {
        /// Print configuration summary as text (non-interactive)
        #[arg(long)]
        show: bool,
        /// Print path and precedence details only
        #[arg(long)]
        paths: bool,
        /// Print configuration details as JSON
        #[arg(long)]
        json: bool,
    },

    /// Diagnose environment health and extension compatibility
    Doctor {
        /// Extension path to check (omit to check ordinary installation health)
        path: Option<String>,
        /// Output format: text (default), json, markdown
        #[arg(long, default_value = "text")]
        format: String,
        /// Extension policy profile to check against
        #[arg(long)]
        policy: Option<String>,
        /// Automatically fix safe issues (missing dirs, permissions)
        #[arg(long)]
        fix: bool,
        /// Run specific categories: config,dirs,auth,shell,sessions,swarm,extensions (swarm is opt-in)
        #[arg(long)]
        only: Option<String>,
    },

    /// Show provider usage/quota state (bd-cv653.7.4)
    Usage {
        /// Output format: text (default) or json
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
        /// Force live reads (skip the 60s cache)
        #[arg(long)]
        refresh: bool,
    },

    /// Start the local TUI with a supervised browser companion or live terminal view
    #[command(visible_alias = "web-remote")]
    Web {
        /// Mirror the live fullscreen terminal; remote control requires local approval
        #[arg(long)]
        terminal: bool,
        /// Port to bind web server (default: 8080)
        #[arg(long, default_value_t = 8080)]
        port: u16,
        /// Network binding; tailscale and lan require --terminal and TLS (or --allow-insecure-lan)
        #[arg(long, default_value = "loopback", value_parser = ["loopback", "tailscale", "lan", "127.0.0.1", "localhost", "0.0.0.0", "all", "tailnet"])]
        bind: String,
        /// Offer viewing only; otherwise prompts or terminal control require local approval
        #[arg(long)]
        view_only: bool,
        /// Maximum connected viewers: 1-16, or 1-64 with --terminal (default: 4)
        #[arg(long, default_value_t = 4)]
        max_viewers: usize,
        /// PEM certificate chain path for HTTPS/WSS (required on non-loopback bindings unless --allow-insecure-lan is passed)
        #[arg(long, value_name = "PATH")]
        tls_cert: Option<PathBuf>,
        /// PEM private key path for HTTPS/WSS (required on non-loopback bindings unless --allow-insecure-lan is passed)
        #[arg(long, value_name = "PATH")]
        tls_key: Option<PathBuf>,
        /// Explicitly permit cleartext HTTP/WS on non-loopback bindings (LAN/Tailscale) without TLS
        #[arg(long)]
        allow_insecure_lan: bool,
    },

    /// Visual component gallery harness (bd-cv653.9.10)
    Gallery {
        /// Output format: text (default) or json
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
    },

    Migrate {
        /// Path to specific session JSONL file (or directory to migrate all)
        path: String,
        /// Dry-run: validate migration without persisting changes
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ValidationBrokerCommand {
    /// Print current slot-store status without mutating it
    Status {
        /// Append-only validation slot JSONL store
        #[arg(long)]
        store: String,
        /// Output format when no output path is supplied
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
        /// Write schema-governed JSON; refuses to overwrite
        #[arg(long = "out-json")]
        out_json: Option<String>,
        /// Write concise text; refuses to overwrite
        #[arg(long = "out-text")]
        out_text: Option<String>,
        /// Override report timestamp for deterministic fixtures
        #[arg(long = "generated-at")]
        generated_at: Option<String>,
    },

    /// Plan whether to run, narrow, wait, coalesce, or surface a blocker
    Plan {
        /// ValidationAdmissionRequestContext JSON
        #[arg(long)]
        request: String,
        /// ValidationBrokerInputSnapshot JSON
        #[arg(long)]
        inputs: String,
        /// Append-only validation slot JSONL store to inspect
        #[arg(long)]
        store: String,
        /// Optional ValidationAdmissionPolicy JSON
        #[arg(long)]
        policy: Option<String>,
        /// Output format when no output path is supplied
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
        /// Write schema-governed JSON; refuses to overwrite
        #[arg(long = "out-json")]
        out_json: Option<String>,
        /// Write concise text; refuses to overwrite
        #[arg(long = "out-text")]
        out_text: Option<String>,
        /// Override report timestamp for deterministic fixtures
        #[arg(long = "generated-at")]
        generated_at: Option<String>,
    },

    /// Acquire a slot by appending an active lease record
    Acquire {
        /// ValidationSlotRequest JSON
        #[arg(long)]
        request: String,
        /// Append-only validation slot JSONL store
        #[arg(long)]
        store: String,
        /// Lease start timestamp in UTC RFC3339
        #[arg(long = "started-at")]
        started_at: String,
        /// Lease expiry timestamp in UTC RFC3339
        #[arg(long = "expires-at")]
        expires_at: String,
        /// Output format when no output path is supplied
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
        /// Write schema-governed JSON; refuses to overwrite
        #[arg(long = "out-json")]
        out_json: Option<String>,
        /// Write concise text; refuses to overwrite
        #[arg(long = "out-text")]
        out_text: Option<String>,
    },

    /// Renew a slot owned by the caller
    Renew {
        /// Append-only validation slot JSONL store
        #[arg(long)]
        store: String,
        /// Slot ID to renew
        #[arg(long = "slot-id")]
        slot_id: String,
        /// Owning agent name
        #[arg(long)]
        owner: String,
        /// New heartbeat timestamp in UTC RFC3339
        #[arg(long = "heartbeat-at")]
        heartbeat_at: String,
        /// New expiry timestamp in UTC RFC3339
        #[arg(long = "expires-at")]
        expires_at: String,
        /// Output format when no output path is supplied
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
        /// Write schema-governed JSON; refuses to overwrite
        #[arg(long = "out-json")]
        out_json: Option<String>,
        /// Write concise text; refuses to overwrite
        #[arg(long = "out-text")]
        out_text: Option<String>,
    },

    /// Release a slot owned by the caller
    Release {
        /// Append-only validation slot JSONL store
        #[arg(long)]
        store: String,
        /// Slot ID to release
        #[arg(long = "slot-id")]
        slot_id: String,
        /// Owning agent name
        #[arg(long)]
        owner: String,
        /// Release timestamp in UTC RFC3339
        #[arg(long)]
        at: String,
        /// Release reason
        #[arg(long)]
        reason: String,
        /// Output format when no output path is supplied
        #[arg(long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
        /// Write schema-governed JSON; refuses to overwrite
        #[arg(long = "out-json")]
        out_json: Option<String>,
        /// Write concise text; refuses to overwrite
        #[arg(long = "out-text")]
        out_text: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum RulesCommands {
    /// List configured stream rules
    List {
        /// Show global rules in addition to project rules
        #[arg(long)]
        global: bool,
    },
    /// Add a new stream rule
    Add {
        /// Rule identifier (e.g. no-box-leak)
        #[arg(short, long)]
        id: String,
        /// Rule display name
        #[arg(short, long)]
        name: String,
        /// Matching regex pattern
        #[arg(short, long)]
        pattern: String,
        /// Reminder directive body injected on match
        #[arg(short, long)]
        body: String,
        /// Save to global settings (~/.pi/agent/stream-rules.json) instead of project
        #[arg(long)]
        global: bool,
        /// Optional turn cooldown in turns
        #[arg(long)]
        cooldown: Option<usize>,
    },
    /// Remove a stream rule by ID
    Remove {
        /// Rule ID
        id: String,
    },
    /// Test a regex pattern or existing rule against sample text
    Test {
        /// Regex pattern or rule ID
        pattern: String,
        /// Sample text to test against
        sample: String,
    },
    /// Export stream rules as JSON
    Export,
    /// Import stream rules from JSON file or stdin
    Import {
        /// File path or "-" for stdin
        path: String,
        /// Import to global rules
        #[arg(long)]
        global: bool,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum GrievancesCommands {
    /// List recorded grievances
    List,
    /// Record a user complaint / grievance
    Add {
        /// Complaint description
        complaint: String,
    },
    /// Forge a stream rule from a grievance
    ForgeRule {
        /// Grievance ID
        id: String,
    },
}

impl Cli {
    /// Get file arguments (prefixed with @)
    pub fn file_args(&self) -> Vec<&str> {
        self.args
            .iter()
            .filter(|a| a.starts_with('@'))
            .map(|a| a.strip_prefix('@').unwrap_or(a))
            .collect()
    }

    /// Get message arguments (not prefixed with @)
    pub fn message_args(&self) -> Vec<&str> {
        self.args
            .iter()
            .filter(|a| !a.starts_with('@'))
            .map(String::as_str)
            .collect()
    }

    /// Whether the effective selection disables all built-in tools.
    ///
    /// Empty CLI lists and empty or whitespace-only configured lists disable
    /// implicit built-ins too. An explicit CLI list overrides defaultTools,
    /// while `--no-tools` always wins.
    #[must_use]
    pub fn builtin_tools_disabled(&self, config: &crate::config::Config) -> bool {
        self.no_tools
            || match self.tools.as_deref() {
                Some(tools) => tools.split(',').all(|name| name.trim().is_empty()),
                None => config
                    .default_tools
                    .as_ref()
                    .is_some_and(|tools| tools.iter().all(|name| name.trim().is_empty())),
            }
    }

    /// Whether registry construction may add built-ins beyond the selected list.
    ///
    /// A configured defaultTools list is a ceiling. Explicit CLI lists retain
    /// their existing implicit additions unless this is a native child ceiling.
    #[must_use]
    pub fn implicit_tools_allowed(&self, config: &crate::config::Config) -> bool {
        !self.builtin_tools_disabled(config)
            && !self.no_implicit_tools
            && (self.tools.is_some() || config.default_tools.is_none())
    }

    /// Resolve the enabled tool names from CLI selection and effective settings.
    ///
    /// Callers must supply configuration loaded with the workspace-trust
    /// decision. Explicit CLI/SDK lists override defaultTools and optional-tool
    /// flags. A configured list replaces defaults without adding opt-ins.
    /// Settings-selected tools still honor `loadMode: "off"`; explicitly named
    /// CLI tools override that setting.
    pub fn enabled_tools<'a>(&'a self, config: &'a crate::config::Config) -> Vec<&'a str> {
        if self.builtin_tools_disabled(config) {
            return Vec::new();
        }
        if let Some(tools) = &self.tools {
            let mut seen = HashSet::new();
            return tools
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .filter(|name| seen.insert(*name))
                .collect();
        }

        let mut enabled = if let Some(tools) = &config.default_tools {
            let mut seen = HashSet::new();
            tools
                .iter()
                .map(String::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .filter(|name| seen.insert(*name))
                .collect::<Vec<_>>()
        } else {
            let mut enabled = crate::xdev::default_enabled_tools();
            if let Some(settings) = &config.tools {
                for (name, opt_in) in [
                    ("eval", settings.enable_eval),
                    ("github", settings.enable_github),
                    ("security_scan", settings.enable_security_scan),
                    ("subagent", settings.enable_subagent),
                ] {
                    if opt_in == Some(true) && !enabled.contains(&name) {
                        enabled.push(name);
                    }
                }
            }
            enabled
        };
        enabled.retain(|name| {
            crate::xdev::configured_tier(name, Some(config)) != Some(crate::xdev::LoadMode::Off)
        });
        enabled
    }

    /// Tools explicitly named via `--tools` by the operator.
    ///
    /// Returns an empty list when `--tools` was not supplied, when `--no-tools`
    /// or `--tools ""` disables built-ins, or when `--no-implicit-tools` marks
    /// an internal child-agent ceiling.
    #[must_use]
    pub fn explicit_tools(&self) -> Vec<&str> {
        if self.no_tools || self.no_implicit_tools {
            return Vec::new();
        }
        let Some(tools) = &self.tools else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for name in tools.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if !out.contains(&name) {
                out.push(name);
            }
        }
        out
    }
}
