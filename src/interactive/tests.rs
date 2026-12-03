use super::*;
use crate::agent::AgentConfig;
use crate::model::{ContentBlock, StreamEvent, TextContent};
use crate::provider::{Context, Provider, StreamOptions};
use crate::resources::{ResourceCliOptions, ResourceLoader};
use crate::tools::ToolRegistry;
use asupersync::channel::mpsc;
use asupersync::runtime::RuntimeBuilder;
use bubbletea::{KeyMsg, Message, WindowSizeMsg};
use futures::stream;
use serde_json::json;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

struct DummyProvider;

#[async_trait::async_trait]
impl Provider for DummyProvider {
    fn name(&self) -> &'static str {
        "dummy"
    }

    fn api(&self) -> &'static str {
        "dummy"
    }

    fn model_id(&self) -> &'static str {
        "dummy-model"
    }

    async fn stream(
        &self,
        _context: &Context<'_>,
        _options: &StreamOptions,
    ) -> crate::error::Result<
        Pin<Box<dyn futures::Stream<Item = crate::error::Result<StreamEvent>> + Send>>,
    > {
        Ok(Box::pin(stream::empty()))
    }
}

fn test_runtime_handle() -> asupersync::runtime::RuntimeHandle {
    static RT: OnceLock<asupersync::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        RuntimeBuilder::current_thread()
            .build()
            .expect("build asupersync runtime")
    })
    .handle()
}

fn test_model_entry() -> ModelEntry {
    ModelEntry {
        model: crate::provider::Model {
            id: "gpt-5.2".to_string(),
            name: "gpt-5.2".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://example.invalid".to_string(),
            reasoning: true,
            input: vec![crate::provider::InputType::Text],
            cost: crate::provider::ModelCost {
                audio: None,
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            context_window: 128_000,
            max_tokens: 8_192,
            headers: std::collections::HashMap::new(),
        },
        api_key: None,
        headers: std::collections::HashMap::new(),
        auth_header: false,
        compat: None,
        oauth_config: None,
    }
}

fn build_test_app(cwd: PathBuf) -> PiApp {
    let config = Config::default();
    let provider: Arc<dyn Provider> = Arc::new(DummyProvider);
    let agent = Agent::new(
        provider,
        ToolRegistry::new(&[], &cwd, Some(&config)),
        AgentConfig::default(),
    );
    let resources = ResourceLoader::empty(config.enable_skill_commands());
    let resource_cli = ResourceCliOptions {
        no_skills: false,
        no_prompt_templates: false,
        no_extensions: false,
        no_themes: false,
        skill_paths: Vec::new(),
        prompt_paths: Vec::new(),
        extension_paths: Vec::new(),
        theme_paths: Vec::new(),
    };
    let model_entry = test_model_entry();
    let (event_tx, _event_rx) = mpsc::channel(64);

    PiApp::new(
        agent,
        Arc::new(asupersync::sync::Mutex::new(Session::in_memory())),
        config,
        resources,
        resource_cli,
        cwd,
        model_entry.clone(),
        vec![model_entry.clone()],
        vec![model_entry],
        None,
        Vec::new(),
        event_tx,
        test_runtime_handle(),
        false,
        false,
        None,
        Some(KeyBindings::new()),
        Vec::new(),
        Usage::default(),
        None,
    )
}

fn tempdir() -> tempfile::TempDir {
    std::fs::create_dir_all(std::env::temp_dir()).expect("create temp root");
    tempfile::tempdir().expect("tempdir")
}

#[test]
fn prepare_startup_changelog_skips_disk_write_when_persistence_disabled() {
    let dir = tempdir();
    let cwd = dir.path().join("workspace");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let settings_path = dir.path().join("settings.json");
    let mut config = Config {
        last_changelog_version: Some("0.9.0".to_string()),
        ..Config::default()
    };

    let changelog = "## 1.0.0\n- Added startup changelog notices\n\n## 0.9.0\n- Previous release\n";
    let startup = prepare_startup_changelog_with_roots(
        &mut config,
        dir.path(),
        &cwd,
        Some(&settings_path),
        false,
        false,
        "1.0.0",
        || changelog,
    );

    assert_eq!(
        startup,
        Some(StartupChangelog::Full {
            markdown: "## 1.0.0\n- Added startup changelog notices".to_string(),
        })
    );
    assert!(
        !settings_path.exists(),
        "startup construction should not write settings"
    );
    assert_eq!(config.last_changelog_version.as_deref(), Some("1.0.0"));
}

#[test]
fn prepare_startup_changelog_writes_when_persistence_enabled() {
    let dir = tempdir();
    let cwd = dir.path().join("workspace");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    let settings_path = dir.path().join("settings.json");
    let mut config = Config {
        last_changelog_version: Some("0.9.0".to_string()),
        ..Config::default()
    };

    let startup = prepare_startup_changelog_with_roots(
        &mut config,
        dir.path(),
        &cwd,
        Some(&settings_path),
        false,
        true,
        "1.0.0",
        || "## 1.0.0\n- Added startup changelog notices\n\n## 0.9.0\n- Previous release\n",
    );

    assert!(matches!(startup, Some(StartupChangelog::Full { .. })));
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).expect("read settings"))
            .expect("parse settings");
    assert_eq!(saved["lastChangelogVersion"].as_str(), Some("1.0.0"));
}

#[test]
fn extract_file_references_removes_indented_ref_line_without_leaving_blank_whitespace() {
    let dir = tempdir();
    std::fs::write(dir.path().join("notes.txt"), "hi").expect("write file");
    let mut app = build_test_app(dir.path().to_path_buf());

    let (cleaned, refs) = app.extract_file_references("Summary:\n  @notes.txt\nNext line");

    assert_eq!(cleaned, "Summary:\nNext line");
    assert_eq!(refs, vec!["notes.txt".to_string()]);
}

/// An `@` reference to an empty file keeps its token: nothing is attached
/// for an empty file, so stripping the token too erased the mention.
#[test]
fn extract_file_references_keeps_a_reference_to_an_empty_file() {
    let dir = tempdir();
    std::fs::write(dir.path().join("notes.txt"), "hi").expect("write file");
    std::fs::write(dir.path().join("todo.md"), "").expect("write file");
    let mut app = build_test_app(dir.path().to_path_buf());

    let (cleaned, refs) = app.extract_file_references("use @notes.txt to fill in @todo.md");

    assert_eq!(cleaned, "use to fill in @todo.md");
    assert_eq!(refs, vec!["notes.txt".to_string()]);
}

#[test]
fn extract_file_references_preserves_newline_before_trailing_punctuation() {
    let dir = tempdir();
    std::fs::write(dir.path().join("notes.txt"), "hi").expect("write file");
    let mut app = build_test_app(dir.path().to_path_buf());

    let (cleaned, refs) = app.extract_file_references("Summary:\n@notes.txt.");

    assert_eq!(cleaned, "Summary:\n.");
    assert_eq!(refs, vec!["notes.txt".to_string()]);
}

#[test]
fn is_inside_jj_repo_detects_root_directly() {
    let dir = tempdir();
    std::fs::create_dir(dir.path().join(".jj")).expect("mkdir .jj");
    assert!(super::is_inside_jj_repo(dir.path()));
}

#[test]
fn is_inside_jj_repo_walks_up_to_ancestor() {
    let dir = tempdir();
    let root = dir.path();
    std::fs::create_dir(root.join(".jj")).expect("mkdir .jj");
    let nested = root.join("a").join("b").join("c");
    std::fs::create_dir_all(&nested).expect("mkdir nested");
    assert!(super::is_inside_jj_repo(&nested));
}

#[test]
fn is_inside_jj_repo_false_when_no_dot_jj_anywhere() {
    let dir = tempdir();
    let nested = dir.path().join("a").join("b");
    std::fs::create_dir_all(&nested).expect("mkdir nested");
    assert!(!super::is_inside_jj_repo(&nested));
}

#[test]
fn is_inside_jj_repo_requires_dot_jj_to_be_a_directory() {
    // A file named `.jj` is a gitlink-like stub in some tooling; only a
    // real `.jj/` directory counts as a jj repo for display purposes.
    let dir = tempdir();
    std::fs::write(dir.path().join(".jj"), "not a dir").expect("write stub");
    assert!(!super::is_inside_jj_repo(dir.path()));
}

#[test]
fn read_jj_change_returns_none_outside_jj_repo() {
    // No `.jj` anywhere -> must short-circuit without forking a
    // subprocess and without touching $PATH for the `jj` binary.
    let dir = tempdir();
    assert!(super::read_jj_change(dir.path()).is_none());
}

#[test]
fn read_vcs_info_falls_back_to_git_when_no_jj() {
    // Seed a minimal `.git/HEAD` pointing at a branch. With no `.jj`
    // anywhere, read_vcs_info must return the git branch name unchanged.
    let dir = tempdir();
    let dot_git = dir.path().join(".git");
    std::fs::create_dir(&dot_git).expect("mkdir .git");
    std::fs::write(dot_git.join("HEAD"), "ref: refs/heads/feature/jj-demo\n").expect("seed HEAD");

    let vcs = super::read_vcs_info(dir.path());
    assert_eq!(vcs.as_deref(), Some("feature/jj-demo"));
}

#[test]
fn render_header_uses_cycle_thinking_binding_hint() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(200, 40);

    let header = app.render_header();

    assert!(header.contains("shift+tab: thinking"), "header: {header}");
    assert!(!header.contains("ctrl+t: thinking"), "header: {header}");
    assert!(
        header.contains("\x1b]0;Pi · openai/gpt-5.2 · ready\x07"),
        "live header must emit the delight terminal title: {header:?}"
    );
}

/// Issue #200: a named session (via `/name` or a resumed named session)
/// titles the terminal tab after itself; unnamed sessions keep the model
/// label (pinned by `render_header_uses_cycle_thinking_binding_hint`).
#[test]
fn render_header_titles_terminal_after_session_name() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(200, 40);
    {
        let mut session = app.session.try_lock().expect("session lock");
        session.set_name("refactor-plan");
    }

    let header = app.render_header();
    assert!(
        header.contains("\x1b]0;Pi · refactor-plan · ready\x07"),
        "named session must title the tab after itself: {header:?}"
    );
}

/// gh #214: a models.json `name` shows in the header, the terminal title and
/// the powerline, while the identity string used for selection stays
/// provider/id. An entry without a distinct name still shows provider/id.
#[test]
fn a_model_display_name_renders_but_identity_stays_provider_id() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(200, 40);
    app.startup_welcome.clear();
    assert_eq!(model_display_label(&app.model_entry), "openai/gpt-5.2");
    assert_eq!(session_model_line(&app.model_entry), "openai/gpt-5.2");

    app.model_entry.model.name = "GPT Five Two".to_string();
    let view = app.view();
    assert!(view.contains("(GPT Five Two)"), "header: {view}");
    assert!(view.contains("Pi · GPT Five Two"), "terminal title: {view}");
    assert_eq!(app.model, "openai/gpt-5.2", "identity is untouched");
    assert_eq!(
        session_model_line(&app.model_entry),
        "GPT Five Two (openai/gpt-5.2)"
    );
}

