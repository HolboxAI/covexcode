/// The batch-executor harness the subagent tests were written around. The
/// production loop it once held is gone; every session runs in `headless`.
#[cfg(test)]
mod agent;
mod app;
mod approval;
mod artifacts;
mod auth;
mod backend;
mod clipboard;
mod client_session;
mod compact;
mod config;
mod contrast;
mod core_tui;
mod danger;
mod dateutil;
mod db;
mod deploy;
mod diff;
mod domain;
mod errors;
mod event_allowance;
mod feedback;
mod file_locks;
mod headless;
mod history;
mod llm;
mod locked_store;
mod login;
mod lsp;
mod mailbox;
mod mcp;
mod message;
mod notice;
mod plan;
mod projects;
mod protocol;
mod providers;
mod quota;
mod read_policy;
mod requests;
mod rollback;
mod secrets;
mod session;
mod session_client;
mod shell;
mod subagent;
mod tasks;
mod teammates;
mod telemetry;
mod theme;
mod tools;
mod transport;
mod ui;
mod upgrade;
mod usage;
mod worktree;
mod workspace;

use app::App;
use config::{ApprovalMode, Config};
use crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
#[cfg(unix)]
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen,
    LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::widgets::Widget;
use ratatui::{Terminal, TerminalOptions, Viewport};
use std::error::Error;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use workspace::Workspace;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Opt-in stderr tracing for benchmarks and troubleshooting.
///
/// Silent unless `COVEXCODE_TRACE` is set, so normal CLI output is unchanged.
/// The `perf` target carries model-request timings; other targets keep their
/// existing behavior.
fn init_tracing() {
    if std::env::var_os("COVEXCODE_TRACE").is_none() {
        return;
    }
    let _ = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .try_init();
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    init_tracing();

    // Handle flags before touching the terminal, so `--version` works when
    // piped and `--upgrade` still runs even if the config file is broken.
    let argv: Vec<String> = std::env::args().skip(1).collect();

    // Secrets are managed before the TUI starts and never through the model:
    // the value is read from the terminal, kept out of argv and out of the
    // conversation, and stored owner-only.
    if argv.first().map(String::as_str) == Some("secrets") {
        if let Err(e) = run_secrets(&argv[1..]) {
            eprintln!("\u{2717} {e}");
            std::process::exit(1);
        }
        return Ok(());
    }

    let mut upgrade = false;
    let mut force = false;
    let mut plan = false;
    let mut resume = false;
    let mut acp = false;
    let mut do_login = false;
    let mut do_logout = false;
    for arg in &argv {
        match arg.as_str() {
            "-V" | "--version" => {
                println!("covexcode {VERSION}");
                return Ok(());
            }
            // An ACP client (covexcode-ide) shells out to this to build its own
            // provider picker from the same registry `/provider` uses in the
            // TUI, rather than hand-copying the table into TypeScript.
            "--providers-json" => {
                println!(
                    "{}",
                    serde_json::to_string(providers::PROVIDERS).expect("PROVIDERS must serialize")
                );
                return Ok(());
            }
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            "-u" | "--upgrade" => upgrade = true,
            "-f" | "--force" => force = true,
            "-p" | "--plan" => plan = true,
            "-r" | "--resume" => resume = true,
            "--acp" => acp = true,
            "login" => do_login = true,
            "logout" => do_logout = true,
            other => {
                eprintln!("Unknown argument: {other}\n");
                print_help();
                std::process::exit(2);
            }
        }
    }

    if do_login {
        if let Err(e) = login::login().await {
            eprintln!("✗ Login failed: {e}");
            std::process::exit(1);
        }
        // Fall through into the TUI — signing in and then having to type
        // `covexcode` again is the flow users bounce off.
        println!();
        println!("Starting covexcode…");
        println!();
        // The TUI needs a real terminal. When login is driven from an IDE
        // task, a pipe, or any tool without a PTY, attempting it just flashes
        // the alternate screen and exits; say what to do instead.
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            println!(
                "Signed in. Open an interactive terminal and run `covexcode` to start the TUI."
            );
            return Ok(());
        }
    }
    if do_logout {
        if let Err(e) = login::logout().await {
            eprintln!("✗ Logout failed: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }

    if upgrade {
        // Always a force install. Startup now offers the upgrade whenever
        // there is a newer release, so reaching for `--upgrade` by hand means
        // "reinstall regardless" -- either main has moved without a version
        // bump, or the install itself is suspect. Answering "already up to
        // date, nothing to do" to someone who typed it deliberately is the
        // unhelpful reading. `--force` is still accepted and now redundant.
        let _ = force;
        // Handled here rather than returned: the default runtime handler prints
        // Err via Debug, which turns a connection failure into a wall of
        // struct-dump instead of a sentence.
        if let Err(e) = upgrade::run(true).await {
            eprintln!("✗ Upgrade failed: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if force {
        eprintln!("--force only means something alongside --upgrade.\n");
        print_help();
        std::process::exit(2);
    }

    // Asked before `Config::load`, because loading is what performs the
    // adoption (see `config::adopt_legacy_dir`) and afterwards there is
    // nothing left to detect.
    let migrating = config::legacy_dir_pending();

    let config = Config::load()?;

    // The ACP entry point never touches a terminal at all -- it reads/writes
    // ndjson over stdio, so it has to branch off before `theme::init` (which
    // asks the terminal a question) or `setup_terminal` (which takes it over
    // outright). See transport.rs's own module docs for the protocol.
    if acp {
        return transport::run(config).await;
    }

    // Before anything is drawn: the colours depend on the terminal's
    // background, and asking for that needs the terminal to itself, with
    // no alternate screen up and nothing else reading stdin.
    theme::init(theme::resolve_mode(&config.ui.theme));

    // Before the terminal is taken over, so this is an ordinary question on an
    // ordinary shell: the answer may be to run the installer, which prints its
    // own progress and needs stdout to itself.
    if let Some(latest) = upgrade::check_on_start(config.update.check_on_start).await {
        if offer_upgrade(&latest).await {
            return Ok(());
        }
    }

    // Set only by a `/pull` relaunch (see `relaunch_in`), never by a user --
    // this is how the new process knows both where to root itself and that
    // it should check for pending change requests below, instead of every
    // ordinary launch paying for that check.
    let pull_dir = std::env::var("COVEXCODE_PULL_DIR")
        .or_else(|_| std::env::var("BOXCODE_PULL_DIR"))
        .ok();
    let (workspace, workspace_status) = open_workspace(&config, pull_dir.as_deref());
    if let Some(ws) = workspace.as_ref() {
        projects::record_access(ws.root());
    }
    // Every session is engine-backed, and the engine needs a workspace even
    // for chat-only use (tools disabled, or an unreadable configured
    // directory). Fall back to the current directory for that session; the
    // status line still reports why the configured workspace is off.
    let Some(engine_workspace) = workspace.clone().or_else(|| {
        std::env::current_dir()
            .ok()
            .and_then(|dir| Workspace::new(dir).ok())
    }) else {
        eprintln!("{workspace_status}");
        eprintln!("No usable directory to start a session in.");
        return Ok(());
    };

    // Detached, not awaited: a slow or unreachable telemetry endpoint must
    // never delay the terminal coming up. See telemetry.rs -- this is a
    // no-op until a real endpoint is configured, and every failure inside it
    // is already silent.
    tokio::spawn(telemetry::ping_active_if_new_day(VERSION));
    login::spawn_heartbeat_loop();

    // The two modes the app has to be able to undo, kept where the panic hook
    // and the post-login reattach can both read the current ones -- see
    // `TerminalModes`.
    let modes = TerminalModes::new(setup_terminal()?, false);
    let mut terminal = open_terminal(&modes)?;
    install_panic_hook(modes.clone());

    let mut app = App::new(config);
    if plan {
        app.mode = tools::Mode::Plan;
    }
    // Loaded before the first prompt so a limit already spent today is in force
    // from the start, not after the first request slips through.
    if app.config.quota.enabled {
        app.quota = quota::DailyQuota::load(&quota::today());
    }
    app.workspace_status = workspace_status;
    app.prompt_history = history::load_prompts();
    // Said once, on the welcome screen: a migration nobody is told about is
    // one nobody can verify.
    if migrating {
        app.startup_notices.push(
            "Renamed to covexcode: your settings and history moved into ~/.covexcode.".to_string(),
        );
    }
    for name in config::deprecated_env_vars_in_use() {
        app.startup_notices.push(format!(
            "{name} is deprecated. Rename it to COVEXCODE_{} — the old name still works for now.",
            name.trim_start_matches("TUISAMPLE_")
        ));
    }
    app.workspace_root = workspace
        .as_ref()
        .map(|ws| ws.root().display().to_string())
        .unwrap_or_default();
    // The project's plan, if it has one. Read before the welcome panel is
    // drawn, and picked up without being asked: a `plan.md` sitting in the
    // project is the plan, and needing a command to say so would just be a
    // step between the file and the obvious meaning of it being there. What
    // was found is stated on the welcome panel either way.
    if let Some(ws) = workspace.as_ref() {
        match plan::open(ws.root()) {
            Some(Ok(found)) => app.adopt_plan(found),
            Some(Err(e)) => app.note_unreadable_plan(&e),
            None => {}
        }
    }
    // Only checked on a `/pull` relaunch, not every ordinary launch -- the
    // whole point of `/pull` landing here is "select, then see the changes"
    // in one motion (see the design discussion this came out of), so this is
    // where that promise gets kept. A failure here (no endpoint configured,
    // not actually published, the control-plane unreachable) says nothing
    // rather than turning a step /pull was never really about into a reason
    // landing in the project fails.
    if pull_dir.is_some() {
        if let Some(ws) = workspace.as_ref() {
            if let Ok(requests) =
                requests::list_pending(ws.root(), &app.config.tools.requests_endpoint).await
            {
                if !requests.is_empty() {
                    app.startup_notices.push(format!(
                        "{} pending change request{} for this project -- call \
                         list_change_requests to see them.",
                        requests.len(),
                        if requests.len() == 1 { "" } else { "s" }
                    ));
                }
            }
        }
    }
    // Unlike the /pull-only check above, this runs on every ordinary
    // launch -- deliberately, since "opens with what broke" is the entire
    // point of the reported-errors feature (there is no other moment covexcode
    // is spawned that isn't already mid-conversation, see the delivery
    // design in errors.rs/docs). Two guards keep this from repeating the
    // cost the /pull check was written to avoid:
    //   - gated on (and now resolved via) `ids_published_under`, a local,
    //     synchronous registry read -- the common case (an unpublished
    //     project) pays no network cost at all, not even a fast one.
    //   - a short, separate timeout, well under `errors::list_pending`'s own
    //     30s client timeout (sized for an explicit tool call the user is
    //     already waiting on). A slow or unreachable errors service must
    //     delay the terminal coming up by a bounded couple of seconds at
    //     most, never by 30.
    //
    // Deliberately `ids_published_under`, not `any_published_under` +
    // `errors::list_pending(ws.root(), ...)`: the latter pairing was a real
    // bug -- `any_published_under` prefix-matches (so it correctly says
    // "yes" for a project published as one file, whose registry key is the
    // *file*, not the workspace directory), but `list_pending`'s own lookup
    // is an exact match on whatever path it's given. Passing it the
    // workspace root directly meant the gate said yes and the lookup then
    // always failed for exactly that (common) case -- paying this check's
    // network cost on every single launch, forever, while never being able
    // to deliver a notice, with nothing visible to say so. Resolving the id
    // once via `ids_published_under` and calling `list_pending_for_id`
    // (which needs no path at all) closes that gap. Only the first id is
    // checked when a workspace has published more than one artifact --
    // deliberately not fanned out to all of them here, to keep this bounded
    // at one 3s check per launch rather than one per artifact.
    if let Some(ws) = workspace.as_ref() {
        if let Some(project_id) = artifacts::ids_published_under(ws.root()).into_iter().next() {
            let check = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                errors::list_pending_for_id(&project_id, &app.config.tools.errors_endpoint),
            )
            .await;
            if let Ok(Ok(reported)) = check {
                if !reported.is_empty() {
                    let total: u64 = reported.iter().map(|e| e.count).sum();
                    app.startup_notices.push(format!(
                        "{} runtime error{} reported for this project ({total} occurrence{}) -- \
                         call list_change_requests to see them.",
                        reported.len(),
                        if reported.len() == 1 { "" } else { "s" },
                        if total == 1 { "" } else { "s" }
                    ));
                }
            }
        }
    }
    if resume {
        app.resume_latest();
    }
    // A channel rather than more variants on `StreamEvent`: a deployment is
    // not the model talking, and folding it into the LLM transport's event
    // type would make every match there carry cases that cannot occur.
    let (deploy_tx, mut deploy_rx) = mpsc::channel::<deploy::DeployEvent>(256);
    // And another, for the same reason again: `/hosted` asks the hosting
    // control plane about several projects at once, which is neither the model
    // talking nor a deployment running. One message, sent once.
    let (hosted_tx, mut hosted_rx) = mpsc::channel::<Vec<backend::Mine>>(8);
    let (feedback_tx, mut feedback_rx) = mpsc::channel::<Result<(), String>>(8);

    // Every session runs through the engine now; there is no App-owned agent
    // loop left to drive. The engine gets the same recording App just loaded
    // (if any), so a resumed conversation is not one-sided.
    let history = app
        .pending_resume
        .take()
        .map(|path| session::load_chat(&path))
        .filter(|messages| !messages.is_empty());
    let mut core =
        core_tui::CoreTui::start_with_history(engine_workspace, app.config.clone(), history);
    app.core_session = true;

    let result = run_app(
        &mut terminal,
        &mut app,
        &mut core,
        deploy_tx,
        &mut deploy_rx,
        hosted_tx,
        &mut hosted_rx,
        feedback_tx,
        &mut feedback_rx,
        &modes,
    )
    .await;

    // Erase the inline viewport before the terminal goes back to normal.
    //
    // The viewport is a strip ratatui owns at the bottom of the real
    // terminal; leaving raw mode does not remove what was drawn there. So
    // "Goodbye!" and then the shell prompt were printed straight over the
    // still-visible input box, producing the overlapped mess of a half prompt
    // box with text through it. Clearing first, then leaving one blank line,
    // means the shell comes back to a clean row.
    let _ = terminal.clear();
    let (_, alternate_screen) = modes.get();
    if !alternate_screen {
        println!();
    }
    restore_terminal(&modes)?;

    // Then, on a clean exit, take the conversation off the terminal entirely.
    //
    // Three conditions, and each one is a case where wiping the screen would
    // destroy something worth more than the tidiness:
    //
    //   * `result.is_ok()` -- an error is printed just below, and an error
    //     that erased itself is worse than no error at all.
    //   * `!alternate_screen` -- that fallback has already restored whatever
    //     was on screen before covexcode started. Clearing on top of it would
    //     wipe the user's own terminal rather than ours.
    //   * the setting -- see `UiConfig::clear_on_exit` for the trade.
    //
    // Nothing is lost that was not already on screen: the session is on disk
    // either way, and `--resume` picks it up.
    let wiped = should_clear_on_exit(&app.config.ui, alternate_screen, result.is_ok());
    if wiped {
        clear_scrollback();
    }
    // `/pull` set this instead of just exiting -- checked only after the
    // terminal is back to normal (raw mode and the alternate screen both
    // released), since the relaunched process needs the real terminal to set
    // up its own. See `relaunch_in` for why this is a fresh process at all
    // rather than an in-place switch.
    if let Some(dir) = app.pending_relaunch.take() {
        relaunch_in(&dir)?;
        // Reaching here at all means `relaunch_in` could not replace this
        // process (the non-Unix path exits directly on success) -- fall
        // through to the ordinary exit rather than pretending nothing
        // happened.
    }
    if let Err(e) = &result {
        eprintln!("Error: {e}");
    }
    // Skipped when the screen was wiped: "Goodbye!" alone at the top of a
    // blank terminal is the one thing left of a session that was supposed to
    // leave nothing. The shell prompt coming back says it exited.
    if !wiped {
        println!("Goodbye!");
    }
    result
}

/// Clear the screen *and* the scrollback, leaving the terminal as it was
/// found.
///
/// `\x1b[3J` is the part that matters and the part that is easy to leave out:
/// `[2J` alone clears what is visible, so the whole conversation is still
/// there one scroll up, which is not what "close it" means to anyone. This is
/// byte for byte what `clear(1)` emits on a terminal that supports it.
///
/// Written straight to stdout rather than through crossterm: `Clear` has no
/// variant for the saved-lines buffer, and a terminal that does not understand
/// the sequence ignores it, which is the correct outcome anyway.
fn clear_scrollback() {
    use std::io::Write;
    let mut stdout = io::stdout();
    let _ = stdout.write_all(CLEAR_SCROLLBACK);
    let _ = stdout.flush();
}

/// Erase saved lines, home the cursor, erase the screen -- byte for byte what
/// `clear(1)` emits.
///
/// A named constant so the `[3J` cannot be quietly dropped: without it this
/// clears only what is visible and the conversation is one scroll away, which
/// is the bug rather than the fix. There is a test.
const CLEAR_SCROLLBACK: &[u8] = b"\x1b[3J\x1b[H\x1b[2J";

/// Whether quitting should take the conversation off the terminal.
///
/// Split out of `main` because each `false` here is a case where tidiness
/// would destroy something worth more, and a condition like that is worth
/// being able to test rather than read.
fn should_clear_on_exit(ui: &config::UiConfig, alternate_screen: bool, ok: bool) -> bool {
    // An error is printed immediately after this, and one that erased itself
    // would be worse than none -- at least a missing message leaves an exit
    // code to go on.
    if !ok {
        return false;
    }
    // The alternate-screen fallback has already put back whatever was on
    // screen before covexcode started. Clearing on top of that would wipe the
    // user's own terminal rather than ours.
    if alternate_screen {
        return false;
    }
    ui.clear_on_exit
}

/// Re-launches the covexcode binary rooted at `dir`, in place of this process
/// on Unix (`exec` -- never returns on success) or by spawning and waiting on
/// platforms without one. `Workspace` is built once at startup and held for
/// the life of the process (see `workspace.rs`); there is no in-place way to
/// point a running session at a different project, so `/pull` is a fresh
/// process, not a live switch.
fn relaunch_in(dir: &std::path::Path) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.env("COVEXCODE_PULL_DIR", dir);
    // Keep the old name so a mid-upgrade relaunch still finds the pull root.
    cmd.env("BOXCODE_PULL_DIR", dir);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Only returns at all if exec itself failed -- success replaces this
        // process outright, so there is nothing after this line to reach.
        Err(cmd.exec())
    }
    #[cfg(not(unix))]
    {
        let status = cmd.status()?;
        std::process::exit(status.code().unwrap_or(0));
    }
}

/// Resolve the root the model is confined to, and a line describing the outcome.
///
/// A workspace that cannot be opened must not stop the app: it still works as a
/// plain chat client, just without file access, so the failure degrades to a
/// notice on the welcome screen instead of a startup error.
/// Print any newly-finished messages above the viewport.
///
/// `insert_before` needs the height up front, so each message is laid out
/// twice: once to count the lines, once to draw them. That is cheap next to
/// the alternative of guessing and either clipping the message or leaving a
/// gap.
/// How many rows fit in one `insert_before` without outgrowing the buffer
/// ratatui 0.26 allocates for it.
///
/// `Buffer::filled` sizes its content with `Rect::area()`, which is a `u16`
/// and saturates at 65_535 cells, but the widgets then index the full
/// requested area. A scrollback flush of `width * height` past that limit
/// therefore panics with `len is 65535 but the index is 65535` -- which a
/// long reply reaches easily at 80 columns. Splitting the flush keeps every
/// temporary buffer inside the limit.
fn scrollback_chunk_rows(width: u16) -> usize {
    (u16::MAX as usize / width.max(1) as usize).max(1)
}

/// Draw `lines` above the inline viewport in buffers small enough for
/// ratatui 0.26. See `scrollback_chunk_rows` for why this is not a single
/// `insert_before`.
fn insert_scrollback_lines<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    width: u16,
    lines: Vec<ratatui::text::Line<'static>>,
) -> io::Result<()> {
    for chunk in lines.chunks(scrollback_chunk_rows(width)) {
        let height = chunk.len() as u16;
        if height == 0 {
            continue;
        }
        terminal.insert_before(height, |buf| {
            let area = Rect {
                x: 0,
                y: 0,
                width,
                height,
            };
            ratatui::widgets::Paragraph::new(chunk.to_vec())
                .block(
                    ratatui::widgets::Block::default()
                        .padding(ratatui::widgets::Padding::new(2, 1, 0, 0)),
                )
                .render(area, buf);
        })?;
    }
    Ok(())
}