#[test]
fn live_view_renders_default_welcome_and_powerline_status() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(200, 40);
    app.startup_welcome.clear();

    let view = app.view();

    assert!(view.contains("Welcome to Pi!"), "view: {view}");
    assert!(view.contains("Tip: Type /help"), "view: {view}");
    assert!(view.contains("ACT"), "powerline mode missing: {view}");
    assert!(
        view.contains("ctx: 0%"),
        "powerline context missing: {view}"
    );
}

#[test]
fn quiet_startup_does_not_render_welcome_screen_fallback() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(200, 40);
    app.config.quiet_startup = Some(true);
    app.startup_welcome.clear();

    let view = app.view();

    assert!(!view.contains("Welcome to Pi!"), "view: {view}");
    assert!(!view.contains("Tip: Type /help"), "view: {view}");
}

#[test]
fn live_view_applies_rich_markdown_enhancements() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(200, 40);
    app.messages.push(ConversationMessage::new(
        MessageRole::Assistant,
        "Use #ff5500 for \\alpha.".to_string(),
        None,
    ));

    let view = app.view();

    assert!(view.contains('α'), "LaTeX enhancement missing: {view}");
    assert!(view.contains("■ #ff5500"), "hex swatch missing: {view}");
}

#[test]
fn enter_accepts_highlighted_autocomplete_item() {
    // Regression for issue #61: with the slash dropdown open and an entry
    // highlighted (e.g. user pressed Down to select `/model`), pressing Enter
    // must accept the highlighted item — matching the dropdown's own footer
    // hint "Enter/Tab accept" — not submit the raw `/` typed so far.
    use crate::autocomplete::{AutocompleteItem, AutocompleteItemKind};
    use bubbletea::{KeyMsg, KeyType, Message};

    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());

    app.input.set_value("/");
    app.autocomplete.open = true;
    app.autocomplete.items = vec![AutocompleteItem {
        kind: AutocompleteItemKind::SlashCommand,
        label: "/model".to_string(),
        insert: "/model ".to_string(),
        description: None,
    }];
    app.autocomplete.selected = Some(0);
    app.autocomplete.replace_range = 0..1;

    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));

    assert_eq!(
        app.input.value(),
        "/model ",
        "Enter with a highlighted dropdown entry must accept the item"
    );
    assert!(
        !app.autocomplete.open,
        "Accepting via Enter should close the dropdown"
    );
}

#[test]
fn enter_submits_when_no_autocomplete_item_highlighted() {
    // The dual contract for issue #61: when the dropdown is open but the
    // user has not navigated to any item (selected.is_none()), Enter must
    // still submit the raw editor contents — i.e. behavior is unchanged
    // for users who never pressed Down.
    use bubbletea::{KeyMsg, KeyType, Message};

    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());

    app.input.set_value("/foo");
    app.autocomplete.open = true;
    app.autocomplete.items.clear();
    app.autocomplete.selected = None;
    app.autocomplete.replace_range = 0..4;

    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));

    assert!(
        !app.autocomplete.open,
        "Enter with no selection should still close the dropdown"
    );
}

#[derive(Default)]
struct TuiDegradationDrillTrace {
    event_count: usize,
    redraw_count: usize,
    coalesced_count: usize,
    preserved_input_count: usize,
    max_rendered_rows: usize,
}

impl TuiDegradationDrillTrace {
    fn event(&mut self) {
        self.event_count += 1;
    }

    fn render(&mut self, app: &PiApp) -> String {
        let frame = app.view();
        self.redraw_count += 1;
        self.max_rendered_rows = self.max_rendered_rows.max(frame.lines().count());
        frame
    }

    fn record_input_preserved(&mut self, before_len: usize, after: &str) {
        self.preserved_input_count += after.len().saturating_sub(before_len);
    }
}

fn pressure_tool_block(label: &str) -> ContentBlock {
    let mut output = String::new();
    for line in 0..32 {
        output.push_str(label);
        output.push_str(" line ");
        output.push_str(&line.to_string());
        output.push('\n');
    }
    ContentBlock::Text(TextContent::new(output))
}

fn semantic_visible(frame: &str, marker: &str) -> bool {
    frame.contains(marker)
}

const PROVIDER_DELTA_COUNT: usize = 72;
const THINKING_DELTA_COUNT: usize = 12;
const TOOL_UPDATE_COUNT: usize = 18;
const SESSION_BURST_COUNT: usize = 10;
const FINAL_MARKER: &str = "semantic-provider-delta-71";
const TOOL_MARKER: &str = "semantic-tool-final";
const SESSION_MARKER: &str = "session write burst 9 committed";

fn seed_normal_tui_load(app: &mut PiApp, trace: &mut TuiDegradationDrillTrace) {
    app.messages.push(ConversationMessage::new(
        MessageRole::User,
        "normal-load prompt remains readable".to_string(),
        None,
    ));
    app.messages.push(ConversationMessage::new(
        MessageRole::Assistant,
        "normal-load assistant reply remains readable".to_string(),
        None,
    ));
    app.scroll_to_bottom();
    trace.event_count += 2;
    let normal_frame = trace.render(app);
    assert!(semantic_visible(
        &normal_frame,
        "normal-load assistant reply"
    ));
}

fn drive_provider_pressure(app: &mut PiApp, trace: &mut TuiDegradationDrillTrace) {
    app.tui_pressure_frame_p99_us.store(
        TuiPressureController::HIGH_FRAME_P99_US,
        std::sync::atomic::Ordering::Relaxed,
    );
    app.handle_pi_message(PiMsg::AgentStart);
    trace.event();
    for idx in 0..PROVIDER_DELTA_COUNT {
        let delta = format!("semantic-provider-delta-{idx} ");
        app.handle_pi_message(PiMsg::TextDelta(delta));
        trace.event();
        if idx % 16 == 0 {
            let frame = trace.render(app);
            assert!(
                semantic_visible(&frame, &format!("semantic-provider-delta-{idx}")),
                "streaming provider delta must stay visible at idx {idx}"
            );
        }
    }
    for idx in 0..THINKING_DELTA_COUNT {
        app.handle_pi_message(PiMsg::ThinkingDelta(format!("thinking-step-{idx} ")));
        trace.event();
    }
}

fn drive_tool_pressure(app: &mut PiApp, trace: &mut TuiDegradationDrillTrace) {
    app.handle_pi_message(PiMsg::ToolStart {
        name: "bash".to_string(),
        tool_id: "tool-pressure".to_string(),
    });
    trace.event();
    for idx in 0..TOOL_UPDATE_COUNT {
        let label = if idx + 1 == TOOL_UPDATE_COUNT {
            TOOL_MARKER
        } else {
            "low-value-tool-noise"
        };
        app.handle_pi_message(PiMsg::ToolUpdate {
            name: "bash".to_string(),
            tool_id: "tool-pressure".to_string(),
            content: vec![pressure_tool_block(label)],
            details: Some(json!({
                "line_count": (idx + 1) * 32,
                "byte_count": (idx + 1) * 512,
            })),
        });
        trace.event();
    }
    trace.coalesced_count += TOOL_UPDATE_COUNT.saturating_sub(1);
    app.handle_pi_message(PiMsg::ToolEnd {
        name: "bash".to_string(),
        tool_id: "tool-pressure".to_string(),
        is_error: false,
        output: None,
    });
    trace.event();
}

fn drive_session_write_bursts(app: &mut PiApp, trace: &mut TuiDegradationDrillTrace) {
    for idx in 0..SESSION_BURST_COUNT {
        app.handle_pi_message(PiMsg::SystemNote(format!(
            "session write burst {idx} committed"
        )));
        trace.event();
    }
}

fn drive_resize_pressure(app: &mut PiApp, trace: &mut TuiDegradationDrillTrace) {
    let _ = app.update(Message::new(WindowSizeMsg {
        width: 92,
        height: 26,
    }));
    trace.event();
    let compact_frame = trace.render(app);
    assert!(
        compact_frame.lines().count() <= app.term_height,
        "compact resize frame must not exceed terminal height"
    );

    let _ = app.update(Message::new(WindowSizeMsg {
        width: 120,
        height: 64,
    }));
    trace.event();
}

fn finish_agent_and_preserve_input(app: &mut PiApp, trace: &mut TuiDegradationDrillTrace) {
    app.handle_pi_message(PiMsg::AgentDone {
        usage: None,
        stop_reason: StopReason::Stop,
        error_message: None,
    });
    trace.event();

    for key in ['o', 'k'] {
        let before_len = app.input.value().len();
        let _ = app.update(Message::new(KeyMsg::from_char(key)));
        trace.event();
        trace.record_input_preserved(before_len, &app.input.value());
    }
}

fn assert_tui_degradation_evidence(app: &PiApp, trace: &mut TuiDegradationDrillTrace) {
    let final_frame = trace.render(app);
    let collapsed_tool_messages = app
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::Tool && message.collapsed)
        .count();
    let semantic_visible_count = [
        semantic_visible(&final_frame, FINAL_MARKER),
        semantic_visible(&final_frame, TOOL_MARKER),
        semantic_visible(&final_frame, SESSION_MARKER),
        app.input.value() == "ok",
    ]
    .into_iter()
    .filter(|visible| *visible)
    .count();
    let frame_pressure = TuiPressureController::decide(
        TuiPressureController::HIGH_FRAME_P99_US,
        TuiPressureController::HIGH_TOOL_OUTPUT_BYTES,
        TOOL_UPDATE_COUNT,
    );
    let evidence = json!({
        "schema": "pi.tui.degradation_drill.v1",
        "fixture": "sustained_event_pressure",
        "event_count": trace.event_count,
        "redraw_count": trace.redraw_count,
        "coalesced_count": trace.coalesced_count,
        "max_frame_budget_pressure": format!("{:?}", frame_pressure.level),
        "max_rendered_rows": trace.max_rendered_rows,
        "terminal_height": app.term_height,
        "preserved_input_count": trace.preserved_input_count,
        "semantic_visible_count": semantic_visible_count,
        "collapsed_tool_message_count": collapsed_tool_messages,
        "verdict": if semantic_visible_count == 4
            && collapsed_tool_messages == 1
            && trace.preserved_input_count == 2
            && trace.max_rendered_rows <= app.term_height
        {
            "pass"
        } else {
            "fail_closed"
        },
    });

    assert_eq!(evidence["schema"], "pi.tui.degradation_drill.v1");
    assert_eq!(evidence["event_count"], 122);
    assert_eq!(evidence["redraw_count"], 8);
    assert_eq!(evidence["coalesced_count"], TOOL_UPDATE_COUNT - 1);
    assert_eq!(evidence["max_frame_budget_pressure"], "High");
    assert_eq!(evidence["preserved_input_count"], 2);
    assert_eq!(evidence["collapsed_tool_message_count"], 1);
    assert_eq!(evidence["semantic_visible_count"], 4);
    assert_eq!(
        evidence["verdict"], "pass",
        "degradation evidence: {evidence}"
    );
}