fn flush_to_scrollback<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
) -> io::Result<()> {
    if app.welcome_flushed && app.drainable().is_empty() && app.streamed_ready().is_none() {
        return Ok(());
    }
    let width = terminal.size()?.width;
    // Same gutter the viewport uses, so a message does not shift sideways as
    // it crosses from one to the other.
    let text_width = width.saturating_sub(3).max(1) as usize;

    if !app.welcome_flushed {
        let lines = ui::welcome_lines(app, text_width);
        insert_scrollback_lines(terminal, width, lines)?;
        app.welcome_flushed = true;
    }

    // Push finished lines of the in-flight reply up as they complete, so a long
    // answer scrolls the terminal like ordinary output instead of being trimmed
    // to whatever fits the strip at the bottom.
    if let Some(ready) = app.streamed_ready() {
        let text = ready.to_string();
        // One trailing newline, not all of them: that one is the last line's
        // own terminator and would otherwise print an extra blank row. Any
        // before it are deliberate blank lines in the reply, and a chunk now
        // spans several lines (see `safe_flush_end`), so stripping the lot
        // would swallow the paragraph break after a table or code block.
        let lines: Vec<_> = ui::wrapped_lines(text.strip_suffix('\n').unwrap_or(&text), text_width);
        if !lines.is_empty() {
            insert_scrollback_lines(terminal, width, lines)?;
        }
        app.stream_printed += text.len();
    }

    let pending: Vec<_> = app.drainable().to_vec();
    for msg in pending {
        let lines = ui::message_lines(&msg, text_width);
        if lines.is_empty() {
            app.flushed += 1;
            continue;
        }
        insert_scrollback_lines(terminal, width, lines)?;
        app.flushed += 1;
    }
    Ok(())
}

/// `override_root` is `/pull`'s doing: a relaunch (see `relaunch_in`) passes
/// the chosen project's path via `BOXCODE_PULL_DIR` rather than trusting
/// `config.tools.workspace`, since a developer who has customized that
/// setting to something other than the default "." must not have `/pull`
/// silently land in the wrong place.
fn open_workspace(config: &Config, override_root: Option<&str>) -> (Option<Workspace>, String) {
    if !config.tools.enabled {
        return (None, "off (enabled = false in config.toml)".to_string());
    }
    let root = override_root.unwrap_or(&config.tools.workspace);
    match Workspace::new(root) {
        Ok(workspace) => {
            let root = workspace.root().display().to_string();
            // Every one of these is worth seeing before typing the first
            // prompt: a shell tool can change anything, so which actions stop
            // to ask is stated outright rather than discovered. It is said in
            // both modes now, not only the loose one -- the default *is* the
            // loose one, and a posture nobody was told about is one nobody
            // chose.
            let mut status = format!("commands run in {root}");
            status.push_str(match config.tools.approval {
                ApprovalMode::Destructive => " — destructive actions ask first",
                ApprovalMode::Always => " — every write and command asks first",
            });
            if workspace.is_broad() {
                status.push_str(" — this is a very broad directory");
            }
            (Some(workspace), status)
        }
        Err(e) => (None, format!("off — {e}")),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_app(
    // Concrete rather than generic: taking the terminal back after a login
    // means replacing it wholesale, and the replacement is built for this
    // backend -- see `reattach_terminal`.
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    core: &mut core_tui::CoreTui,
    deploy_tx: mpsc::Sender<deploy::DeployEvent>,
    deploy_rx: &mut mpsc::Receiver<deploy::DeployEvent>,
    hosted_tx: mpsc::Sender<Vec<backend::Mine>>,
    hosted_rx: &mut mpsc::Receiver<Vec<backend::Mine>>,
    feedback_tx: mpsc::Sender<Result<(), String>>,
    feedback_rx: &mut mpsc::Receiver<Result<(), String>>,
    modes: &TerminalModes,
) -> Result<(), Box<dyn Error>> {
    loop {
        // Hand finished messages to the terminal before drawing. Once printed
        // they are the terminal's -- its scrollback, its selection, its search
        // -- and this loop never touches them again.
        flush_to_scrollback(terminal, app)?;
        terminal.draw(|f| ui::render(f, app))?;

        // Keyboard / paste input.
        let was_busy = app.is_busy();
        // An idle window has nothing to animate: the spinner, streaming text
        // and deploy panel only exist while a turn or overlay is active. A
        // keystroke wakes `poll` immediately regardless of timeout, so the
        // longer idle window costs no input latency; it only sets how quickly
        // a background-teammate update is noticed when nothing else is
        // happening. This is a backoff, not the full event-driven loop the
        // speed plan describes -- that needs the engine channel in the same
        // `select!`, which is a separate change.
        let poll_after = if app.is_busy() || app.overlay.is_some() {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(250)
        };
        if event::poll(poll_after)? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    match key.code {
                        // Ctrl-C asks first. Ctrl-D is left as an immediate
                        // exit: it is the deliberate "I am done" key and is
                        // not pressed by reflex the way Ctrl-C is.
                        KeyCode::Char('c') if ctrl => {
                            if app.request_quit() {
                                break;
                            }
                        }
                        KeyCode::Char('d') if ctrl => break,
                        _ => app.handle_key_with_terminal(terminal, key),
                    }
                }
                Event::Paste(text) => app.handle_paste(text),
                _ => {}
            }
        }
        // A key that took the app out of a busy state (Esc, a confirmed quit)
        // must also stop the engine turn.
        if was_busy && !app.is_busy() {
            core.cancel(app);
        }

        // Engine events become App state through the bridge; the loop's job
        // is only to pump them.
        core.drain(app);
        // The user may have answered an approval prompt this tick; App
        // recorded the choice, the bridge sends it to the engine.
        core.answer_queued_decision(app);

        // Deployment progress. Same shape as the token drain above, and drained
        // to exhaustion for the same reason: a build emits output in bursts,
        // and one line per frame would show a finished build still scrolling.
        while let Ok(event) = deploy_rx.try_recv() {
            app.handle_deploy_event(event);
        }

        while let Ok(projects) = hosted_rx.try_recv() {
            app.show_hosted(projects);
        }

        while let Ok(result) = feedback_rx.try_recv() {
            app.finish_feedback(result);
        }

        app.check_clipboard_result();

        // `/hosted` asking the control plane what is still up. Spawned like
        // everything else that touches the network: four requests behind each
        // other's timeouts would freeze the UI for as long as the slowest one.
        if let Some(projects) = app.hosted_request.take() {
            let hosted_tx = hosted_tx.clone();
            let endpoint = app.config.tools.backend_endpoint.clone();
            tokio::spawn(async move {
                let answered = backend::statuses(&endpoint, projects).await;
                let _ = hosted_tx.send(answered).await;
            });
        }

        // `/feedback`: log first (so the message is on disk before the network
        // can fail), then send fire-and-forget. Opted-out runs log only. A
        // local write failure is the one outcome surfaced as an error; the
        // send itself never fails, because the endpoint may not exist yet.
        if let Some(message) = app.feedback_request.take() {
            match crate::feedback::log(&message) {
                Err(e) => {
                    let _ = feedback_tx.send(Err(e)).await;
                }
                Ok(()) if crate::feedback::is_opted_out() => {
                    // Logged locally, nothing to send. The Enter line already
                    // told the user it was saved locally.
                }
                Ok(()) => {
                    let feedback_tx = feedback_tx.clone();
                    tokio::spawn(async move {
                        let result = crate::feedback::send(&message, VERSION).await;
                        let _ = feedback_tx.send(result).await;
                    });
                }
            }
        }

        // Work the deployment flow asked for. Spawned, never awaited inline:
        // a build takes minutes, and running it on the event loop would freeze
        // the whole UI -- no redraw, no spinner, no Esc.
        if let Some(action) = app.deploy_action.take() {
            match action {
                deploy::DeployAction::Run { step, command, cwd } => {
                    let deploy_tx = deploy_tx.clone();
                    let handle = tokio::spawn(async move {
                        let output = deploy::runner::run(&command, &cwd, Some(&deploy_tx)).await;
                        let _ = deploy_tx
                            .send(deploy::DeployEvent::Finished { step, output })
                            .await;
                    });
                    app.deploy_abort = Some(handle.abort_handle());
                }

                // A browser login needs the real terminal: the vendor CLIs
                // print a URL and wait, and with a closed stdin they cannot run
                // their own prompt at all. So the TUI stands down for the
                // duration and is rebuilt afterwards -- the same move an editor
                // makes when it hands over to `$EDITOR`. Deliberately awaited
                // inline rather than spawned: two things cannot own one
                // terminal, and there is nothing to draw while it is not ours.
                deploy::DeployAction::RunInteractive { step, command, cwd } => {
                    // Erase the band while the terminal is still ours to erase
                    // cleanly, so the child's output starts below the session
                    // instead of printed over the composer. Coming back is a
                    // rebuild, never a `clear()` -- see `reattach_terminal`.
                    terminal.clear()?;
                    restore_terminal(modes)?;
                    crate::login::log_to_covexcode(&format!("Handing the terminal to `{}`", command.program));

                    let output = deploy::runner::run_interactive(&command, &cwd).await;

                    *terminal = reattach_terminal(modes)?;
                    app.handle_deploy_event(deploy::DeployEvent::Finished { step, output });
                }

                // The one deployment side effect small enough to do inline:
                // a single append, with nothing to stream and nothing to wait
                // for. It lives here rather than in `App` for the same reason
                // `pending_usage` does -- `App`'s tests must not write to a
                // real `$HOME`.
                deploy::DeployAction::Record(entry) => deploy::history::record(&entry),
            }
        }

        // `/login` needs the real terminal the same way a vendor CLI login
        // does: print progress, open the browser, poll until Authorize.
        //
        // The same handoff as the one above, in the same two steps and for the
        // same reasons: erase the band while it is still ours to erase, then
        // rebuild rather than clear. See `reattach_terminal` for what clearing
        // on the way back actually costs.
        if app.login_request {
            app.login_request = false;
            terminal.clear()?;
            restore_terminal(modes)?;
            let result = match login::login().await {
                Ok(()) => Ok(()),
                Err(e) => Err(e.to_string()),
            };
            *terminal = reattach_terminal(modes)?;
            app.finish_login(result);
        }

        // `/event` is a short HTTP call to the managed proxy (status) or its
        // +2M request route. It keeps the TUI up: unlike the login browser
        // handoff, nothing else needs the terminal.
        if let Some(request) = app.event_request.take() {
            let endpoint = app.config.llm.endpoint.clone();
            let api_key = app.config.llm.api_key.clone();
            let result = crate::event_allowance::run(request, &endpoint, &api_key).await;
            app.finish_event(result);
        }

        // The only place `finish_stream`/`fail_stream`/`cancel`'s queued
        // usage actually reaches disk -- see `App::pending_usage`'s doc
        // comment on why `app.rs` itself never writes this directly. Catches
        // both this loop's own draining above and anything `handle_key`
        // queued earlier this same iteration (a cancel via Esc).
        for (tokens, model) in app.pending_usage.drain(..) {
            usage::record_turn(tokens, &model);
        }
        // Same reasoning, same place: `App` marks the quota dirty, this loop is
        // the only thing that writes it.
        if app.quota_dirty {
            app.quota.save();
            app.quota_dirty = false;
        }
        // The engine records its own conversation (see
        // `HeadlessSession::persist`); App's transcript is not written twice.
        // `/new` and a resumed recording still have to reach the engine,
        // though, or the next prompt would carry the conversation the user
        // just replaced.
        let resume_recording = app.pending_resume.take();
        let reset_log = app.session_reset;
        app.session_reset = false;
        if let Some(path) = resume_recording {
            let messages = session::load_chat(&path);
            if messages.is_empty() {
                core.reset(app);
                app.note(
                    "That recording is empty or unreadable; the engine conversation was reset \
                     instead."
                        .to_string(),
                );
            } else {
                core.restore(app, messages);
            }
        } else if reset_log {
            core.reset(app);
        }
        // Same reasoning again: `App` marks the plan dirty, this loop writes
        // it. A failed write is reported rather than swallowed -- the whole
        // value of an approved plan is that it is on disk, so silently not
        // being there is the one outcome the user must not be left guessing at.
        if app.plan_dirty {
            app.plan_dirty = false;
            if let Some(plan) = &app.active_plan {
                if let Err(e) = plan.save() {
                    app.note_plan_save_failure(&e);
                }
            }
        }

        // `/rollback`: the engine owns the journal, so ask it for the undo
        // plan and show the same confirmation dialog App's own journal would
        // produce. The request is answered on a later tick, after the user
        // confirms.
        if let Some(target) = app.core_rollback_query.take() {
            match core.list_changes().await {
                Some(changes) => app.show_core_rollback(
                    (target > 0).then_some(target),
                    changes.changes,
                    changes.shell_warning,
                ),
                None => app.note(
                    "The engine session is gone; the undo plan is unavailable.".to_string(),
                ),
            }
        }

        // `/diff`: the engine's journal is where the before-content lives, so
        // fetch its plan and hand it to the same renderer App's own journal
        // uses.
        if std::mem::take(&mut app.core_diff_query) {
            match core.change_steps().await {
                Some(steps) => app.show_core_diff(steps),
                None => app.note("The engine session is gone; /diff is unavailable.".to_string()),
            }
        }

        // `/rollback`, once the user has said yes to it. Here rather than in
        // `App` for the same reason the plan file and the usage log are:
        // `App` performs no I/O, which is what lets its tests run without a
        // disk.
        if app.rollback_request.take().is_some() {
            let target_turn = app.pending_rollback_query.take();
            match core.rollback(target_turn).await {
                Some(response) => app.finish_core_rollback(response.summary, target_turn),
                None => app.note("The engine session is gone; nothing was rolled back.".to_string()),
            }
        }

        // A provider/model switch or completed login must reach the running
        // engine before the prompt fired this tick, or that prompt would go
        // to the endpoint the engine was started with.
        if app.config_dirty {
            app.config_dirty = false;
            let _ = core.update_config(app.config.clone()).await;
        }
        core.fire(app);

        if app.should_exit {
            break;
        }
    }

    Ok(())
}