#[test]
fn tui_degradation_drill_preserves_input_and_semantics_under_pressure() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    let mut trace = TuiDegradationDrillTrace::default();
    app.enable_frame_timing_for_test();
    app.reset_frame_timing_for_test();
    app.set_terminal_size(120, 48);

    seed_normal_tui_load(&mut app, &mut trace);
    drive_provider_pressure(&mut app, &mut trace);
    drive_tool_pressure(&mut app, &mut trace);
    drive_session_write_bursts(&mut app, &mut trace);
    drive_resize_pressure(&mut app, &mut trace);
    finish_agent_and_preserve_input(&mut app, &mut trace);
    assert_tui_degradation_evidence(&app, &mut trace);
}

/// bd-cv653.3.1: `/model <role> <spec>` assigns a session-scoped role
/// override and records a role-tagged ModelChange entry; `/model <role>`
/// alone reports the assignment; unknown role-like tokens never assign.
#[test]
fn slash_model_role_assignment_and_query() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());

    // Assign: exact provider/model match against available_models.
    let result = app.handle_slash_model("advisor openai/gpt-5.2");
    assert!(result.is_none(), "role assignment is a status-only action");
    assert_eq!(
        app.role_model_overrides
            .get(&crate::models::ModelRole::Advisor),
        Some(&("openai".to_string(), "gpt-5.2".to_string())),
        "override recorded for the advisor role"
    );

    // Session carries a role-tagged ModelChange entry.
    let guard = app.session.try_lock().expect("session lock");
    let role_entries: Vec<_> = guard
        .entries_for_current_path()
        .iter()
        .filter_map(|e| match e {
            crate::session::SessionEntry::ModelChange(mc) => Some(mc),
            _ => None,
        })
        .collect();
    assert!(
        role_entries
            .iter()
            .any(|mc| mc.role.as_deref() == Some("advisor")
                && mc.provider == "openai"
                && mc.model_id == "gpt-5.2"),
        "role-tagged ModelChange entry present"
    );
    drop(guard);

    // Query: `/model advisor` reports the assignment without changing state.
    app.status_message = None;
    let result = app.handle_slash_model("advisor");
    assert!(result.is_none());
    let status = app.status_message.clone().unwrap_or_default();
    assert!(
        status.contains("advisor") && status.contains("openai/gpt-5.2"),
        "query reports assignment, got: {status}"
    );

    // Planted negative: a two-token pattern whose first token is NOT a role
    // must not create any override.
    let before = app.role_model_overrides.len();
    let _ = app.handle_slash_model("notarole openai/gpt-5.2");
    assert_eq!(
        app.role_model_overrides.len(),
        before,
        "non-role first token must not assign"
    );
}

/// bd-cv653.3.9: the todo footer is state-driven — a TodoSummary message
/// renders the compact line in the next frame's view; `None` clears it and
/// the chrome height accounting tracks both states.
#[test]
fn todo_summary_message_drives_footer_line() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(100, 30);

    let base_height = app.view_effective_conversation_height();
    assert!(app.todo_summary.is_none());
    assert!(!app.view().contains("1/2 · implement"));

    app.handle_pi_message(PiMsg::TodoSummary {
        summary: Some("1/2 · implement".to_string()),
    });
    let view = app.view();
    assert!(view.contains("todo"), "footer label rendered");
    assert!(view.contains("1/2 · implement"), "summary rendered");
    assert_eq!(
        app.view_effective_conversation_height(),
        base_height.saturating_sub(2),
        "todo footer consumes two chrome rows"
    );

    app.handle_pi_message(PiMsg::TodoSummary { summary: None });
    assert!(app.todo_summary.is_none());
    assert!(!app.view().contains("1/2 · implement"));
    assert_eq!(app.view_effective_conversation_height(), base_height);
}

/// bd-cv653.3.8: an ask card owns the input line — the question renders as a
/// system card, numbered answers advance through the questions, and answers
/// Issue #197: `/new` must restore the configured default thinking level
/// (clamped to the model), not hard-code `off`.
#[test]
fn new_session_thinking_level_resolves_configured_default() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());

    app.config.default_thinking_level = Some("max".to_string());
    assert_eq!(
        app.new_session_thinking_level(),
        app.model_entry
            .clamp_thinking_level(crate::model::ThinkingLevel::Max)
    );

    app.config.default_thinking_level = Some("low".to_string());
    assert_eq!(
        app.new_session_thinking_level(),
        crate::model::ThinkingLevel::Low
    );

    // Unset resolves exactly like launch: XHigh clamped to the model.
    app.config.default_thinking_level = None;
    assert_eq!(
        app.new_session_thinking_level(),
        app.model_entry
            .clamp_thinking_level(crate::model::ThinkingLevel::XHigh)
    );
}

#[test]
fn classic_ask_keyboard_navigation_multiselect_and_typed_other() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    let tool = crate::ask::AskTool::new(crate::ask::AskPolicy::Error);
    tool.register_channel_ui_request_for_tests("keyboard-ask");
    app.ask_tool = Some(tool);
    let request: crate::ask::AskRequest = serde_json::from_value(json!({
        "questions": [
            {"question":"Choose tools?","multi":true,"options":[
                {"label":"Alpha"},{"label":"Beta"},{"label":"Gamma"}]},
            {"question":"Anything else?","options":[{"label":"Yes"},{"label":"No"}]}
        ]
    }))
    .unwrap();
    app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "keyboard-ask".to_string(),
        request,
    }));
    app.agent_state = AgentState::ToolRunning;

    // Empty multi-select is not implicitly confirmed.
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert_eq!(app.active_ask_ui.as_ref().unwrap().question_index, 0);
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Down)));
    assert_eq!(app.active_ask_ui.as_ref().unwrap().selected, 1);
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Space)));
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Up)));
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Space)));
    let card = app.active_ask_ui.as_ref().unwrap();
    assert!(
        app.messages[card.message_index]
            .content
            .contains("> [x] 1) Alpha")
    );
    assert_eq!(card.checked, vec![1, 0]);

    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    let card = app.active_ask_ui.as_ref().expect("second question");
    assert_eq!(card.question_index, 1);
    assert_eq!(card.answers[0].selected, vec!["Alpha", "Beta"]);
    assert!(
        card.checked.is_empty(),
        "selection must reset for next question"
    );
    assert_eq!(card.selected, 0);

    // Text still bypasses the cursor; arbitrary Other is not coerced to Yes.
    app.input.set_value("custom free text");
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert!(app.active_ask_ui.is_none());
    assert!(app.message_queue.lock().unwrap().pop_steering().is_empty());
}

#[test]
fn program_status_tracks_classic_approval_and_turn_outcome() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    let _ = app.update(Message::new(PiMsg::AgentStart));
    assert_eq!(app.program_status.reported(), Some(TerminalStatus::Working));
    let _ = app.update(Message::new(PiMsg::ExtensionUiRequest(
        ExtensionUiRequest::new_capability_prompt("permission", "example", "read", json!({})),
    )));
    assert_eq!(
        app.program_status.reported(),
        Some(TerminalStatus::Permission)
    );
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Esc)));
    assert_eq!(app.program_status.reported(), Some(TerminalStatus::Working));
    let _ = app.update(Message::new(PiMsg::AgentDone {
        usage: None,
        stop_reason: StopReason::Aborted,
        error_message: Some("cancelled".into()),
    }));
    assert_eq!(app.program_status.reported(), Some(TerminalStatus::Idle));
    let _ = app.update(Message::new(PiMsg::AgentError("provider failed".into())));
    assert_eq!(app.program_status.reported(), Some(TerminalStatus::Error));
}

#[test]
fn classic_resume_follows_accepted_saves_and_retires_replaced_sessions() {
    let dir = tempdir();
    let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
    let mut app = build_test_app(dir.path().to_path_buf());
    app.save_enabled = true;
    let session_id = {
        let mut session = app.session.try_lock().expect("session");
        session.session_dir = Some(dir.path().to_path_buf());
        session.reserve_persistence_path().expect("reserved path");
        session.header.id.clone()
    };
    let _ = app.update(Message::new(PiMsg::System(String::from("unsaved"))));
    assert!(app.program_resume.target_session().is_none());
    {
        let mut session = app.session.try_lock().expect("session");
        runtime.block_on(session.save()).expect("accepted save");
    }
    let _ = app.update(Message::new(PiMsg::System(String::from("saved"))));
    assert_eq!(
        app.program_resume.target_session(),
        Some(session_id.as_str())
    );
    app.save_enabled = false;
    app.refresh_program_resume();
    assert!(app.program_resume.target_session().is_none());
    app.save_enabled = true;
    app.refresh_program_resume();
    assert_eq!(
        app.program_resume.target_session(),
        Some(session_id.as_str())
    );

    let replacement_id = {
        let mut session = app.session.try_lock().expect("session");
        *session = Session::in_memory();
        session.session_dir = Some(dir.path().to_path_buf());
        session.header.id.clone()
    };
    let _ = app.update(Message::new(PiMsg::System(String::from("replacement"))));
    assert!(app.program_resume.target_session().is_none());
    {
        let mut session = app.session.try_lock().expect("session");
        runtime.block_on(session.save()).expect("replacement save");
    }
    app.refresh_program_resume();
    assert_eq!(
        app.program_resume.target_session(),
        Some(replacement_id.as_str())
    );
    let _ = app.quit_cmd();
    app.refresh_program_resume();
    assert!(app.program_resume.target_session().is_none());
}

#[test]
fn classic_resume_approval_tracks_live_restrictions_before_journal_or_frame_refresh() {
    use crate::approval::ApprovalMode;

    let dir = tempdir();
    let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
    let mut stored = Session::in_memory();
    stored.session_dir = Some(dir.path().to_path_buf());
    runtime.block_on(stored.save()).expect("accepted save");
    let session_id = stored.header.id.clone();
    let (mut app, _receiver, events) =
        classic_plan_fixture(dir.path().to_path_buf(), &runtime, stored, true);
    let state = app
        .agent
        .try_lock()
        .expect("agent")
        .approval_state()
        .expect("configured approval");
    state.set_mode(ApprovalMode::Yolo);
    app.refresh_program_resume();
    assert_eq!(app.program_resume.approval_mode(), Some(ApprovalMode::Yolo));
    assert_eq!(
        app.program_resume.target_session(),
        Some(session_id.as_str())
    );

    // Live policy changes even if the optional journal append cannot acquire
    // its lock. Reporting must not wait for another frame or successful save.
    let store = Arc::clone(&app.session);
    let guard = store.try_lock().expect("hold session journal");
    let _ = app.submit_message("/approval always-ask");
    assert_eq!(state.mode(), ApprovalMode::AlwaysAsk);
    assert_eq!(
        app.program_resume.approval_mode(),
        Some(ApprovalMode::AlwaysAsk)
    );
    assert_eq!(
        app.program_resume.target_session(),
        Some(session_id.as_str())
    );
    drop(guard);

    // A running turn owns the agent lock. It must retain the known current
    // restriction while session receipt refreshes continue independently.
    let owner = Arc::clone(&app.agent);
    let guard = owner.try_lock().expect("hold live agent");
    app.refresh_program_resume();
    let _ = app.submit_message("/approval yolo");
    assert_eq!(state.mode(), ApprovalMode::AlwaysAsk);
    assert_eq!(
        app.program_resume.approval_mode(),
        Some(ApprovalMode::AlwaysAsk)
    );
    assert_eq!(
        app.program_resume.target_session(),
        Some(session_id.as_str())
    );
    assert_eq!(events.load(Ordering::SeqCst), 0);
    drop(guard);
}