/// Offer the newer release, and install it if asked to. `true` means the
/// process should stop here rather than carry on into the app.
///
/// Defaults to no. An update prompt is not the thing anyone opened the
/// terminal for, so a stray Enter must let them get on with what they were
/// doing rather than start replacing the binary underneath them.
async fn offer_upgrade(latest: &str) -> bool {
    use std::io::{IsTerminal, Write};

    // Nothing to prompt with. A piped or redirected stdin means a script, a
    // CI job or an editor integration -- all of which would hang forever on a
    // question nobody is there to answer.
    if !io::stdin().is_terminal() {
        return false;
    }

    println!();
    println!("↑ covexcode {latest} is available (you have {VERSION}).");
    print!("   Install it now? [y/N] ");
    let _ = io::stdout().flush();

    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        println!("   Skipped. Run `covexcode --upgrade` whenever you want it.");
        println!();
        return false;
    }

    // Said before the installer starts, not left to be discovered. On Unix
    // it writes to /usr/local/bin via `sudo`, so a password prompt is about
    // to appear -- and an unexplained "Password:" mid-startup reads as a
    // hang. On Windows there is no sudo; say where the binary actually goes.
    println!();
    if cfg!(windows) {
        println!("   Installing under %LOCALAPPDATA%\\Programs\\covexcode…");
    } else {
        println!("   Installing to /usr/local/bin — sudo may ask for your password.");
    }
    println!();

    let outcome = upgrade::run(true).await;

    // Whatever happened, hand back a usable terminal.
    //
    // `sudo` switches off echo and canonical mode to read a password. If it is
    // interrupted mid-read -- Ctrl-C, a wrong password, the user giving up --
    // those settings can be left as they are, and the shell that follows has
    // no line editing, no working backspace and no working Ctrl-C. The
    // symptom is a terminal that looks frozen while echoing `^M` and `^C`,
    // and it outlives this process, which makes it far worse than the failed
    // upgrade that caused it.
    restore_cooked_mode();

    if let Err(e) = outcome {
        // Not fatal: the install failed, but the build already here still
        // runs, and refusing to start it would turn a missed update into an
        // unusable tool.
        eprintln!("✗ Upgrade failed: {e}");
        eprintln!("   Carrying on with {VERSION}.");
        eprintln!();
        return false;
    }
    println!();
    println!("✓ Updated to {latest}. Start covexcode again to use it.");
    true
}

/// Put the terminal back into ordinary line-editing mode.
///
/// Belt and braces, and both are needed. `disable_raw_mode` undoes anything
/// crossterm itself put in place and is a no-op otherwise; `stty sane` undoes
/// what a *child process* left behind, which crossterm knows nothing about and
/// cannot restore, because it never saved those settings in the first place.
///
/// Every failure is ignored: this runs on the path where something has already
/// gone wrong, and a terminal that could not be reset is not a reason to also
/// refuse to start.
fn restore_cooked_mode() {
    let _ = disable_raw_mode();

    #[cfg(unix)]
    {
        use std::process::{Command, Stdio};
        // `sane` rather than a saved-and-restored termios: this is recovering
        // from another program's mess, so there is no earlier state of ours
        // worth returning to -- only a known-good one.
        let _ = Command::new("stty")
            .arg("sane")
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn print_help() {
    println!(
        "covexcode {VERSION}
Terminal UI for an OpenAI-compatible LLM endpoint.

USAGE:
    covexcode [FLAGS]
    covexcode login
    covexcode logout

FLAGS:
    -V, --version    Print version and exit
    -h, --help       Print this help and exit
    -u, --upgrade    Reinstall the latest release, whether or not the version
                       number changed. Starting covexcode already offers an
                       upgrade when there is a newer release, so reaching for
                       this by hand means \"reinstall regardless\".
    -f, --force      Accepted and now redundant: --upgrade always forces.
    -p, --plan       Start in plan mode: the model researches and proposes a
                       plan, and cannot write, edit, or run anything that
                       changes the project until you approve one. Toggle it
                       any time with /plan.
    -r, --resume     Pick up this directory's most recent session where it
                       left off. Sessions are recorded as you work, under
                       ~/.covexcode/sessions/. Also available mid-session
                       as /resume.


COMMANDS:
    login            Sign in with Google in the browser, then open the TUI.
                       Writes llm.covexcode.com credentials to ~/.covexcode/config.toml
                       — the IDE reads the same file.
    logout           Clear the local account session (and promo proxy key if
                       pointed at llm.covexcode.com).
    secrets          List, set or remove per-project environment secrets that
                       deploy_backend attaches to the server. Values are read
                       without echo and never printed:
                         covexcode secrets set STRIPE_KEY
                         covexcode secrets list
                         covexcode secrets remove STRIPE_KEY

CONFIG (environment overrides ~/.covexcode/config.toml):
    COVEXCODE_ENDPOINT  Base URL, e.g. https://llm.covexcode.com/v1
    BOXCODE_ENDPOINT    Legacy alias for COVEXCODE_ENDPOINT
    COVEXCODE_MODEL     Model name
    BOXCODE_MODEL       Legacy alias for COVEXCODE_MODEL
    COVEXCODE_API_KEY   Bearer token
    BOXCODE_API_KEY     Legacy alias for COVEXCODE_API_KEY
    COVEXCODE_AUTH_URL  Website for device login (default https://covexcode.com)

TOOLS (read_file, write_file, run_command; writes and commands need your
       approval each time -- see the [tools] table in config.toml):
    COVEXCODE_WORKSPACE     Directory these operate in (default: cwd)
    COVEXCODE_TOOLS_ENABLED Set to 0 to send no tool schema at all
    COVEXCODE_TOOLS_APPROVAL Set to 0 to stop asking before each write/command.
                              For scripted testing only -- it hands the model
                              unattended file and shell access.
                              See the [tools] table in config.toml for
                              auto_approve_read_only, command_timeout_secs,
                              max_output_bytes, max_steps.

UPGRADE:
    Starting covexcode checks for a newer release on every launch and offers
    to install it. It answers no by default, gives up after two seconds, and
    says nothing at all when it cannot reach the network.

    COVEXCODE_UPGRADE_URL_BASE
                          Fetch the installer (and version via Cargo.toml)
                          from a fork or internal mirror instead of github.com.
                          When unset, the version check uses the latest GitHub
                          release tag — the same source install.sh downloads.
    COVEXCODE_NO_UPDATE_CHECK
                          Set to anything to skip the startup check. Same as
                          check_on_start = false in the [update] table.

COMMANDS (type in the input box, press Enter):
    /login                Sign in with Google in the browser (or show status
                            if this machine is already linked)
    /logout               Clear the local covexcode.com session and promo key
    /exit                 Leave covexcode
    /provider             Pick a provider + model + API key, saved to config.toml
    /model                Pick a model for the currently configured provider
    /new                  Forget the conversation and start fresh
    /usage                What today cost, in tokens and money, plus history
    /quota                What is left of today's budget, and your own limits
    /quota set <what> <n> Set your own limit: requests, tokens or usd
    /quota clear          Remove your own limits
    /quota override       Keep working past today's limit
    /quota reset          Cancel an override
    /doctor               Check this install's health
    /help                 List every slash command

DEPLOYMENT (ask the model, e.g. 'deploy this to Vercel'; see [deploy] in
            config.toml):
    Not a slash command -- a deployment needs a provider and a target to mean
    anything, and asking carries both. Uses the provider's own CLI
    (`vercel` / `netlify`) and offers to install it if it is missing, never
    without asking. Signing in hands the terminal to the provider's own
    browser login; no secret is typed into this app. Environment-variable
    values and tokens are never logged, shown, or written to
    ~/.covexcode/deployments.jsonl.

DAILY LIMITS (optional, off by default -- every limit is 0 = no limit, so this
              only counts until you set one. See [quota] in config.toml):
    COVEXCODE_QUOTA_ENABLED         Set to 0 to disable counting entirely
    COVEXCODE_MAX_REQUESTS_PER_DAY  Requests before prompts are refused
    COVEXCODE_MAX_TOKENS_PER_DAY    Prompt + completion tokens per UTC day
    COVEXCODE_MAX_USD_PER_DAY       Spend per UTC day; needs [quota.pricing]
                                    entries for the models you use, or cost
                                    cannot be computed and reads as unpriced

KEYS:
    Enter                 Send prompt
    Alt/Shift-Enter       New line
    Esc                   Cancel request
    Ctrl-C                Exit (press twice)
    /exit                 Leave covexcode"
    );
}

/// The height of the inline viewport.
///
/// At module level because the terminal is now built in two places: at startup,
/// and again whenever something else has owned the terminal and the TUI takes it
/// back (see `reattach_terminal`).
///
/// An inline viewport owns only the bottom strip; everything above it is ordinary
/// terminal output. `VIEWPORT_ROWS` is fixed because ratatui takes the inline
/// height at construction -- which is workable precisely because the approval
/// prompt scrolls inside its own box rather than growing.
const VIEWPORT_ROWS: u16 = 12;

/// What the app has to undo when it stops owning the terminal: whether the kitty
/// keyboard protocol was pushed, and whether the alternate screen was entered.
///
/// Shared behind a lock rather than copied into the panic hook because both
/// values are re-derived when the TUI takes the terminal back after a login, and
/// the hook -- installed once, at startup -- is still the thing that runs if the
/// app panics an hour later. A hook holding the startup values would leave a
/// terminal in raw mode, or on the alternate screen, which is precisely the
/// failure it exists to prevent.
#[derive(Clone)]
struct TerminalModes(Arc<Mutex<(bool, bool)>>);

impl TerminalModes {
    fn new(enhanced: bool, alternate_screen: bool) -> Self {
        Self(Arc::new(Mutex::new((enhanced, alternate_screen))))
    }

    /// `(enhanced, alternate_screen)`.
    fn get(&self) -> (bool, bool) {
        // A poisoned lock still holds two bools, and refusing to restore the
        // terminal over that would be worse than trusting them.
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, enhanced: bool, alternate_screen: bool) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = (enhanced, alternate_screen);
    }
}

/// Build the terminal the TUI draws into: the inline viewport where the terminal
/// will say where its cursor is, the full screen where it will not.
///
/// Setting up an inline viewport asks the terminal for its cursor position and
/// waits for the answer. Practically every terminal replies -- it is a far older
/// and better-supported query than the OSC background one that had to be removed
/// for hanging -- but "practically every" is not "every", and a terminal that
/// stays silent must not leave the app unable to start, or unable to come back
/// from a login. So: fall back to the full screen. That loses the scrollback this
/// whole design exists to provide, which is worth saying out loud rather than
/// failing silently, but it does work.
fn open_terminal(
    modes: &TerminalModes,
) -> Result<Terminal<CrosstermBackend<io::Stdout>>, Box<dyn Error>> {
    match Terminal::with_options(
        CrosstermBackend::new(io::stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(VIEWPORT_ROWS),
        },
    ) {
        Ok(terminal) => Ok(terminal),
        Err(e) => {
            eprintln!(
                "Note: this terminal did not report its cursor position ({e}), so session \
                 history will not go to its scrollback."
            );
            crossterm::execute!(io::stdout(), EnterAlternateScreen)?;
            let (enhanced, _) = modes.get();
            modes.set(enhanced, true);
            Ok(Terminal::new(CrosstermBackend::new(io::stdout()))?)
        }
    }
}

/// Take the terminal back after something else owned it -- a browser login, a
/// vendor's own sign-in CLI -- and hand back a `Terminal` that knows where its
/// viewport actually is.
///
/// This is why the handoff rebuilds instead of calling `clear()`, which is what
/// it used to do. An inline viewport is a strip at a row ratatui remembers, and
/// it only ever refreshes that row at construction, on `resize()` and in
/// `insert_before()`. Once foreign output has scrolled the terminal that
/// remembered row is simply wrong, so `clear()` erases a band that is not where
/// the UI is -- after which the two disagree for the rest of the session: a
/// second composer frame, a footer part-way up the screen, and no way back,
/// because the viewport rect has no public setter. A new `Terminal` asks the
/// terminal where the cursor is, which is the ground truth `clear()` cannot
/// recover.
fn reattach_terminal(
    modes: &TerminalModes,
) -> Result<Terminal<CrosstermBackend<io::Stdout>>, Box<dyn Error>> {
    let (_, alternate_screen) = modes.get();
    modes.set(setup_terminal()?, alternate_screen);
    // Before asking the terminal anything: whatever was typed at the browser
    // while nothing was reading this one is still in the tty buffer, and a stray
    // escape sequence arriving mid-query can be taken for the query's answer.
    drain_pending_input();
    open_terminal(modes)
}

/// Throw away input that arrived while the TUI was not reading the terminal.
///
/// Keys typed at a browser tab, a line nobody meant to send: none of it was
/// meant for the composer, and letting it replay the moment the app comes back
/// looks like the app typing on its own.
fn drain_pending_input() {
    while event::poll(Duration::ZERO).unwrap_or(false) {
        if event::read().is_err() {
            break;
        }
    }
}

/// Returns true if the kitty keyboard protocol was enabled (so it can be popped later).
fn setup_terminal() -> Result<bool, Box<dyn Error>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // Deliberately no alternate screen. That buffer has no scrollback of its
    // own, so everything the session had ever printed became unreachable the
    // moment it left the viewport -- and vanished entirely on exit. Staying on
    // the normal buffer hands the history to the terminal, where the wheel,
    // text selection and the terminal's own search already work.
    //
    // Bracketed paste is turned on only on Unix, where crossterm parses the
    // `\x1b[200~`…`\x1b[201~` wrapper into an `Event::Paste`. Its Windows
    // backend has no such parser (it reads `INPUT_RECORD`s, not raw VT), so
    // enabling it there only makes the terminal wrap every paste in a
    // sequence that leaks into the input as a stray `Esc` — which dismisses
    // an open overlay like the API-key prompt — followed by literal `[200~` /
    // `[201~` characters. Left off, a Windows paste arrives as ordinary `Char`
    // key events, which the text fields already accept one character at a
    // time.
    #[cfg(unix)]
    crossterm::execute!(stdout, EnableBracketedPaste)?;

    // Optional: lets terminals that support it distinguish Shift/Ctrl-Enter.
    let enhanced = supports_keyboard_enhancement().unwrap_or(false);
    if enhanced {
        crossterm::execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    Ok(enhanced)
}

fn restore_terminal(modes: &TerminalModes) -> Result<(), Box<dyn Error>> {
    let (enhanced, alternate_screen) = modes.get();
    let mut stdout = io::stdout();
    if enhanced {
        let _ = crossterm::execute!(stdout, PopKeyboardEnhancementFlags);
    }
    #[cfg(unix)]
    crossterm::execute!(stdout, DisableBracketedPaste)?;
    if alternate_screen {
        crossterm::execute!(stdout, LeaveAlternateScreen)?;
    }
    disable_raw_mode()?;
    Ok(())
}

/// Without this a panic leaves the terminal in raw mode, with the backtrace
/// invisible -- and on the alternate screen too, when that fallback is in use.
fn install_panic_hook(modes: TerminalModes) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = restore_terminal(&modes);
        default_hook(info);
    }));
}