#[test]
fn classic_new_retires_resume_at_commit_without_a_following_ui_update() {
    let dir = tempdir();
    let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
    let mut app = build_test_app(dir.path().to_path_buf());
    app.save_enabled = true;
    let old_id = {
        let mut session = app.session.try_lock().expect("session");
        session.session_dir = Some(dir.path().to_path_buf());
        runtime.block_on(session.save()).expect("accepted save");
        session.header.id.clone()
    };
    app.refresh_program_resume();
    assert_eq!(app.program_resume.target_session(), Some(old_id.as_str()));

    let store = Arc::clone(&app.session);
    let guard = store.try_lock().expect("hold session lock");
    let _ = app.submit_message("/new");
    assert_eq!(app.displayed_session_id.as_deref(), Some(old_id.as_str()));
    assert_eq!(
        app.program_resume.target_session(),
        Some(old_id.as_str()),
        "a refused /new must keep the current saved session"
    );
    drop(guard);

    // Invoke the synchronous command directly, without update()'s later
    // session refresh hiding a missing clear at the identity boundary.
    let _ = app.submit_message("/new");
    let guard = store.try_lock().expect("replacement session");
    assert_ne!(guard.header.id, old_id);
    assert_eq!(
        app.displayed_session_id.as_deref(),
        Some(guard.header.id.as_str())
    );
    assert!(
        app.program_resume.target_session().is_none(),
        "/new must retire the old command before returning"
    );
    app.refresh_program_resume();
    assert!(app.program_resume.target_session().is_none());
}

#[test]
fn classic_ask_duplicate_typed_selections_deliver_one_valid_answer_per_option() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
    let tool = crate::ask::AskTool::new(crate::ask::AskPolicy::Error);
    let (ui_tx, mut ui_rx) = mpsc::channel(1);
    tool.install_channel_ui(ui_tx);
    app.ask_tool = Some(tool.clone());
    let request: crate::ask::AskRequest = serde_json::from_value(json!({
        "questions": [{
            "id": "choices", "question": "Which choices?", "multi": true,
            "options": [{"label": "A"}, {"label": "B"}, {"label": "C"}]
        }]
    }))
    .expect("ask request");
    let mut pending = Box::pin(tool.prompt_installed(request));
    let request = runtime.block_on(async {
        assert!(futures::poll!(pending.as_mut()).is_pending());
        ui_rx.try_recv().expect("real Ask reaches the UI")
    });
    let request_id = request.id.clone();
    app.input.set_value("saved draft");
    app.handle_pi_message(PiMsg::AskUiRequest(request));
    app.agent_state = AgentState::ToolRunning;
    app.input.set_value("1,2,1");
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));

    assert!(app.active_ask_ui.is_none());
    assert!(!tool.channel_ui_request_is_pending(&request_id));
    assert_eq!(app.input.value(), "saved draft");
    let response = runtime.block_on(pending).expect("valid answer delivered");
    assert!(!response.dismissed);
    assert_eq!(response.answers.len(), 1);
    assert_eq!(response.answers[0].question_id, "choices");
    assert_eq!(response.answers[0].selected, vec!["A", "B"]);
    assert!(response.answers[0].other.is_none());
    assert!(app.message_queue.lock().unwrap().pop_steering().is_empty());
}

#[test]
fn classic_ask_escape_does_not_submit_selected_option() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
    let tool = crate::ask::AskTool::new(crate::ask::AskPolicy::Error);
    let (ui_tx, mut ui_rx) = mpsc::channel(1);
    tool.install_channel_ui(ui_tx);
    app.ask_tool = Some(tool.clone());
    let request: crate::ask::AskRequest = serde_json::from_value(json!({
        "questions": [{"question":"Approve?","options":[{"label":"Yes"},{"label":"No"}]}]
    }))
    .unwrap();
    let mut pending = Box::pin(tool.prompt_installed(request));
    let ui_request = runtime.block_on(async {
        assert!(futures::poll!(pending.as_mut()).is_pending());
        ui_rx.try_recv().expect("real Ask reaches the UI")
    });
    let request_id = ui_request.id.clone();
    app.handle_pi_message(PiMsg::AskUiRequest(ui_request));
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Down)));
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Esc)));
    assert!(app.active_ask_ui.is_none());
    assert!(!tool.channel_ui_request_is_pending(&request_id));
    assert_eq!(app.status_message.as_deref(), Some("Question dismissed"));
    let response = runtime.block_on(pending).expect("dismissal delivered");
    assert!(response.dismissed);
    assert!(response.answers.is_empty());
}

#[test]
fn cancelled_ask_cards_release_the_editor_for_a_successor() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    let tool = crate::ask::AskTool::new(crate::ask::AskPolicy::Error);
    app.ask_tool = Some(tool.clone());
    app.input.set_value("original draft");
    let request: crate::ask::AskRequest = serde_json::from_value(serde_json::json!({
        "questions": [{"question":"Choose?", "options":[{"label":"A"},{"label":"B"}]}]
    }))
    .unwrap();
    for id in ["cancelled-active", "cancelled-buffered", "successor"] {
        tool.register_channel_ui_request_for_tests(id);
    }
    for id in ["cancelled-active", "cancelled-buffered"] {
        let _ = app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
            id: id.to_string(),
            request: request.clone(),
        }));
    }
    app.input.set_value("unfinished answer");
    for id in ["cancelled-active", "cancelled-buffered"] {
        tool.respond_ui(
            id,
            crate::ask::AskResponse {
                answers: Vec::new(),
                dismissed: true,
            },
        )
        .expect("dismissal is valid");
    }
    let _ = app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "successor".to_string(),
        request: request.clone(),
    }));
    assert_eq!(app.active_ask_ui.as_ref().unwrap().request.id, "successor");
    assert!(app.ask_ui_queue.is_empty());
    assert_eq!(app.input_card_order.len(), 1);
    assert!(app.input.value().is_empty());
    assert_eq!(app.card_draft_snapshot.as_deref(), Some("original draft"));
    let _ = app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "cancelled-active".to_string(),
        request,
    }));
    assert!(app.ask_ui_queue.is_empty());
    assert!(tool.channel_ui_request_is_pending("successor"));
    app.agent_state = AgentState::ToolRunning;
    tool.respond_ui(
        "successor",
        crate::ask::AskResponse {
            answers: Vec::new(),
            dismissed: true,
        },
    )
    .expect("dismissal is valid");
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert!(app.active_ask_ui.is_none());
    assert_eq!(app.input.value(), "original draft");
    assert!(app.message_queue.lock().unwrap().pop_steering().is_empty());
}

/// Route to AskTool::respond_ui (an expired request surfaces a status).
#[test]
fn ask_card_consumes_input_and_advances_questions() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(100, 30);
    let tool = crate::ask::AskTool::new(crate::ask::AskPolicy::Recommended);
    app.ask_tool = Some(tool);

    let request: crate::ask::AskRequest = serde_json::from_value(serde_json::json!({
        "questions": [
            {"id": "q1", "question": "Pick one?", "recommended": 0,
             "options": [{"label": "Alpha"}, {"label": "Beta"}]},
            {"id": "q2", "question": "And another?",
             "options": [{"label": "Left"}, {"label": "Right"}]}
        ]
    }))
    .expect("ask request");
    if let Some(tool) = app.ask_tool.as_ref() {
        tool.register_channel_ui_request_for_tests("req-1");
    }
    app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "req-1".to_string(),
        request,
    }));

    let view = app.view();
    assert!(view.contains("question 1 of 2"), "card rendered");
    assert!(view.contains("Alpha (recommended)"), "recommended badge");

    // First answer advances to the second card.
    app.submit_message("2");
    assert!(app.view().contains("question 2 of 2"));

    // Second answer completes; with no pending reply slot (this request was
    // injected directly, not via install_channel_ui) the expiry status shows.
    app.submit_message("left");
    assert!(app.active_ask_ui.is_none());
    assert_eq!(
        app.status_message.as_deref(),
        Some("Ask request expired before the answer")
    );

    // A fresh card can be dismissed with 'cancel'.
    let request: crate::ask::AskRequest = serde_json::from_value(serde_json::json!({
        "questions": [{"question": "Again?", "options": [{"label": "A"}, {"label": "B"}]}]
    }))
    .expect("ask request 2");
    if let Some(tool) = app.ask_tool.as_ref() {
        tool.register_channel_ui_request_for_tests("req-2");
    }
    app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "req-2".to_string(),
        request,
    }));
    app.submit_message("cancel");
    assert!(app.active_ask_ui.is_none());
}

/// gh #184: ask cards arrive while the ask tool is still executing, i.e.
/// while the agent is busy. Enter must answer the card instead of queueing
/// the text as a steering message, and Escape must dismiss the card rather
/// than abort the turn.
#[test]
fn ask_card_answer_is_not_queued_as_steering_while_agent_busy() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(100, 30);
    app.ask_tool = Some(crate::ask::AskTool::new(crate::ask::AskPolicy::Recommended));

    let request: crate::ask::AskRequest = serde_json::from_value(json!({
        "questions": [
            {"id": "q1", "question": "Retry or dump?",
             "options": [{"label": "Retry"}, {"label": "Dump"}]},
            {"id": "q2", "question": "Where?",
             "options": [{"label": "Here"}, {"label": "There"}]}
        ]
    }))
    .expect("ask request");
    if let Some(tool) = app.ask_tool.as_ref() {
        tool.register_channel_ui_request_for_tests("req-busy");
    }
    app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "req-busy".to_string(),
        request,
    }));
    app.agent_state = AgentState::ToolRunning;
    assert!(app.view().contains("question 1 of 2"));

    // Number selection through the real Enter keybinding path.
    app.input.set_value("2");
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert!(
        app.view().contains("question 2 of 2"),
        "Enter must advance the card while busy"
    );
    assert!(
        app.input.value().is_empty(),
        "the first answer must be cleared before the next question"
    );
    let queued = app
        .message_queue
        .lock()
        .expect("message queue")
        .pop_steering();
    assert!(
        queued.is_empty(),
        "card answer must not be queued as steering"
    );
    assert_ne!(
        app.status_message.as_deref(),
        Some("Queued steering message")
    );

    // Free text is accepted the same way.
    app.input.set_value("somewhere else");
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert!(
        app.active_ask_ui.is_none(),
        "card completes after last answer"
    );
    assert!(
        app.input.value().is_empty(),
        "editor cleared after answering"
    );

    // Escape dismisses a fresh card without aborting the turn.
    let request: crate::ask::AskRequest = serde_json::from_value(json!({
        "questions": [{"question": "Again?", "options": [{"label": "A"}, {"label": "B"}]}]
    }))
    .expect("ask request 2");
    if let Some(tool) = app.ask_tool.as_ref() {
        tool.register_channel_ui_request_for_tests("req-busy-2");
    }
    app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "req-busy-2".to_string(),
        request,
    }));
    assert!(app.active_ask_ui.is_some());
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Esc)));
    assert!(app.active_ask_ui.is_none(), "Escape dismisses the card");
    assert_ne!(
        app.status_message.as_deref(),
        Some("Aborting request..."),
        "Escape on a card must not abort the turn"
    );
    assert_eq!(app.agent_state, AgentState::ToolRunning);
}

#[test]
fn classic_extension_confirm_and_select_support_arrows_and_preserve_typed_input() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    let manager = crate::extensions::ExtensionManager::new();
    let (ui_tx, mut ui_rx) = mpsc::channel(8);
    manager.set_ui_sender(ui_tx);
    app.extensions = Some(manager.clone());
    let runtime = RuntimeBuilder::current_thread().build().expect("runtime");
    let mut ask = |app: &mut PiApp, request: ExtensionUiRequest, keys: &[KeyType]| {
        let mut request_future = Box::pin(manager.request_ui(request.with_timeout_ms(5_000)));
        let delivered = runtime.block_on(async {
            assert!(futures::poll!(request_future.as_mut()).is_pending());
            let cx = asupersync::Cx::for_request();
            ui_rx.recv(&cx).await.expect("extension request delivered")
        });
        app.handle_pi_message(PiMsg::ExtensionUiRequest(delivered));
        for &code in keys {
            let _ = app.update(Message::new(KeyMsg::from_type(code)));
        }
        runtime
            .block_on(request_future)
            .expect("prompt resolves")
            .expect("extension response")
    };

    // A bare Enter is a denial; explicit Up+Enter is an approval.
    let confirm =
        |id| ExtensionUiRequest::new(id, "confirm", json!({"title":"Approve?","message":"Run?"}));
    let denied = ask(&mut app, confirm("confirm-no"), &[KeyType::Enter]);
    assert_eq!(denied.value, Some(json!(false)));
    let allowed = ask(
        &mut app,
        confirm("confirm-yes"),
        &[KeyType::Up, KeyType::Enter],
    );
    assert_eq!(allowed.value, Some(json!(true)));
    let cancelled = ask(&mut app, confirm("confirm-cancel"), &[KeyType::Esc]);
    assert!(cancelled.cancelled);

    let select = |id| {
        ExtensionUiRequest::new(
            id,
            "select",
            json!({
                "title":"Deploy",
                "options":[{"label":"Test","value":"test"},{"label":"Production","value":"prod"}]
            }),
        )
    };
    let chosen = ask(
        &mut app,
        select("select-arrow"),
        &[KeyType::Down, KeyType::Enter],
    );
    assert_eq!(chosen.value, Some(json!("prod")));
    // Numeric replies still work with the existing parser.
    let mut request_future =
        Box::pin(manager.request_ui(select("select-typed").with_timeout_ms(5_000)));
    let delivered = runtime.block_on(async {
        assert!(futures::poll!(request_future.as_mut()).is_pending());
        let cx = asupersync::Cx::for_request();
        ui_rx.recv(&cx).await.expect("typed request delivered")
    });
    app.handle_pi_message(PiMsg::ExtensionUiRequest(delivered));
    app.input.set_value("1");
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert_eq!(
        runtime.block_on(request_future).unwrap().unwrap().value,
        Some(json!("test"))
    );
    assert!(app.active_extension_ui_navigation.is_none());
}

#[test]
fn classic_extension_navigation_only_updates_its_current_card() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.handle_pi_message(PiMsg::ExtensionUiRequest(ExtensionUiRequest::new(
        "selection",
        "select",
        json!({
            "title":"Target", "options":["one","two","three"]
        }),
    )));
    let nav = app
        .active_extension_ui_navigation
        .as_ref()
        .expect("selection navigation");
    let original_index = nav.message_index;
    assert_eq!(nav.selected, 0);
    let before = app.messages.len();
    // Up wraps and updates the original card instead of emitting new lines.
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Up)));
    let nav = app.active_extension_ui_navigation.as_ref().unwrap();
    assert_eq!(nav.selected, 2);
    assert!(app.messages[original_index].content.contains("> 3) three"));
    assert_eq!(app.messages.len(), before);
    // Input-only prompts never appropriate arrows for selection.
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Esc)));
    app.handle_pi_message(PiMsg::ExtensionUiRequest(ext_input_card(
        "input",
        "Free text?",
    )));
    assert!(app.active_extension_ui_navigation.is_none());
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Esc)));
}

/// bd-1qol9 harness helpers: a minimal text-answer extension card.
fn ext_input_card(id: &str, prompt_text: &str) -> ExtensionUiRequest {
    ExtensionUiRequest::new(
        id,
        "input",
        serde_json::json!({
            "title": "Ext",
            "message": prompt_text,
            "extension_id": "ext-cards"
        }),
    )
    .with_extension_id(Some("ext-cards".to_string()))
}

/// bd-1qol9 mixed arrival order (extension FIRST, ask SECOND): exactly one
/// card may own the editor; the later ask queues behind and promotes only
/// after the extension resolves, so answers can never be reordered.
#[test]
fn mixed_cards_extension_then_ask_serialize_in_arrival_order() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(100, 30);
    app.ask_tool = Some(crate::ask::AskTool::new(crate::ask::AskPolicy::Recommended));

    app.handle_pi_message(PiMsg::ExtensionUiRequest(ext_input_card("e1", "Say?")));
    assert_eq!(
        app.active_input_card_kind,
        Some(InputCardKind::Extension),
        "extension activates first"
    );

    let request: crate::ask::AskRequest = serde_json::from_value(json!({
        "questions": [{"question": "Which?", "options": [{"label": "A"}]}]
    }))
    .expect("ask request");
    if let Some(tool) = app.ask_tool.as_ref() {
        tool.register_channel_ui_request_for_tests("a1");
    }
    app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "a1".to_string(),
        request,
    }));
    assert_eq!(
        app.active_input_card_kind,
        Some(InputCardKind::Extension),
        "later ask must NOT steal the editor from the active card"
    );
    assert!(app.active_ask_ui.is_none());

    // The ext-active answer routes to the EXTENSION parser, not the ask one:
    // an arbitrary string would fail numeric ask parsing but succeed here.
    app.input.set_value("free-form reply");
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert!(app.active_extension_ui.is_none(), "ext resolved");
    assert_eq!(app.active_input_card_kind, Some(InputCardKind::Ask));
    assert!(app.view().contains("question 1 of 1"), "ask promoted");
    assert!(
        app.card_draft_snapshot.is_none(),
        "the consumed extension answer must not become a draft"
    );

    app.input.set_value("A");
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert!(app.active_ask_ui.is_none());
    assert!(app.active_input_card_kind.is_none());
}

/// bd-1qol9 reverse order (ask FIRST, extension SECOND) plus draft
/// capture/restore across answer and Escape resolution paths.
#[test]
fn mixed_cards_ask_then_ext_preserve_drafts_across_resolution_paths() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(100, 30);
    app.ask_tool = Some(crate::ask::AskTool::new(crate::ask::AskPolicy::Recommended));

    // Preexisting steering draft gets snapshotted + cleared on activation.
    app.input.set_value("cargo test -- --filter bd_1");
    let request: crate::ask::AskRequest = serde_json::from_value(json!({
        "questions": [{"question": "Run tests?", "options": [{"label": "Yes"}, {"label": "No"}]}]
    }))
    .expect("ask request");
    if let Some(tool) = app.ask_tool.as_ref() {
        tool.register_channel_ui_request_for_tests("a-order");
    }
    app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "a-order".to_string(),
        request,
    }));
    assert!(
        app.input.value().is_empty(),
        "card activation clears the captured draft"
    );
    assert!(app.card_draft_snapshot.is_some());

    app.handle_pi_message(PiMsg::ExtensionUiRequest(ext_input_card("e-order", "Env?")));
    assert_eq!(app.active_input_card_kind, Some(InputCardKind::Ask));

    // Answer the ACTIVE ask through the REAL Enter path; the queued ext
    // promotes automatically afterward.
    app.input.set_value("Yes");
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert_eq!(app.active_input_card_kind, Some(InputCardKind::Extension));

    // Generic Escape dismisses the promoted EXTENSION card without aborting
    // anything and restores the pre-card draft into the empty editor.
    app.agent_state = AgentState::ToolRunning;
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Esc)));
    assert!(app.active_extension_ui.is_none());
    assert!(app.active_input_card_kind.is_none());
    assert_ne!(
        app.status_message.as_deref(),
        Some("Aborting request..."),
        "Escape on a card never aborts the turn"
    );
    assert_eq!(
        app.input.value(),
        "cargo test -- --filter bd_1",
        "explicit merge policy restores the draft after the last card settles"
    );
    assert_eq!(app.agent_state, AgentState::ToolRunning);
    app.agent_state = AgentState::Idle;
}

/// bd-q66i1: normal (non-Escape) completion clears each consumed answer
/// before successor activation, then restores only the genuine pre-card draft
/// after the final card settles.
#[test]
fn normal_card_resolution_restores_only_the_preexisting_draft() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(100, 30);
    app.ask_tool = Some(crate::ask::AskTool::new(crate::ask::AskPolicy::Recommended));
    app.input.set_value("keep this draft");

    app.handle_pi_message(PiMsg::ExtensionUiRequest(ext_input_card(
        "e-normal", "Env?",
    )));
    let request: crate::ask::AskRequest = serde_json::from_value(json!({
        "questions": [{"question": "Proceed?", "options": [{"label": "Yes"}]}]
    }))
    .expect("ask request");
    if let Some(tool) = app.ask_tool.as_ref() {
        tool.register_channel_ui_request_for_tests("a-normal");
    }
    app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "a-normal".to_string(),
        request,
    }));

    app.input.set_value("extension answer");
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert_eq!(app.active_input_card_kind, Some(InputCardKind::Ask));
    assert!(
        app.input.value().is_empty(),
        "successor starts with an empty editor"
    );
    assert_eq!(app.card_draft_snapshot.as_deref(), Some("keep this draft"));

    app.input.set_value("Yes");
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert!(app.active_input_card_kind.is_none());
    assert_eq!(app.input.value(), "keep this draft");
    assert!(app.card_draft_snapshot.is_none());
}