/// `covexcode secrets list|set NAME|remove NAME` — the only surface that reads
/// or writes a secret value. The value comes from the terminal, never argv, so
/// it stays out of shell history and `ps`; listing prints names only.
fn run_secrets(args: &[String]) -> Result<(), String> {
    let project =
        std::env::current_dir().map_err(|e| format!("could not read the current directory: {e}"))?;
    let command = args.first().map(String::as_str).unwrap_or("list");
    match command {
        "list" => {
            let names = secrets::list(&project)?;
            println!("Secrets for {}", project.display());
            if names.is_empty() {
                println!("  (none)");
            } else {
                for name in names {
                    println!("  {name}");
                }
            }
            Ok(())
        }
        "set" => {
            let name = args
                .get(1)
                .ok_or_else(|| "usage: covexcode secrets set NAME".to_string())?;
            secrets::validate_key(name)?;
            let value = read_secret(&format!("Value for {name} (not echoed): "))?;
            secrets::set(&project, name, &value)?;
            println!("\u{2713} set {name}");
            Ok(())
        }
        "remove" | "rm" | "unset" => {
            let name = args
                .get(1)
                .ok_or_else(|| "usage: covexcode secrets remove NAME".to_string())?;
            if secrets::remove(&project, name)? {
                println!("\u{2713} removed {name}");
            } else {
                println!("No secret named {name}.");
            }
            Ok(())
        }
        "help" | "-h" | "--help" => {
            println!("Usage: covexcode secrets <list|set NAME|remove NAME>");
            Ok(())
        }
        other => Err(format!(
            "unknown secrets command '{other}'\n\nUsage: covexcode secrets <list|set NAME|remove NAME>"
        )),
    }
}