/// bd-q66i1: Escape resolves exactly one order-ledger entry. The historical
/// double-pop skipped the second Ask entry and stranded the following
/// extension card.
#[test]
fn escape_advances_one_card_at_a_time_across_ask_ask_extension() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(100, 30);
    app.ask_tool = Some(crate::ask::AskTool::new(crate::ask::AskPolicy::Recommended));

    for (id, label) in [("a-first", "First?"), ("a-second", "Second?")] {
        let request: crate::ask::AskRequest = serde_json::from_value(json!({
            "questions": [{"question": label, "options": [{"label": "Yes"}]}]
        }))
        .expect("ask request");
        if let Some(tool) = app.ask_tool.as_ref() {
            tool.register_channel_ui_request_for_tests(id);
        }
        app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
            id: id.to_string(),
            request,
        }));
    }
    app.handle_pi_message(PiMsg::ExtensionUiRequest(ext_input_card(
        "e-third", "Third?",
    )));

    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Esc)));
    assert_eq!(app.active_input_card_kind, Some(InputCardKind::Ask));
    assert_eq!(
        app.active_ask_ui
            .as_ref()
            .map(|card| card.request.id.as_str()),
        Some("a-second")
    );
    assert_eq!(app.input_card_order.front(), Some(&InputCardKind::Ask));

    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Esc)));
    assert_eq!(app.active_input_card_kind, Some(InputCardKind::Extension));
    assert_eq!(
        app.active_extension_ui
            .as_ref()
            .map(|request| request.id.as_str()),
        Some("e-third")
    );

    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Esc)));
    assert!(app.active_input_card_kind.is_none());
    assert!(app.input_card_order.is_empty());
}

/// gh #198: an approval/ask card arrives while the tool that raised it is
/// still running, so the agent is never `Idle` while the card is pending. The
/// editor used to be hidden (and its rows dropped from the layout budget) for
/// the whole time the card asked the user to type an answer, so the prompt
/// looked like an inert transcript line and timed out unanswered. While a
/// card is pending the editor must render and be budgeted exactly as when
/// idle; once the card resolves mid-turn it goes back to hidden.
#[test]
fn pending_ask_card_keeps_editor_visible_while_turn_is_running() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(100, 30);
    app.ask_tool = Some(crate::ask::AskTool::new(crate::ask::AskPolicy::Recommended));
    app.agent_state = AgentState::ToolRunning;
    app.current_tool = Some("bash".to_string());

    assert!(
        !app.editor_input_is_available(),
        "no card pending: a running turn hides the editor"
    );
    let busy_height = app.view_effective_conversation_height();
    let busy_view = app.view();
    assert!(
        !busy_view.contains("Enter: send"),
        "no card pending: the editor header must not render mid-turn"
    );

    let request: crate::ask::AskRequest = serde_json::from_value(json!({
        "questions": [{
            "question": "Allow the `bash` tool to run?",
            "options": [{"label": "Allow"}, {"label": "Deny"}]
        }]
    }))
    .expect("ask request");
    if let Some(tool) = app.ask_tool.as_ref() {
        tool.register_channel_ui_request_for_tests("a-approval");
    }
    app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "a-approval".to_string(),
        request,
    }));
    assert_eq!(app.active_input_card_kind, Some(InputCardKind::Ask));
    assert_eq!(app.agent_state, AgentState::ToolRunning);

    assert!(
        app.editor_input_is_available(),
        "a pending card must expose the editor even though the turn is running"
    );
    assert!(
        app.view_effective_conversation_height() < busy_height,
        "the editor rows must come out of the conversation budget so the card and editor both fit"
    );
    let card_view = app.view();
    assert!(
        card_view.contains("Allow the `bash` tool to run?"),
        "the card itself renders in the conversation"
    );
    assert!(
        card_view.contains("Enter: send"),
        "the editor header renders alongside the pending card"
    );

    // Answer through the real Enter path: the card resolves, the turn is
    // still running, and the editor hides again.
    app.input.set_value("1");
    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert!(app.active_ask_ui.is_none());
    assert!(app.active_input_card_kind.is_none());
    assert_eq!(app.agent_state, AgentState::ToolRunning);
    assert!(
        !app.editor_input_is_available(),
        "card resolved mid-turn: the editor hides until the turn ends"
    );
    app.agent_state = AgentState::Idle;
}

/// gh #229: with an ask card pending mid-turn the classic stack rendered the
/// editor (see the test above) but still routed every keystroke to the
/// spinner, so the "enter a number" instruction could not be followed. Typed
/// characters must reach the editor while the card is pending, and the
/// answer must resolve the card through the ordinary Enter path.
#[test]
fn pending_ask_card_routes_typed_keys_to_the_editor_mid_turn() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(100, 30);
    app.ask_tool = Some(crate::ask::AskTool::new(crate::ask::AskPolicy::Recommended));
    app.agent_state = AgentState::ToolRunning;
    app.current_tool = Some("bash".to_string());

    // No card yet: a running turn swallows keystrokes (the editor is hidden).
    let _ = app.update(Message::new(KeyMsg::from_char('x')));
    assert_eq!(app.input.value(), "", "keys must not reach a hidden editor");

    let request: crate::ask::AskRequest = serde_json::from_value(json!({
        "questions": [{
            "question": "Allow the `bash` tool to run?",
            "options": [{"label": "Allow"}, {"label": "Deny"}]
        }]
    }))
    .expect("ask request");
    if let Some(tool) = app.ask_tool.as_ref() {
        tool.register_channel_ui_request_for_tests("a-approval-keys");
    }
    app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "a-approval-keys".to_string(),
        request,
    }));
    assert_eq!(app.active_input_card_kind, Some(InputCardKind::Ask));
    assert_eq!(app.agent_state, AgentState::ToolRunning);

    // Spinner ticks still belong to the spinner while the card is pending.
    let _ = app.update(app.spinner.tick());
    assert_eq!(
        app.input.value(),
        "",
        "a spinner tick must not touch the editor"
    );

    let _ = app.update(Message::new(KeyMsg::from_char('1')));
    assert_eq!(
        app.input.value(),
        "1",
        "typed characters must reach the editor while a card is pending mid-turn"
    );

    let _ = app.update(Message::new(KeyMsg::from_type(KeyType::Enter)));
    assert!(
        app.active_ask_ui.is_none(),
        "Enter answers the pending card"
    );
    assert!(app.active_input_card_kind.is_none());
    assert_eq!(
        app.input.value(),
        "",
        "the answer is consumed from the editor"
    );
    assert_eq!(app.agent_state, AgentState::ToolRunning);

    // Card resolved, turn still running: keystrokes go back to the spinner.
    let _ = app.update(Message::new(KeyMsg::from_char('y')));
    assert_eq!(
        app.input.value(),
        "",
        "keys must not reach the editor once the card resolves"
    );
    app.agent_state = AgentState::Idle;
}

/// bd-q66i1: turn-end invalidation treats partial card input as consumed and
/// restores the genuine draft captured before the card burst.
#[test]
fn agent_done_discards_partial_extension_answer_and_restores_draft() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(100, 30);
    app.input.set_value("original draft");
    app.handle_pi_message(PiMsg::ExtensionUiRequest(ext_input_card(
        "e-invalidated",
        "Answer?",
    )));
    app.input.set_value("partial card answer");

    let _ = app.handle_pi_message(PiMsg::AgentDone {
        usage: None,
        stop_reason: StopReason::Aborted,
        error_message: None,
    });

    assert!(app.active_extension_ui.is_none());
    assert!(app.active_input_card_kind.is_none());
    assert_eq!(app.input.value(), "original draft");
    assert!(app.card_draft_snapshot.is_none());
}

/// bd-1qol9 terminal/abort cleanup: AgentDone invalidates the ACTIVE ask,
/// every QUEUED card of both kinds, and answers them fail-closed BEFORE any
/// RunPending/idle input can run. Mutation-sensitive: before this fix the
/// queues survived the turn boundary and could swallow the next idle prompt.
#[test]
fn agent_done_invalidates_all_outstanding_cards_before_idle() {
    let dir = tempdir();
    let mut app = build_test_app(dir.path().to_path_buf());
    app.set_terminal_size(100, 30);
    app.ask_tool = Some(crate::ask::AskTool::new(crate::ask::AskPolicy::Recommended));

    let request: crate::ask::AskRequest = serde_json::from_value(json!({
        "questions": [{"question": "Active?", "options": [{"label": "A"}]}]
    }))
    .expect("active ask");
    if let Some(tool) = app.ask_tool.as_ref() {
        tool.register_channel_ui_request_for_tests("a-done");
        tool.register_channel_ui_request_for_tests("a-queued");
    }
    app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "a-done".to_string(),
        request,
    }));
    app.handle_pi_message(PiMsg::AskUiRequest(crate::ask::AskUiRequest {
        id: "a-queued".to_string(),
        request: serde_json::from_value(json!({
            "questions": [{"question": "Queued?", "options": [{"label": "B"}]}]
        }))
        .expect("queued ask"),
    }));
    app.handle_pi_message(PiMsg::ExtensionUiRequest(ext_input_card("e-done", "late?")));

    assert!(!app.ask_ui_queue.is_empty());
    assert!(!app.extension_ui_queue.is_empty());

    app.pending_inputs
        .push_back(PendingInput::Text("queued user input".to_string()));
    let cmd = app.handle_pi_message(PiMsg::AgentDone {
        usage: None,
        stop_reason: StopReason::Aborted,
        error_message: None,
    });

    assert!(cmd.is_some(), "idle handoff still schedules RunPending");
    assert!(app.active_ask_ui.is_none());
    assert!(app.active_extension_ui.is_none());
    assert!(app.ask_ui_queue.is_empty(), "queued asks invalidated");
    assert!(app.extension_ui_queue.is_empty(), "queued exts invalidated");
    assert!(app.active_input_card_kind.is_none());
    assert!(
        app.status_message.as_deref() == Some("Question dismissed")
            || app
                .status_message
                .as_deref()
                .is_some_and(|msg| msg.starts_with("Ask request expired")),
        "dismissal surfaced: {:?}",
        app.status_message
    );
}

#[test]
fn export_paths_are_chosen_the_same_way_for_both_stacks() {
    // These two are free functions rather than `PiApp` methods so the ftui
    // stack's `/export` lands the same file in the same place. Pin the naming
    // here, where both callers can be broken by one change.
    use super::{default_export_path, resolve_output_path};

    let cwd = std::path::Path::new("/work/project");

    let mut saved = crate::session::Session::in_memory();
    saved.path = Some(std::path::PathBuf::from("/sessions/2026-09-20-abc.jsonl"));
    assert_eq!(
        default_export_path(cwd, &saved),
        std::path::PathBuf::from("/work/project/pi-session-2026-09-20-abc.html"),
        "a saved session is named after its file stem"
    );

    let unsaved = crate::session::Session::in_memory();
    let expected = format!(
        "/work/project/pi-session-unsaved-{}.html",
        crate::session_picker::truncate_session_id(&unsaved.header.id, 8)
    );
    assert_eq!(
        default_export_path(cwd, &unsaved),
        std::path::PathBuf::from(expected),
        "an unsaved session falls back to a truncated id, not a bare name"
    );

    assert_eq!(
        resolve_output_path(cwd, "report.html"),
        std::path::PathBuf::from("/work/project/report.html"),
        "a relative argument resolves against the working directory"
    );
    assert_eq!(
        resolve_output_path(cwd, "  /tmp/elsewhere.html  "),
        std::path::PathBuf::from("/tmp/elsewhere.html"),
        "an absolute argument is taken as given, after trimming"
    );
    assert_eq!(
        resolve_output_path(cwd, "   "),
        std::path::PathBuf::from("/work/project/pi-session.html"),
        "whitespace is not a filename"
    );
}

const CLASSIC_PLAN_INSTRUCTIONS: &str =
    "Original instructions.\nAn unrelated approved-plan heading stays.";
const CLASSIC_PLAN_PROPOSAL: &str =
    "Inspect the parser, update its validation, and verify behavior.";

fn classic_plan_fixture(
    cwd: PathBuf,
    runtime: &asupersync::runtime::Runtime,
    stored: Session,
    save: bool,
) -> (
    PiApp,
    mpsc::Receiver<PiMsg>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let config = Config::default();
    // Use the native SDK owner and its actual registered submit_plan tool.
    // No command in these tests may start a provider request.
    let provider = Arc::new(
        crate::providers::openai::OpenAIProvider::new("classic-plan-fixture")
            .with_base_url("http://127.0.0.1:1/v1"),
    );
    let agent = Agent::new(
        provider,
        ToolRegistry::new(&[], &cwd, Some(&config)),
        AgentConfig {
            system_prompt: Some(CLASSIC_PLAN_INSTRUCTIONS.to_string()),
            approval_state: Some(crate::approval::ApprovalState::default()),
            ..AgentConfig::default()
        },
    );
    let resources = ResourceLoader::empty(config.enable_skill_commands());
    let resource_cli = ResourceCliOptions {
        no_skills: false,
        no_prompt_templates: false,
        no_extensions: false,
        no_themes: false,
        skill_paths: Vec::new(),
        prompt_paths: Vec::new(),
        extension_paths: Vec::new(),
        theme_paths: Vec::new(),
    };
    let mut entry = test_model_entry();
    entry.model.id = "classic-plan-fixture".to_string();
    entry.model.api = "openai-completions".to_string();
    entry.model.base_url = "http://127.0.0.1:1/v1".to_string();
    let (sender, receiver) = mpsc::channel(64);
    let app = PiApp::new(
        agent,
        Arc::new(Mutex::new(stored)),
        config,
        resources,
        resource_cli,
        cwd,
        entry.clone(),
        vec![entry.clone()],
        vec![entry],
        None,
        Vec::new(),
        sender,
        runtime.handle(),
        save,
        false,
        None,
        Some(KeyBindings::new()),
        Vec::new(),
        Usage::default(),
        None,
    );
    let events = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = Arc::clone(&events);
    let _ = app.agent.try_lock().unwrap().handle.subscribe(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
    });
    (app, receiver, events)
}

async fn classic_plan_event(receiver: &mut mpsc::Receiver<PiMsg>) -> PiMsg {
    let cx = Cx::for_request();
    asupersync::time::timeout(
        asupersync::time::wall_now(),
        std::time::Duration::from_secs(10),
        receiver.recv(&cx),
    )
    .await
    .expect("plan control settles")
    .expect("plan completion reaches the classic UI")
}

async fn classic_plan_command(
    app: &mut PiApp,
    receiver: &mut mpsc::Receiver<PiMsg>,
    args: &str,
) -> String {
    assert!(app.submit_message(&format!("/plan {args}")).is_none());
    assert!(app.plan_request.is_some(), "plan command was admitted");
    assert_eq!(app.agent_state, AgentState::Processing);
    let event = classic_plan_event(receiver).await;
    let PiMsg::PlanCommandFinished { message, .. } = &event else {
        panic!("plan controls must produce their own completion event");
    };
    let message = message.clone();
    let previous_messages = app.messages.len();
    assert!(app.handle_pi_message(event).is_none());
    assert!(app.plan_request.is_none());
    assert_eq!(app.agent_state, AgentState::Idle);
    assert_eq!(app.messages.len(), previous_messages + 1);
    assert!(
        app.agent.try_lock().is_ok(),
        "owner released before completion"
    );
    message
}

async fn classic_submit_plan(app: &PiApp, text: &str) -> crate::tools::ToolOutput {
    let tools = app.agent.try_lock().unwrap().shared_tools().snapshot();
    let output = tools
        .get("submit_plan")
        .expect("enter installs the SDK-bound native tool")
        .execute("classic-proposal", json!({"plan": text}), None)
        .await
        .expect("submit_plan executes");
    assert!(!output.is_error, "proposal accepted: {output:?}");
    output
}

fn classic_review_id(report: &str) -> String {
    report
        .lines()
        .find_map(|line| line.strip_prefix("Review ID: "))
        .expect("the displayed proposal has a review capability")
        .to_string()
}

#[test]
#[allow(clippy::too_many_lines)]
fn classic_fork_rebinds_selected_checkpoints_before_saving_and_requires_fresh_review() {
    for saved_state in ["invalid_checkpoint", "invalid_mode", "valid"] {
        let dir = tempdir();
        let sessions = dir.path().join("sessions");
        let runtime = RuntimeBuilder::current_thread()
            .with_reactor(asupersync::runtime::reactor::create_reactor().unwrap())
            .build()
            .unwrap();
        let mut source = Session::create_with_dir(Some(sessions.clone()));
        source.header.cwd = dir.path().display().to_string();
        let source_id = source.header.id.clone();
        let checkpoint = source.append_custom_entry(
            "plan_checkpoint".to_string(),
            Some(json!({
                "schema": if saved_state == "invalid_checkpoint" {
                    "invalid"
                } else {
                    "pi.plan.checkpoint.v1"
                },
                "sessionId": source_id,
                "mode": "approved",
                "plan": "The copied plan must be reviewed again",
            })),
        );
        if saved_state == "invalid_mode" {
            source.append_custom_entry(
                "plan_mode".to_string(),
                Some(json!({"mode": "invalid"})),
            );
        }
        let selection = source.append_message(SessionMessage::User {
            content: UserContent::Text("Continue from the saved proposal".to_string()),
            timestamp: Some(0),
        });
        runtime.block_on(source.save()).unwrap();
        let source_path = source.path.clone().unwrap();
        let source_bytes = std::fs::read(&source_path).unwrap();
        let file_count = std::fs::read_dir(&sessions).unwrap().count();
        let (mut app, mut receiver, events) =
            classic_plan_fixture(dir.path().to_path_buf(), &runtime, source, true);
        runtime.block_on(async {
            assert!(app.handle_slash_fork(&selection).is_none());
            assert_eq!(app.agent_state, AgentState::Processing);
            let terminal = classic_plan_event(&mut receiver).await;
            if saved_state != "valid" {
                let PiMsg::AgentError(error) = terminal else {
                    panic!("invalid inherited checkpoint must reject the fork");
                };
                assert!(error.contains("PLAN_CHECKPOINT_INVALID"));
                assert_eq!(app.session.try_lock().unwrap().header.id, source_id);
                assert_eq!(std::fs::read_dir(&sessions).unwrap().count(), file_count);
                assert_eq!(std::fs::read(&source_path).unwrap(), source_bytes);
                return;
            }
            assert!(matches!(terminal, PiMsg::ConversationReset { .. }));
            assert!(app.handle_pi_message(terminal).is_none());
            let restore = classic_plan_event(&mut receiver).await;
            assert!(matches!(restore, PiMsg::SetEditorText { .. }));
            assert!(app.handle_pi_message(restore).is_none());
            let (fork_id, fork_path) = {
                let fork = app.session.try_lock().unwrap();
                assert_ne!(fork.header.id, source_id);
                let SessionEntry::Custom(inherited) = fork.get_entry(&checkpoint).unwrap() else {
                    panic!("selected checkpoint retained");
                };
                let data = inherited.data.as_ref().unwrap();
                assert_eq!(data["sessionId"], fork.header.id);
                assert_eq!(data["mode"], "pending_approval");
                (
                    fork.header.id.clone(),
                    fork.path.clone().expect("fork saved before installation"),
                )
            };
            let state = app.agent.try_lock().unwrap().plan_state();
            assert_eq!(state.mode(), crate::plan::PlanMode::Planning);
            assert!(!state.allows_effects(crate::tools::ToolEffects::write()));
            assert_eq!(
                app.agent.try_lock().unwrap().system_prompt(),
                Some(CLASSIC_PLAN_INSTRUCTIONS)
            );
            assert!(
                app.agent
                    .try_lock()
                    .unwrap()
                    .handle
                    .pending_plan_review()
                    .unwrap()
                    .is_none()
            );
            let output = classic_submit_plan(&app, "Fresh proposal for this fork").await;
            assert_eq!(output.details.unwrap()["checkpointPersistence"], "saved");
            let report = classic_plan_command(&mut app, &mut receiver, "review").await;
            let review = classic_review_id(&report);
            let approved =
                classic_plan_command(&mut app, &mut receiver, &format!("approve {review}")).await;
            assert!(approved.contains("Saved to the session"));
            assert_eq!(state.mode(), crate::plan::PlanMode::Approved);
            let reopened = Session::open(fork_path.to_str().unwrap()).await.unwrap();
            assert_eq!(reopened.header.id, fork_id);
            assert_eq!(
                crate::plan::startup_plan_mode(&reopened).unwrap(),
                crate::plan::PlanMode::Approved
            );
            assert_eq!(std::fs::read(&source_path).unwrap(), source_bytes);
            assert_eq!(events.load(Ordering::SeqCst), 0);
        });
    }
}