/// Read a value without echoing it. Piped input is read as a line so this can
/// be scripted; an interactive terminal gets raw mode and shows nothing.
fn read_secret(prompt: &str) -> Result<String, String> {
    use std::io::{IsTerminal, Read, Write};
    eprint!("{prompt}");
    std::io::stderr().flush().ok();
    if !std::io::stdin().is_terminal() {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| format!("could not read the secret from stdin: {e}"))?;
        return Ok(text.trim_end_matches(['\r', '\n']).to_string());
    }
    crossterm::terminal::enable_raw_mode()
        .map_err(|e| format!("could not read the secret: {e}"))?;
    let mut value = String::new();
    let result = loop {
        match crossterm::event::read() {
            Ok(crossterm::event::Event::Key(key)) => match key.code {
                crossterm::event::KeyCode::Enter => break Ok(()),
                crossterm::event::KeyCode::Char('c')
                    if key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                {
                    break Err("cancelled".to_string())
                }
                crossterm::event::KeyCode::Backspace => {
                    value.pop();
                }
                crossterm::event::KeyCode::Char(c) => value.push(c),
                _ => {}
            },
            Ok(_) => {}
            Err(e) => break Err(format!("could not read the secret: {e}")),
        }
    };
    let _ = crossterm::terminal::disable_raw_mode();
    eprintln!();
    result.map(|_| value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ratatui 0.26 sizes a `Buffer` with `Rect::area()`, a u16 that saturates
    /// at 65_535 cells, while a widget indexes the full requested area. A
    /// 1,000-line flush at 80 columns is 80,000 cells -- the shape that
    /// panicked in the field with "len is 65535 but the index is 65535".
    #[test]
    fn a_tall_scrollback_flush_stays_inside_ratatuis_buffer_limit() {
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Inline(12),
            },
        )
        .expect("terminal");
        let lines = (0..1_000)
            .map(|i| ratatui::text::Line::from(format!("line {i}")))
            .collect();
        insert_scrollback_lines(&mut terminal, 80, lines).expect("flush");
    }

    #[test]
    fn scrollback_chunks_never_exceed_the_ratatui_buffer_limit() {
        for width in [1u16, 2, 80, 200, 1_000, 65_535] {
            let rows = scrollback_chunk_rows(width);
            assert!(rows >= 1);
            assert!(
                rows * width.max(1) as usize <= u16::MAX as usize,
                "width {width} produced {rows} rows"
            );
        }
    }

    /// The conversation has to be gone, not one scroll away. `[2J` alone
    /// clears the visible screen and leaves the whole session in the
    /// scrollback, which is the complaint this exists to answer.
    #[test]
    fn clearing_erases_the_scrollback_not_just_the_screen() {
        let sequence = String::from_utf8(CLEAR_SCROLLBACK.to_vec()).expect("ascii");
        assert!(
            sequence.contains("\u{1b}[3J"),
            "missing the saved-lines erase: {sequence:?}"
        );
        assert!(
            sequence.contains("\u{1b}[2J"),
            "missing the screen erase: {sequence:?}"
        );
        assert!(
            sequence.contains("\u{1b}[H"),
            "missing the cursor home: {sequence:?}"
        );
    }

    /// Every case where wiping the screen would cost more than it is worth.
    #[test]
    fn nothing_is_wiped_when_something_is_worth_keeping() {
        let on = config::UiConfig::default();
        let off = config::UiConfig {
            clear_on_exit: false,
            ..Default::default()
        };

        // The ordinary quit.
        assert!(should_clear_on_exit(&on, false, true));

        // A failure: the error is printed right after, and must survive.
        assert!(!should_clear_on_exit(&on, false, false));

        // The alternate-screen fallback already restored the terminal; this
        // would wipe what was there before covexcode started.
        assert!(!should_clear_on_exit(&on, true, true));

        // And the setting is the last word.
        assert!(!should_clear_on_exit(&off, false, true));
    }

    /// The default is on, which is the whole point -- and it is the kind of
    /// default that is easy to flip by accident when the struct grows.
    #[test]
    fn clearing_on_exit_is_the_default() {
        assert!(config::UiConfig::default().clear_on_exit);
        assert!(config::Config::default().ui.clear_on_exit);
    }

    /// `restore_cooked_mode` runs on the failure path, where something has
    /// already gone wrong, and it runs in CI and under `cargo test` where
    /// stdin is a pipe rather than a terminal. It must therefore never block,
    /// never panic, and never care that `stty` failed -- a terminal that could
    /// not be reset is not a reason to also refuse to start.
    ///
    /// The repair itself is a terminal side effect and is verified against a
    /// real pty rather than here: an interrupted `sudo` password read clears
    /// ECHO, ICANON and ISIG (which is precisely "Enter, backspace and Ctrl-C
    /// stop working"), and `stty sane` restores all three.
    #[test]
    fn restoring_the_terminal_is_safe_when_there_is_no_terminal() {
        restore_cooked_mode();
        // Twice, because the failure path can reach it more than once.
        restore_cooked_mode();
    }

    /// `/pull`'s relaunch passes the chosen project via `override_root` --
    /// this has to win over `config.tools.workspace`, or a developer who
    /// customized that setting away from the default "." would find `/pull`
    /// silently landing back in their configured directory instead of the
    /// one they picked.
    #[test]
    fn a_pull_relaunch_overrides_the_configured_workspace() {
        let configured = tempfile::tempdir().expect("temp dir");
        let picked = tempfile::tempdir().expect("temp dir");

        let mut config = Config::default();
        config.tools.workspace = configured.path().display().to_string();

        let (ws, _status) = open_workspace(&config, Some(&picked.path().display().to_string()));
        let ws = ws.expect("workspace should open");
        assert_eq!(
            ws.root(),
            picked.path().canonicalize().expect("canonicalize")
        );
    }

    /// No override at all (an ordinary launch, not a `/pull` relaunch) still
    /// falls back to whatever the config says, exactly as before this
    /// override existed.
    #[test]
    fn no_override_falls_back_to_the_configured_workspace() {
        let configured = tempfile::tempdir().expect("temp dir");
        let mut config = Config::default();
        config.tools.workspace = configured.path().display().to_string();

        let (ws, _status) = open_workspace(&config, None);
        let ws = ws.expect("workspace should open");
        assert_eq!(
            ws.root(),
            configured.path().canonicalize().expect("canonicalize")
        );
    }
}