#[test]
fn classic_plan_commands_review_exact_submission_and_remove_only_owned_context() {
    let dir = tempdir();
    let runtime = RuntimeBuilder::current_thread()
        .with_reactor(asupersync::runtime::reactor::create_reactor().unwrap())
        .build()
        .unwrap();
    let (mut app, mut receiver, events) = classic_plan_fixture(
        dir.path().to_path_buf(),
        &runtime,
        Session::in_memory(),
        false,
    );
    runtime.block_on(async {
        let entered = classic_plan_command(&mut app, &mut receiver, "enter").await;
        assert!(entered.contains("Memory-only"));
        let state = app.agent.try_lock().unwrap().plan_state();
        assert_eq!(state.mode(), crate::plan::PlanMode::Planning);
        assert!(!state.allows_effects(crate::tools::ToolEffects::write()));
        assert!(!state.allows_effects(crate::tools::ToolEffects::process()));
        let _ = classic_submit_plan(&app, CLASSIC_PLAN_PROPOSAL).await;
        assert_eq!(state.mode(), crate::plan::PlanMode::PendingApproval);

        let report = classic_plan_command(&mut app, &mut receiver, "review").await;
        assert!(report.contains(CLASSIC_PLAN_PROPOSAL));
        let first_id = classic_review_id(&report);
        assert!(app.submit_message("/plan approve").is_none());
        assert!(app.plan_request.is_none());
        assert!(receiver.try_recv().is_err());
        assert!(app.status_message.as_deref().unwrap().contains("usage:"));
        assert_eq!(state.mode(), crate::plan::PlanMode::PendingApproval);

        let wrong = classic_plan_command(
            &mut app,
            &mut receiver,
            &format!("approve {}", uuid::Uuid::new_v4()),
        )
        .await;
        assert!(wrong.contains("does not match the displayed proposal"));
        assert_eq!(state.mode(), crate::plan::PlanMode::PendingApproval);

        // Another authorized SDK client replaces even identical proposal text.
        // The old UI capability must not approve this new submission.
        {
            let mut agent = app.agent.try_lock().unwrap();
            let review = agent.handle.pending_plan_review().unwrap().unwrap();
            let rejected = agent
                .handle
                .reject_plan_review(&crate::agent_cx::AgentCx::for_request(), &review)
                .await
                .unwrap();
            assert_eq!(rejected.mode, crate::plan::PlanMode::Planning);
        }
        let _ = classic_submit_plan(&app, CLASSIC_PLAN_PROPOSAL).await;
        let stale =
            classic_plan_command(&mut app, &mut receiver, &format!("approve {first_id}")).await;
        assert!(stale.contains("PLAN_REVIEW_STALE"));
        assert_eq!(state.mode(), crate::plan::PlanMode::PendingApproval);
        assert_eq!(
            app.agent.try_lock().unwrap().system_prompt(),
            Some(CLASSIC_PLAN_INSTRUCTIONS)
        );

        let report = classic_plan_command(&mut app, &mut receiver, "review").await;
        let reviewed_id = classic_review_id(&report);
        assert_ne!(reviewed_id, first_id);
        app.pending_inputs.push_back(PendingInput::Text(
            "execution still needs an explicit submit".to_string(),
        ));
        let approved =
            classic_plan_command(&mut app, &mut receiver, &format!("approve {reviewed_id}")).await;
        assert!(approved.contains("No execution turn was started"));
        assert_eq!(state.mode(), crate::plan::PlanMode::Approved);
        let suffix = "\nAdditional instructions from an unrelated extension.";
        {
            let mut agent = app.agent.try_lock().unwrap();
            let prompt = agent.system_prompt().unwrap().to_string();
            assert!(prompt.starts_with(CLASSIC_PLAN_INSTRUCTIONS));
            assert_eq!(prompt.matches(CLASSIC_PLAN_PROPOSAL).count(), 1);
            assert_eq!(
                agent.approval_state().unwrap().mode(),
                crate::approval::ApprovalMode::AlwaysAsk
            );
            agent.set_system_prompt(Some(format!("{prompt}{suffix}")));
        }
        assert!(app.pending_inputs_paused_by_plan_control);
        assert!(app.handle_pi_message(PiMsg::RunPending).is_none());
        assert_eq!(app.pending_inputs.len(), 1);

        let exited = classic_plan_command(&mut app, &mut receiver, "off").await;
        assert!(exited.contains("Plan mode: off"));
        assert_eq!(state.mode(), crate::plan::PlanMode::Off);
        assert_eq!(
            app.agent.try_lock().unwrap().system_prompt(),
            Some(format!("{CLASSIC_PLAN_INSTRUCTIONS}{suffix}").as_str())
        );
        assert_eq!(app.pending_inputs.len(), 1);
        assert_eq!(events.load(Ordering::SeqCst), 0);
        assert!(app.agent.try_lock().unwrap().messages().is_empty());
    });
}

#[test]
fn classic_plan_unconfirmed_approval_is_reported_and_saved_without_replaying_decision() {
    let dir = tempdir();
    let path = dir.path().join("plan.jsonl");
    let blocked_parent = dir.path().join("not-a-directory");
    std::fs::write(&blocked_parent, b"existing unrelated file").unwrap();
    let mut stored = Session::in_memory();
    stored.path = Some(path.clone());
    let runtime = RuntimeBuilder::current_thread()
        .with_reactor(asupersync::runtime::reactor::create_reactor().unwrap())
        .build()
        .unwrap();
    let (mut app, mut receiver, events) =
        classic_plan_fixture(dir.path().to_path_buf(), &runtime, stored, true);
    runtime.block_on(async {
        let entered = classic_plan_command(&mut app, &mut receiver, "enter").await;
        assert!(entered.contains("Saved to the session"));
        let submitted = classic_submit_plan(&app, CLASSIC_PLAN_PROPOSAL).await;
        assert_eq!(submitted.details.unwrap()["checkpointPersistence"], "saved");
        let report = classic_plan_command(&mut app, &mut receiver, "review").await;
        let id = classic_review_id(&report);
        let durable_pending = std::fs::read(&path).unwrap();
        app.session.try_lock().unwrap().path = Some(blocked_parent.join("plan.jsonl"));

        let report = classic_plan_command(&mut app, &mut receiver, &format!("approve {id}")).await;
        assert!(report.contains("Saving was NOT confirmed"));
        assert!(report.contains("Live plan state was not rolled back"));
        assert!(report.contains("/plan save"));
        assert!(report.contains("do not repeat the approval decision"));
        assert!(!report.contains("Saved to the session"));
        assert_eq!(
            app.agent.try_lock().unwrap().plan_state().mode(),
            crate::plan::PlanMode::Approved
        );
        assert!(
            app.agent
                .try_lock()
                .unwrap()
                .system_prompt()
                .unwrap()
                .contains(CLASSIC_PLAN_PROPOSAL)
        );
        assert_eq!(std::fs::read(&path).unwrap(), durable_pending);
        assert_eq!(
            std::fs::read(&blocked_parent).unwrap(),
            b"existing unrelated file"
        );
        let replay = classic_plan_command(&mut app, &mut receiver, &format!("approve {id}")).await;
        assert!(replay.contains("No displayed proposal"));

        app.session.try_lock().unwrap().path = Some(path.clone());
        let saved = classic_plan_command(&mut app, &mut receiver, "save").await;
        assert!(saved.contains("Saved to the session"));
        let reopened = Session::open(path.to_str().unwrap()).await.unwrap();
        assert_eq!(
            crate::plan::replayed_plan_mode(&reopened),
            crate::plan::PlanMode::Approved
        );
        assert_eq!(
            app.agent
                .try_lock()
                .unwrap()
                .system_prompt()
                .unwrap()
                .matches(CLASSIC_PLAN_PROPOSAL)
                .count(),
            1
        );
        assert_eq!(events.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn classic_stale_plan_completion_cannot_release_newer_foreground_request() {
    let dir = tempdir();
    let runtime = RuntimeBuilder::current_thread()
        .with_reactor(asupersync::runtime::reactor::create_reactor().unwrap())
        .build()
        .unwrap();
    let (mut app, mut receiver, events) = classic_plan_fixture(
        dir.path().to_path_buf(),
        &runtime,
        Session::in_memory(),
        false,
    );
    runtime.block_on(async {
        assert!(app.submit_message("/plan enter").is_none());
        let completion = classic_plan_event(&mut receiver).await;
        let PiMsg::PlanCommandFinished {
            owner_session_id, ..
        } = &completion
        else {
            panic!("expected a real plan completion");
        };
        let owner_session_id = owner_session_id.clone();
        assert_eq!(app.agent_state, AgentState::Processing);
        assert!(app.plan_request.is_some());
        assert!(
            app.handle_pi_message(PiMsg::EnqueuePendingInput {
                session_id: owner_session_id.clone(),
                input: PendingInput::GeneratedText(
                    "arrived while plan control was settling".to_string(),
                ),
            })
            .is_none()
        );
        assert!(
            app.handle_pi_message(PiMsg::EnqueuePendingInput {
                session_id: "a different session".to_string(),
                input: PendingInput::GeneratedText("foreign queued input".to_string()),
            })
            .is_none()
        );
        assert_eq!(app.pending_inputs.len(), 1);
        assert!(matches!(
            app.pending_inputs.front(),
            Some(PendingInput::GeneratedText(text))
                if text == "arrived while plan control was settling"
        ));
        let newer_id = uuid::Uuid::new_v4().to_string();
        app.plan_request = Some(PlanCommandRequest {
            id: newer_id.clone(),
            owner_session_id: owner_session_id.clone(),
            origin: app.session_action_admission.capture_origin(),
        });
        app.pending_inputs
            .push_back(PendingInput::Text("keep this queued".to_string()));
        let before = app.messages.len();
        assert!(app.handle_pi_message(completion).is_none());
        assert!(
            app.handle_pi_message(PiMsg::PlanCommandFinished {
                owner_session_id: "a different session".to_string(),
                request_id: newer_id.clone(),
                message: "a stale completion must not appear".to_string(),
            })
            .is_none()
        );
        assert_eq!(app.messages.len(), before);
        assert_eq!(app.agent_state, AgentState::Processing);
        assert_eq!(app.plan_request.as_ref().unwrap().id, newer_id);
        assert!(
            app.handle_pi_message(PiMsg::AgentDone {
                usage: None,
                stop_reason: StopReason::Stop,
                error_message: None,
            })
            .is_none()
        );
        assert_eq!(app.agent_state, AgentState::Processing);
        assert_eq!(app.plan_request.as_ref().unwrap().id, newer_id);
        assert_eq!(app.pending_inputs.len(), 2);

        assert!(
            app.handle_pi_message(PiMsg::PlanCommandFinished {
                owner_session_id,
                request_id: newer_id,
                message: "the current request finished".to_string(),
            })
            .is_none()
        );
        assert!(app.plan_request.is_none());
        assert_eq!(app.agent_state, AgentState::Idle);
        assert_eq!(app.messages.len(), before + 1);
        assert!(app.handle_pi_message(PiMsg::RunPending).is_none());
        assert_eq!(app.pending_inputs.len(), 2);
        assert!(matches!(
            app.pending_inputs.front(),
            Some(PendingInput::GeneratedText(text))
                if text == "arrived while plan control was settling"
        ));
        assert_eq!(events.load(Ordering::SeqCst), 0);
    });
}
