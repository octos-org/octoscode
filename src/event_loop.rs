use std::io;
#[cfg(all(unix, not(test)))]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(not(test))]
use crossterm::{
    cursor::Show,
    event::{DisableBracketedPaste, DisableFocusChange},
    terminal::disable_raw_mode,
};
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableBracketedPaste, EnableFocusChange, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
        MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
        enable_raw_mode,
    },
};
use eyre::Result;
use octos_ui_protocol::app_ui::AppUiEvent;
use ratatui::backend::{Backend, CrosstermBackend};

use crate::{
    app,
    cli::Cli,
    client_event::ClientEvent,
    insert_history::insert_history_lines_with_size,
    menu::preview_layout,
    model::{AppState, AppUiCommand, ApprovalModalAction, FocusPane},
    store::Store,
    theme::Palette,
    transport::{AppUiBackend, build_backend},
    tui_terminal::Terminal as InlineTerminal,
    viewport::ScrollbackTracker,
};

/// Poll timeout while idle. Short enough that input stays responsive; we redraw
/// on change (see `draw_dirty`), not on this tick, so this does not cause the
/// 40×/sec repaint that wiped selections in the old alt-screen model.
/// Active streaming / animation poll timeout (~60fps) for butter-smooth TUI motion.
const ACTIVE_EVENT_POLL_INTERVAL: Duration = Duration::from_millis(16);
/// Idle poll cadence when no turn is active (wakes immediately on keystrokes,
/// zero redraws while idle).
const UI_EVENT_POLL_INTERVAL: Duration = Duration::from_millis(40);
const INITIAL_CAPABILITIES_HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(1500);
const INITIAL_CAPABILITIES_HANDSHAKE_POLL: Duration = Duration::from_millis(10);
/// Redraw cadence while a turn is active, so the spinner/status animates smoothly
/// without fixed-rate repaints when idle.
const ANIMATION_INTERVAL: Duration = Duration::from_millis(80);
/// Leader-key chord timeout (`Ctrl+X` followed by a letter).
const LEADER_CHORD_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_BACKEND_EVENTS_PER_TICK: usize = 512;
/// Cap on queued terminal input events handled per frame. High enough that a
/// momentum-scroll burst coalesces into one repaint, low enough that a
/// pathological event stream cannot starve rendering.
const MAX_INPUT_EVENTS_PER_TICK: usize = 64;

/// Which screen model the terminal is currently in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderMode {
    /// Inline viewport at the bottom + normal scrollback above (the chat flow:
    /// native select / scroll / copy work here with no mode key).
    Inline,
    /// Full-screen alternate buffer for a transient overlay (inspector,
    /// onboarding wizard, detail modals) — matches codex's alt-screen overlays.
    AltScreen,
}

/// Whether a SIGTSTP/SIGCONT cycle ran since the event loop last serviced one.
/// Set by async-signal-safe flag handlers registered via `signal_hook::flag`
/// (atomic store only — no allocation, no locks, per the POSIX signal-handler
/// contract) and polled by the main loop, which performs the real teardown /
/// recovery on the loop thread where terminal I/O is safe.
///
/// Pure state, kept out of `run()` so unit tests can drive the same
/// flag-and-reset flow without a real terminal or real signals.
#[cfg(all(unix, not(test)))]
struct SuspendFlags {
    tstp: Arc<AtomicBool>,
    cont: Arc<AtomicBool>,
}

#[cfg(all(unix, not(test)))]
impl SuspendFlags {
    /// Register the SIGTSTP + SIGCONT flag handlers via `signal_hook::flag`.
    /// The handlers only flip atomics; everything else (terminal teardown,
    /// mode replay, repaint) happens on the event-loop thread.
    fn install() -> Result<Self> {
        let tstp = Arc::new(AtomicBool::new(false));
        let cont = Arc::new(AtomicBool::new(false));
        signal_hook::flag::register(signal_hook::consts::signal::SIGTSTP, Arc::clone(&tstp))?;
        signal_hook::flag::register(signal_hook::consts::signal::SIGCONT, Arc::clone(&cont))?;
        Ok(Self { tstp, cont })
    }

    /// Returns true exactly once per observed SIGTSTP.
    fn take_tstp(&self) -> bool {
        self.tstp.swap(false, Ordering::SeqCst)
    }

    /// Returns true exactly once per observed SIGCONT.
    fn take_cont(&self) -> bool {
        self.cont.swap(false, Ordering::SeqCst)
    }
}

/// The kitty keyboard protocol's "disambiguate escape codes" level. The
/// legacy encoding folds Shift+Enter into a bare Enter, so the composer's
/// Shift+Enter newline (`handle_key`) only fired in terminals that report the
/// modifier unasked. Terminals that answer the protocol query (Ghostty, kitty,
/// WezTerm, the Makepad terminal) get this level for the TUI's lifetime;
/// others (Terminal.app, tmux without passthrough) stay legacy and keep Ctrl+J
/// and Alt+Enter. `OCTOSCODE_LEGACY_KEYBOARD=1` opts out.
const KEYBOARD_ENHANCEMENT: KeyboardEnhancementFlags =
    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;

/// Set once at startup when the terminal supports the protocol and the person
/// did not opt out: suspend and local-shell hand-offs pop the flags, and this
/// says whether to push them again on the way back.
static KEYBOARD_ENHANCEMENT_WANTED: AtomicBool = AtomicBool::new(false);

/// Whether the active screen's flags are pushed right now. Screen switches
/// pop the old screen before pushing the new one: kitty keeps independent
/// stacks for the main and alternate screens. The panic hook has no guard.
static KEYBOARD_ENHANCEMENT_PUSHED: AtomicBool = AtomicBool::new(false);

fn keyboard_enhancement_supported() -> bool {
    let opted_out = std::env::var_os("OCTOSCODE_LEGACY_KEYBOARD")
        .map(|value| !value.is_empty() && value != "0")
        .unwrap_or(false);
    !opted_out && crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false)
}

fn push_keyboard_enhancement<W: io::Write>(
    out: &mut W,
    wanted: &AtomicBool,
    pushed: &AtomicBool,
) -> io::Result<()> {
    if !wanted.load(Ordering::Acquire) || pushed.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    execute!(out, PushKeyboardEnhancementFlags(KEYBOARD_ENHANCEMENT))
        .inspect_err(|_| pushed.store(false, Ordering::Release))
}

fn pop_keyboard_enhancement<W: io::Write>(out: &mut W, pushed: &AtomicBool) {
    if pushed.swap(false, Ordering::AcqRel) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
}

/// Push the flags again after a hand-off, if the session uses them.
fn resume_keyboard_enhancement<W: io::Write>(out: &mut W) -> io::Result<()> {
    push_keyboard_enhancement(
        out,
        &KEYBOARD_ENHANCEMENT_WANTED,
        &KEYBOARD_ENHANCEMENT_PUSHED,
    )
}

/// Pop the flags if they are pushed. Every path that gives the terminal back
/// (exit, panic, suspend, local shell) calls this before leaving raw mode.
pub fn release_keyboard_enhancement<W: io::Write>(out: &mut W) {
    pop_keyboard_enhancement(out, &KEYBOARD_ENHANCEMENT_PUSHED);
}

fn switch_screen_with_keyboard_enhancement<W: io::Write>(
    out: &mut W,
    mode: RenderMode,
    wanted: &AtomicBool,
    pushed: &AtomicBool,
) -> io::Result<()> {
    // A push belongs to the screen on which it was emitted. Retire that push
    // before switching, then enable enhanced input on the newly active screen.
    pop_keyboard_enhancement(out, pushed);
    match mode {
        RenderMode::Inline => execute!(out, LeaveAlternateScreen)?,
        RenderMode::AltScreen => execute!(out, EnterAlternateScreen)?,
    }
    push_keyboard_enhancement(out, wanted, pushed)
}

/// Bring the terminal back to a sane interactive state WITHOUT unwinding, so
/// the shell is usable while we are stopped by SIGTSTP (OUTER_LOOP_REVIEW
/// #10.1). This is the teardown half of `TerminalGuard::drop`, minus the
/// viewport clearing (a suspend must not erase the live screen — the resume
/// path repaints it) and minus raw-mode handling (the caller drives that).
///
/// Must run on the event-loop thread: it allocates and locks (crossterm
/// `execute!` on a `BufWriter`-adjacent stdout), so it is NOT
/// async-signal-safe and can never live in a signal handler.
#[cfg(all(unix, not(test)))]
fn restore_terminal_for_suspend(guard: &mut TerminalGuard) {
    let mut stdout = io::stdout();
    if guard.mouse_captured {
        let _ = execute!(stdout, DisableMouseCapture);
        guard.mouse_captured = false;
    }
    release_keyboard_enhancement(&mut stdout);
    if guard.mode == RenderMode::AltScreen {
        let _ = execute!(stdout, LeaveAlternateScreen);
        guard.mode = RenderMode::Inline;
        // The alt-screen overlay owned the whole screen; the inline viewport
        // we return to needs a full relayout after resume.
        guard.saved_inline_viewport = None;
        guard.saved_visible_history_extent = None;
        guard.saved_inline_screen_size = None;
    }
    let _ = std::io::Write::write_all(
        &mut stdout,
        crate::terminal_proto::CursorShape::Default
            .decscusr_sequence()
            .as_bytes(),
    );
    let _ = disable_raw_mode();
    let _ = execute!(stdout, DisableBracketedPaste, DisableFocusChange, Show);
    let _ = io::Write::flush(&mut stdout);
}

/// Apply the platform default stop action for SIGTSTP so the process genuinely
/// suspends (OUTER_LOOP_REVIEW #10.1). A plain raise would only run our flag
/// handler again. Unregistering that handler is also incorrect: signal-hook
/// deliberately leaves the installed OS handler in place after the last action
/// is removed, effectively ignoring later SIGTSTP signals. Its documented TUI
/// pattern is `emulate_default_handler`, which maps a stop-class signal to an
/// uncatchable SIGSTOP while leaving our flag registration intact for every
/// later Ctrl+Z cycle.
///
/// All steps run on the event-loop thread between frames — no
/// async-signal-safety constraints apply.
#[cfg(all(unix, not(test)))]
fn self_suspend() -> Result<()> {
    // Returns only after `fg` delivers SIGCONT. signal-hook uses SIGSTOP for a
    // stop-class default action, so the registered SIGTSTP callback needs no
    // unregister/re-register dance and remains valid for subsequent cycles.
    signal_hook::low_level::emulate_default_handler(signal_hook::consts::signal::SIGTSTP)?;
    Ok(())
}

/// Re-enter the TUI's terminal state after `fg` (OUTER_LOOP_REVIEW #10.1):
/// the shell reset the terminal modes while we were stopped, so re-enable raw
/// mode, replay the startup modes, restore mouse capture per the CURRENT
/// policy (`app::wants_mouse_capture`, consulted by the next `draw`), and
/// force a full repaint so no stale/half-drawn frame survives.
#[cfg(all(unix, not(test)))]
fn resume_after_sigcont<B>(
    guard: &mut TerminalGuard,
    terminal: &mut InlineTerminal<B>,
    scrollback: &mut ScrollbackTracker,
    store: &Store,
) -> Result<()>
where
    B: Backend + io::Write,
{
    let mut stdout = io::stdout();
    enable_raw_mode()?;
    execute!(stdout, EnableBracketedPaste, EnableFocusChange)?;
    resume_keyboard_enhancement(&mut stdout)?;
    if app::wants_mouse_capture(&store.state) {
        execute!(stdout, EnableMouseCapture)?;
        guard.mouse_captured = true;
    }
    // Relayout the viewport against whatever geometry the emulator has NOW —
    // the user may have resized the window while we were stopped. Mark the
    // scrollback watermark stale BEFORE overwriting `last_known_screen_size`,
    // otherwise the next inline `draw` sees `size == last_known_screen_size`
    // and never re-flushes the cleared screen.
    let size = terminal.size()?;
    scrollback.mark_flushed_stale();
    if guard.mode == RenderMode::Inline {
        terminal.last_known_screen_size = size;
        // Force the next `draw` down the full-relayout path.
        terminal.viewport_area.width = 0;
    }
    terminal.invalidate_viewport();
    terminal.clear()?;
    Ok(())
}

pub fn run(cli: Cli) -> Result<()> {
    enable_raw_mode()?;
    // Warm the one-shot terminal background probe HERE — after raw mode is on
    // (so the OSC 11 reply isn't line-buffered or echoed) but BEFORE the input
    // loop begins. The probe reads `/dev/tty` and discards any non-OSC bytes;
    // running it lazily on the first frame render (via `Palette::for_theme`)
    // would race the live event loop and swallow early keystrokes. Caching in
    // the `OnceLock` means `for_theme` reuses this result and never re-probes.
    let _ = crate::terminal_probe::terminal_info();
    let mut stdout = io::stdout();
    // Inline-viewport model (codex-style): we do NOT enter the alternate screen
    // for the main chat. The terminal keeps its normal scrollback, so finalized
    // output written there (see `insert_history`) is natively mouse-selectable,
    // wheel/scrollbar-scrollable, and copyable (incl. via tmux copy-mode) with
    // NO app mode key. We also deliberately do NOT `EnableMouseCapture`, which
    // would route click-drag to the app and defeat native selection.
    execute!(stdout, EnableBracketedPaste, EnableFocusChange)?;
    // After the OSC probe above (it reads /dev/tty itself) and before the
    // input loop: the query's reply must not reach the composer.
    KEYBOARD_ENHANCEMENT_WANTED.store(keyboard_enhancement_supported(), Ordering::Release);
    resume_keyboard_enhancement(&mut stdout)?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = InlineTerminal::new(backend)?;
    let mut guard = TerminalGuard {
        mode: RenderMode::Inline,
        saved_inline_viewport: None,
        saved_visible_history_extent: None,
        saved_inline_screen_size: None,
        mouse_captured: false,
        live_inline_viewport: None,
    };
    // Track the inline viewport from frame one so Drop can clear exactly the
    // rows the TUI painted (menu / composer / status bar), not a row more.
    guard.live_inline_viewport = Some(terminal.viewport_area);

    // i18n: select the UI language before the first render. `t!()` reads this
    // process-global locale, chosen at launch via --lang / OCTOS_LANG / LANG
    // and switchable at runtime by the `/lang <code>` command (which re-sets
    // the locale + rebuilds the open menu; the next frame repaints).
    rust_i18n::set_locale(cli.lang.code());
    let mut backend = build_backend(&cli);
    let snapshot = backend.bootstrap()?;
    let mut store = Store::from_snapshot(snapshot);
    // OUTER_LOOP_REVIEW #30: arm the startup prompt. The arm survives until
    // dispatch (the #27 reconnect replay drives a fresh hydrate that lands
    // back at the dispatch site); once dispatched the latch prevents any
    // post-dispatch re-send. Mock mode: the mock backend auto-answers, so
    // the prompt simply fires once the same way (implementation choice —
    // documented in the ACK).
    store.state.startup_prompt_pending = cli.prompt.clone();
    store.state.launch_cwd = cli.cwd.clone();
    store.state.startup_model_override =
        cli.model.clone().map(|model| (model, cli.provider.clone()));
    store.state.startup_continue_last = cli.continue_last && cli.session.is_none();
    store.state.startup_fork_session = cli.fork_session;
    // Seed cross-session command history from disk (best-effort) so Up/Down
    // recall works from the first keystroke; preserved across snapshot replays
    // by `Store::apply_event`.
    store.state.composer_history = crate::history::ComposerHistory::load_from_default_path();
    store.state.keymap = crate::keymap_config::KeymapConfig::load_default();
    // Suspend/resume resilience (OUTER_LOOP_REVIEW #10.1): Ctrl+Z delivers
    // SIGTSTP; the flag handler defers the real work to the main loop, which
    // restores the terminal, re-raises SIGTSTP under the default disposition
    // to genuinely stop, and — after `fg` (SIGCONT sets the other flag) —
    // re-enters raw mode, replays the terminal modes, and forces a full
    // repaint. Without this the shell resets the terminal modes while we are
    // stopped and we resume into a garbled screen.
    #[cfg(all(unix, not(test)))]
    let suspend_flags = SuspendFlags::install().ok();
    // Seed the runtime palette from the launch theme (`--theme`/config). The
    // `/theme` menu mutates this field, so the palette below is recomputed each
    // frame from `store.state.theme` rather than captured once at startup.
    store.state.theme = cli.theme;
    // Sticky fixes the latest question and composer; explicit native/pinned
    // preferences keep their existing behavior. /scrollmode can change this
    // presentation setting at runtime.
    store.state.scroll_mode = cli.scroll_mode;
    // Retain the launch config path so `/saveconfig` can persist runtime UI
    // settings (theme/lang/scroll-mode/vim-mode) back into it.
    store.state.config_path = cli.config.clone();
    // Seed Vim modal editing from the launch flag/config (default off). Runtime
    // `/vimmode` toggles it afterwards; the composer starts in Insert.
    store.state.vim_mode = cli.vim_mode;
    store.state.steer_mid_turn = cli.steer_mid_turn;
    // Seed the onboarding workspace candidate so the first-launch workspace
    // probe validates a real directory. The explicit `--cwd` wins; when it is
    // absent the store falls back to the process working directory (for
    // transport-local launches), so the documented `octos serve --stdio --solo`
    // launch — which carries no `--cwd` and whose transport label resolves to
    // `"stdio"`/empty — still validates out of the box instead of dead-ending on
    // "no usable workspace cwd". Without this the onboarding probe (which reads
    // the transport label, not the top-level `--cwd` that only reaches
    // `session/open`) leaves `/onboard finish` blocked on an unvalidated
    // workspace and the profile runtime never bootstraps.
    store.seed_onboarding_workspace_cwd(
        cli.cwd
            .as_ref()
            .map(|path| path.to_string_lossy().to_string()),
    );
    // Phase 3 startup picker: remember the pinned `--profile-id` and, for a
    // locally-spawned solo backend, discover the profiles already on disk. The
    // registry is needed even when a profile is pinned: it distinguishes
    // "select this existing profile" from "create this missing profile" and
    // prevents `session/open` from failing with `profile_unresolved`.
    // Remote/WebSocket launches still skip discovery because their profile
    // registry is not locally visible. Best-effort — an empty list runs
    // onboarding.
    store.state.onboarding.launch_profile_id = cli.profile_id.clone();
    if let Some(stdio_command) = cli.stdio_command.as_deref() {
        store.state.onboarding.available_profiles =
            crate::profiles::discover_local_profile_ids(Some(stdio_command));
    }
    // In-TUI profiles surface (`/profiles`): resolve the on-disk data dir once so
    // set-default / delete can operate on it, and seed the current default so the
    // list can mark it. Local-solo only (a remote launch has no local data dir).
    if let Some(data_dir) = cli
        .stdio_command
        .as_deref()
        .and_then(|command| crate::profiles::solo_data_dir(Some(command)))
    {
        store.state.onboarding.default_profile = crate::profiles::read_default_profile(&data_dir);
        store.state.onboarding.profiles_data_dir = Some(data_dir.to_string_lossy().into_owned());
    }
    let mut input_state = TerminalInputState::default();
    // What was typed while the startup splash played comes first.
    let mut typed_ahead: std::collections::VecDeque<Event> = crate::splash::take_typed().into();
    let mut scrollback = ScrollbackTracker::new();
    // Force a draw on the first iteration.
    let mut dirty = true;
    // Whether the LAST drawn frame reserved a slash/command menu row block. Used
    // to detect the menu open→closed edge so the frame that reclaims those rows
    // repaints the transcript over the vacated band (see `draw`). Sampled only
    // on frames we actually draw, so it tracks what is on screen.
    let mut menu_reserved_last_frame = false;
    if drain_initial_startup_events(backend.as_mut(), &mut store)? {
        dirty = true;
    }
    if store.state.startup_continue_last {
        let cwd = store
            .effective_workspace_root()
            .map(|p| p.to_string_lossy().into_owned());
        let _ = backend.send(AppUiCommand::ListSessions(
            octos_ui_protocol::ui_protocol::SessionListParams {
                cwd,
                profile_id: cli.profile_id.clone(),
                workspace_id: None,
                cursor: None,
                limit: None,
                work_mode: None,
            },
        ));
    }
    let mut last_animation = Instant::now();
    let mut was_turn_active = store.state.run_state.is_active();
    let mut had_pending_decision = app::active_session_has_pending_decision(&store.state);
    let mut last_window_title = String::new();
    let mut last_cursor_shape = crate::terminal_proto::CursorShape::Default;
    let mut diagnostics_rx: Option<
        std::sync::mpsc::Receiver<crate::lsp_diag::WorkspaceDiagnostics>,
    > = None;
    let project_label = cli
        .cwd
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "workspace".to_string());

    loop {
        // SIGTSTP/SIGCONT recovery (OUTER_LOOP_REVIEW #10.1). Order matters:
        // a SIGCONT flag left over from a resume that already ran (or a
        // spurious one) is serviced first so the terminal is TUI-owned before
        // we consider tearing it down for a new suspend.
        #[cfg(all(unix, not(test)))]
        if let Some(ref flags) = suspend_flags {
            if flags.take_cont() {
                resume_after_sigcont(&mut guard, &mut terminal, &mut scrollback, &store)?;
                input_state.reset_paste_state();
                dirty = true;
            }
            if flags.take_tstp() {
                restore_terminal_for_suspend(&mut guard);
                input_state.reset_paste_state();
                if let Err(err) = self_suspend() {
                    // Could not stop (e.g. SIGTSTP blocked): re-enter the TUI
                    // state so we don't sit here with a half-restored tty.
                    store.apply_event(AppUiEvent::error("suspend_failed", format!("{err:#}")));
                    let _ =
                        resume_after_sigcont(&mut guard, &mut terminal, &mut scrollback, &store);
                }
                // If the stop succeeded, SIGCONT already ran the flag-handler;
                // the next loop iteration's `take_cont` drives the repaint.
                dirty = true;
            }
        }
        if drain_backend_events(backend.as_mut(), &mut store)? {
            dirty = true;
        }

        // Redraw on change, not on a fixed tick. While a turn is active we also
        // redraw on the animation cadence so the spinner/status moves; otherwise
        // an idle UI emits no terminal writes and never wipes a live selection.
        let turn_active = store.state.run_state.is_active();
        if turn_active {
            // Watchdog: after a turn has sat parked on an operator decision past
            // the escalation threshold, re-show a hidden prompt (never
            // auto-resolves). The prominent banner is driven purely by elapsed
            // time in the render pass; this handles the modal-visibility side.
            if store.escalate_parked_decision_if_due() {
                dirty = true;
            }
            if last_animation.elapsed() >= ANIMATION_INTERVAL {
                dirty = true;
                last_animation = Instant::now();
            }
        }
        if dirty {
            let menu_reserved_now = app::menu_surface_active(&store.state);
            // A menu toggle changes the reserved viewport row block. Force a
            // full repaint of that owned region on both edges: partial diffs
            // left newly opened menus invisible on some Windows terminals.
            // History stays immutable; incremental resizing below consumes
            // the previous close's blank band without re-flushing old turns.
            let menu_just_toggled = menu_reserved_last_frame != menu_reserved_now;
            menu_reserved_last_frame = menu_reserved_now;
            draw(
                &mut terminal,
                &mut guard,
                &mut store,
                &mut scrollback,
                menu_just_toggled,
            )?;
            dirty = false;
        }

        // Sync OSC 0 dynamic window title and DECSCUSR Vim cursor shape only on transitions.
        {
            use std::io::Write as _;
            let mut out = io::stdout();
            let title_seq = crate::terminal_proto::osc_window_title(&project_label, turn_active);
            if title_seq != last_window_title {
                let _ = out.write_all(title_seq.as_bytes());
                let _ = out.flush();
                last_window_title = title_seq;
            }
            let desired_shape = if store.state.vim_mode {
                match store.state.composer_mode {
                    crate::model::ComposerMode::Normal => {
                        crate::terminal_proto::CursorShape::SteadyBlock
                    }
                    crate::model::ComposerMode::Insert => {
                        crate::terminal_proto::CursorShape::SteadyBar
                    }
                }
            } else {
                crate::terminal_proto::CursorShape::Default
            };
            if desired_shape != last_cursor_shape {
                let _ = out.write_all(desired_shape.decscusr_sequence().as_bytes());
                let _ = out.flush();
                last_cursor_shape = desired_shape;
            }
            // Emit OSC 9/777 desktop notification when unfocused and a turn finishes or needs input.
            let has_pending_decision = app::active_session_has_pending_decision(&store.state);
            let use_osc9 = std::env::var("TERM_PROGRAM")
                .map(|v| v.eq_ignore_ascii_case("iTerm.app") || v.eq_ignore_ascii_case("WezTerm"))
                .unwrap_or(false);
            if !store.state.terminal_focused {
                if was_turn_active && !turn_active {
                    let seq = crate::terminal_proto::osc_desktop_notification(
                        "octoscode",
                        "Turn complete",
                        use_osc9,
                    );
                    let _ = out.write_all(seq.as_bytes());
                    let _ = out.flush();
                } else if !had_pending_decision && has_pending_decision {
                    let seq = crate::terminal_proto::osc_desktop_notification(
                        "octoscode",
                        "Input required",
                        use_osc9,
                    );
                    let _ = out.write_all(seq.as_bytes());
                    let _ = out.flush();
                }
            }
            was_turn_active = turn_active;
            had_pending_decision = has_pending_decision;
        }

        // Non-blocking background workspace diagnostics scanner (`/diagnostics`).
        if store.state.pending_diagnostics_scan {
            store.state.pending_diagnostics_scan = false;
            if let Some(cwd) = store.effective_workspace_root() {
                diagnostics_rx = Some(crate::lsp_diag::spawn_diagnostics_scan(cwd));
            }
        }
        if let Some(ref rx) = diagnostics_rx
            && let Ok(diag) = rx.try_recv()
        {
            store.state.status = if let Some(ref err) = diag.scan_error {
                format!("Diagnostics ({}) failed: {err}", diag.tool)
            } else {
                format!(
                    "Diagnostics ({}): {} errors, {} warnings",
                    diag.tool, diag.errors, diag.warnings
                )
            };
            store.state.workspace_diagnostics = Some(diag);
            diagnostics_rx = None;
            dirty = true;
        }

        // Clean external `$EDITOR` handoff (`Ctrl+X e` or Command Palette).
        if store.state.pending_external_editor {
            store.state.pending_external_editor = false;
            run_external_editor_with_terminal(
                &mut terminal,
                &mut guard,
                &mut store,
                &mut scrollback,
            )?;
            input_state.reset_paste_state();
            dirty = true;
            continue;
        }
        // Clean external `$EDITOR` handoff for file-backed artifacts (`/artifact` -> `e`).
        if let Some(artifact_path) = store.state.artifact_picker.pending_open_in_editor.take() {
            run_editor_on_path_with_terminal(
                &mut terminal,
                &mut guard,
                &mut store,
                &mut scrollback,
                &artifact_path,
            )?;
            input_state.reset_paste_state();
            dirty = true;
            continue;
        }

        let poll = if turn_active {
            ACTIVE_EVENT_POLL_INTERVAL
        } else {
            UI_EVENT_POLL_INTERVAL
        };
        if !typed_ahead.is_empty() || event::poll(poll)? {
            // Drain every already-queued input event before the next redraw:
            // momentum scrolling delivers dozens of wheel events per second,
            // and repainting the full alt-screen after EACH one is what makes
            // pager scrolling feel laggy. One frame per batch, with a cap so
            // a pathological event stream can never starve rendering.
            let mut quit = false;
            let mut any_relevant_event = false;
            for _ in 0..MAX_INPUT_EVENTS_PER_TICK {
                let raw_event = match typed_ahead.pop_front() {
                    Some(event) => event,
                    None => event::read()?,
                };
                let next_event_waiting =
                    !typed_ahead.is_empty() || event::poll(Duration::from_millis(0))?;
                // Pure no-op mouse motion/release and key-release events do not
                // mutate state or require a redraw. Focus events DO mutate
                // paste burst state and MUST still flow into the handler even
                // though they do not require repainting the screen.
                if matches!(
                    &raw_event,
                    Event::Key(k) if !matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat)
                ) || matches!(
                    &raw_event,
                    Event::Mouse(m)
                        if !matches!(
                            m.kind,
                            MouseEventKind::ScrollUp
                                | MouseEventKind::ScrollDown
                                | MouseEventKind::Down(MouseButton::Left)
                        )
                ) {
                    if !next_event_waiting {
                        break;
                    }
                    continue;
                }
                if terminal_event_needs_redraw(&raw_event) {
                    any_relevant_event = true;
                }
                let is_resize = matches!(raw_event, Event::Resize(_, _));
                match handle_terminal_event_with_input_state(
                    &mut store,
                    raw_event,
                    &mut input_state,
                    next_event_waiting,
                    Instant::now(),
                ) {
                    KeyAction::Continue => {}
                    KeyAction::Quit => {
                        quit = true;
                        break;
                    }
                    KeyAction::Send(command) => {
                        if dispatch_input_command(
                            backend.as_mut(),
                            &mut terminal,
                            &mut guard,
                            &mut store,
                            *command,
                        )? {
                            // The child owned stdin while crossterm polling was
                            // paused. Drop any paste timing state and stop this
                            // pre-handoff input batch; queued focus/resize input
                            // belongs to the freshly restored TUI.
                            input_state = TerminalInputState::default();
                            break;
                        }
                    }
                }
                // A resize invalidates the inline viewport layout; force a repaint.
                if is_resize {
                    terminal.invalidate_viewport();
                }
                if !next_event_waiting {
                    break;
                }
            }
            if any_relevant_event {
                dirty = true;
            }
            if quit {
                break;
            }
        }

        // Decision-arrival bell (spec task-approval-ux-salience): drained
        // here so the store stays I/O-free. BEL is audible/visual per the
        // user's terminal settings and harmless when bells are disabled.
        if store.state.pending_decision_bell {
            store.state.pending_decision_bell = false;
            use std::io::Write as _;
            let _ = write!(io::stdout(), "\x07");
            let _ = io::stdout().flush();
        }

        if flush_pending_clipboard(&mut store) {
            // The OSC 52 write does not touch the rendered frame, but staging it
            // changed status text; redraw so the status line reflects the copy.
            dirty = true;
        }

        // Tick-driven staged-drain backstop: a prompt re-staged after a
        // transport-death (and any staged prompt whose wake site was missed)
        // flows once its gate TTL clears, without needing a turn event or a
        // session switch. The enqueued submit is sent by
        // `drain_backend_events` below via the follow-up queue.
        if store.drain_staged_backstop() {
            dirty = true;
        }

        // task-stuck-run-state-watchdog: a phantom InProgress (run-state active
        // with no live turn, no pre-token marker, no staged gate) is reconciled
        // against server terminal evidence — or probed via session/hydrate —
        // on this same tick cadence. Never resets on elapsed time alone.
        if store.reconcile_phantom_run_state(std::time::Instant::now()) {
            dirty = true;
        }

        // Terminal sub-agent chips age out of the strip on this same tick
        // cadence (the loop already wakes every UI_EVENT_POLL_INTERVAL, so no
        // dedicated timer): finished/failed agents linger long enough to
        // read, then leave. O(agents) when nothing expires.
        if store.sweep_terminal_agents(std::time::Instant::now()) {
            dirty = true;
        }

        // A staged provider Test/Save that never receives its response must
        // not freeze the model-config surface forever — time it out here.
        if store.sweep_provider_pending(std::time::Instant::now()) {
            dirty = true;
        }

        if drain_backend_events(backend.as_mut(), &mut store)? {
            dirty = true;
        }
    }

    drop(guard);
    Ok(())
}

/// Draw one frame. In `Inline` mode this flushes newly-finalized history into
/// scrollback (so it becomes natively selectable) and renders only the live UI
/// into the bottom inline viewport. For full-screen overlays it switches to the
/// alternate screen and renders the legacy full layout (codex does the same for
/// its transient overlays).
fn draw<B>(
    terminal: &mut InlineTerminal<B>,
    guard: &mut TerminalGuard,
    store: &mut Store,
    scrollback: &mut ScrollbackTracker,
    menu_just_toggled: bool,
) -> Result<()>
where
    B: Backend + io::Write,
{
    #[cfg(test)]
    let palette = Palette::for_theme(store.state.theme);
    #[cfg(not(test))]
    let palette =
        Palette::for_theme(store.state.theme).adapted_for(crate::theme::ColorDepth::detect());

    if app::wants_fullscreen_overlay(&store.state)
        || store.state.scroll_mode == crate::cli::ScrollMode::Sticky
    {
        // Sticky chat and transient overlays use the alternate screen.
        guard.enter_alt_screen(terminal)?;
        guard.sync_mouse_capture(terminal, app::wants_mouse_capture(&store.state))?;
        let size = terminal.size()?;
        store.state.last_terminal_width = size.width;
        store.state.last_terminal_height = size.height;
        let area = ratatui::layout::Rect::new(0, 0, size.width, size.height);
        let resized = size != terminal.last_known_screen_size || terminal.viewport_area != area;
        synchronized_terminal_update(terminal, |terminal| {
            if resized {
                terminal.set_viewport_area(area);
                terminal.clear_visible_screen()?;
                terminal.invalidate_viewport();
                terminal.last_known_screen_size = size;
            }
            terminal.draw(|frame| {
                // `render_inline_overlay` is generic over `FrameLike`, so it renders
                // the legacy full-screen layout straight into the inline `Frame`'s
                // buffer (no `ratatui::Terminal` needed for the overlay path).
                app::render_inline_overlay(frame, &store.state, palette);
            })?;
            Ok(())
        })?;
        return Ok(());
    }

    // Inline chat flow. In native scroll-mode capture is released BEFORE the
    // screen switch so native selection works the instant the user is back on
    // scrollback; pinned scroll-mode keeps capture on so the next wheel-up can
    // re-enter the pager.
    guard.sync_mouse_capture(terminal, app::wants_mouse_capture(&store.state))?;
    guard.leave_alt_screen(terminal)?;

    let size = terminal.size()?;
    let width = size.width;
    // Key handlers gate on the drawn width (side-by-side diff toggle) and height
    // (Peer Dock approve/deny keys); record them on the frame that renders, so
    // gate and render agree.
    store.state.last_terminal_width = width;
    store.state.last_terminal_height = size.height;

    // Menu chrome needs a full repaint, including on terminals whose partial
    // diff rendering left newly opened menus invisible. Clear only the owned
    // viewport: real scrollback is immutable, so a whole-screen clear followed
    // by re-flushing history appends another copy on BOTH menu edges. Preserve
    // the committed/live watermarks and the visible-history extent. The normal
    // incremental resize below clears vacated menu rows and consumes the prior
    // close's blank gap before scrolling, so repeated cycles do not grow it.
    if menu_just_toggled {
        terminal.clear()?;
    }

    // This frame will take the FULL viewport reset inside
    // `resize_viewport_to` (width change either direction, or terminal-
    // height shrink — mirror of its exact condition): the reset clears the
    // whole visible screen, erasing the transcript rows already flushed
    // there. Forget the flushed watermark BEFORE the sync below, so this
    // same frame re-inserts the committed history freshly wrapped at the
    // new width — otherwise the chat visually vanishes, leaving a bare
    // composer (the old-width copy survives only in real scrollback).
    if size.width != terminal.last_known_screen_size.width
        || size.height < terminal.last_known_screen_size.height
    {
        scrollback.mark_flushed_stale();
    }

    // A dismissed `/btw` aside shrinks the live region and strands a blank
    // band between the transcript tail and the composer — with the turn
    // settled, nothing ever refills it (user report: "huge blank space").
    // The store requests a one-shot re-flush; staling the tracker here makes
    // THIS frame re-insert the transcript over the vacated rows. Which
    // watermark to stale depends on whether the main turn is still
    // streaming (codex P2 ×2 on #288):
    // - settled: committed-only (`mark_committed_flush_stale`) — the kept
    //   `completed_live` watermarks dedupe content that already streamed;
    // - still streaming: a committed-only re-flush can be SHORTER than the
    //   vacated band (e.g. only the user prompt is committed) and later
    //   live chunks would append under a duplicated committed block — so
    //   re-emit the full coherent committed+live block instead
    //   (`mark_flushed_stale`; the pre-dismissal copy migrates up into
    //   scrollback, the same bounded duplication the resize path accepts).
    match store.state.take_transcript_reflush_request() {
        Some(crate::model::TranscriptReflushScope::WithLive) => scrollback.mark_flushed_stale(),
        Some(crate::model::TranscriptReflushScope::CommittedOnly) => {
            scrollback.mark_committed_flush_stale()
        }
        None => {}
    }

    // The scrollback flush must wrap to the SAME width `insert_history_lines`
    // uses (the full viewport width), so the line accounting stays consistent.
    let wrap_width = usize::from(width).max(1);

    let update = scrollback.sync(&store.state, palette, wrap_width);
    let live_tail_finalization = update.live_tail_finalization.clone();
    let height = app::live_ui_height_with_finalization(
        &store.state,
        width,
        size.height,
        live_tail_finalization.as_ref(),
    );
    let needs_history_insert = !update.lines_to_insert.is_empty();
    let needs_resize = terminal.viewport_resize_needed(height, size);

    // The inline structural order mirrors codex-rs: size/clear the viewport
    // first, insert finalized history using that width/anchor, then draw. If a
    // resize/clear or history insertion is pending, batch those structural
    // writes with the frame inside DEC synchronized update so native selections
    // are disturbed only when the terminal genuinely changes.
    if needs_resize || needs_history_insert {
        synchronized_terminal_update(terminal, |terminal| {
            draw_inline_frame(
                terminal,
                &store.state,
                palette,
                height,
                size,
                update.lines_to_insert,
                live_tail_finalization,
            )
        })
    } else {
        draw_inline_frame(
            terminal,
            &store.state,
            palette,
            height,
            size,
            update.lines_to_insert,
            live_tail_finalization,
        )
    }?;
    // Keep the guard's clear-on-exit region in lockstep with what the inline
    // flow actually painted this frame (the viewport moves as the composer
    // and menus grow/shrink).
    guard.live_inline_viewport = Some(terminal.viewport_area);
    Ok(())
}

fn draw_inline_frame<B>(
    terminal: &mut InlineTerminal<B>,
    state: &crate::model::AppState,
    palette: Palette,
    height: u16,
    size: ratatui::layout::Size,
    lines_to_insert: Vec<ratatui::text::Line<'static>>,
    live_tail_finalization: Option<app::LiveTurnFinalization>,
) -> Result<()>
where
    B: Backend + io::Write,
{
    // `size` is the SAME snapshot the caller used for the scrollback
    // stale-mark — one sample drives both the reset decision and the
    // re-flush, so they can never disagree about a mid-frame resize.
    terminal.resize_viewport_to_size(height, size)?;
    if !lines_to_insert.is_empty() {
        insert_history_lines_with_size(terminal, lines_to_insert, size)?;
        terminal.invalidate_viewport();
    }
    terminal.draw(|frame| {
        app::render_viewport_with_finalization(
            frame,
            state,
            palette,
            size.height,
            live_tail_finalization.as_ref(),
        );
    })?;
    Ok(())
}

fn synchronized_terminal_update<B>(
    terminal: &mut InlineTerminal<B>,
    operations: impl FnOnce(&mut InlineTerminal<B>) -> Result<()>,
) -> Result<()>
where
    B: Backend + io::Write,
{
    execute!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let operation_result = operations(terminal);
    let end_result = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
    match (operation_result, end_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), _) => Err(err),
        (Ok(()), Err(err)) => Err(err.into()),
    }
}

/// Drain a pending clipboard request by emitting the OSC 52 escape sequence to
/// the terminal. The store stages the text (via `/copy` or `Ctrl+Y`) because it
/// has no terminal handle; this is the one spot that owns stdout. OSC 52 is an
/// out-of-band terminal command (it sets the clipboard, not screen cells) so it
/// does not disturb the ratatui-rendered frame, and it travels in-band over the
/// PTY/SSH channel — the only clipboard path that reaches the operator's local
/// machine when the TUI runs against a remote fleet mini.
///
/// A failed write (e.g. a closed stdout during teardown) is intentionally
/// swallowed: the copy is best-effort UX, never load-bearing, and the status
/// line already reflected the attempt.
fn flush_pending_clipboard(store: &mut Store) -> bool {
    #[cfg(not(test))]
    if let Some(text) = store.state.pending_clipboard.as_deref() {
        let _ = crate::clipboard::try_write_native_clipboard(text);
    }
    flush_pending_clipboard_to(store, &mut io::stdout())
}

/// Drain a staged clipboard request into `sink` as an OSC 52 escape sequence.
/// Split from `flush_pending_clipboard` so tests can inject an in-memory buffer
/// instead of writing to the real terminal — a direct `stdout` write bypasses
/// libtest's capture, so a terminal that honors OSC 52 would otherwise clobber
/// the developer's clipboard during `cargo test` (codex P2).
fn flush_pending_clipboard_to<W: io::Write>(store: &mut Store, sink: &mut W) -> bool {
    let Some(text) = store.state.pending_clipboard.take() else {
        return false;
    };
    let sequence = crate::clipboard::osc52_copy_sequence(&text);
    if sink.write_all(sequence.as_bytes()).is_ok() {
        let _ = sink.flush();
    }
    true
}

/// Drain pending backend events into the store. Returns `true` when at least
/// one event was applied, so the event loop knows the UI is dirty and must
/// redraw (the inline-viewport model only repaints on change).
fn drain_backend_events(backend: &mut dyn AppUiBackend, store: &mut Store) -> Result<bool> {
    let mut applied = false;
    for _ in 0..MAX_BACKEND_EVENTS_PER_TICK {
        let Some(event) = backend.next_event()? else {
            drain_pending_autonomy_hydration(backend, store);
            return Ok(applied);
        };
        apply_client_event_and_send_followup(backend, store, event);
        applied = true;
    }

    drain_pending_autonomy_hydration(backend, store);
    Ok(applied)
}

/// Give the initial protocol capabilities probe a bounded chance to land before
/// the first frame — but ONLY on first launch. First-launch onboarding is
/// capability-gated, so drawing before this handshake can flash or stick on an
/// empty inline composer. A routine launch (local profiles already on disk, or
/// a profile pinned via `--profile-id`) skips the wait entirely and draws the
/// first frame immediately: the composer/status UI needs no capabilities to
/// render, and the handshake lands asynchronously in the main loop. The
/// capabilities probe is only ever issued at startup — onboarding opens from
/// its arrival — so an already-open menu or an already-connected session is
/// also settled state and skips the wait regardless of profile discovery
/// (e.g. remote launches, where the registry is not locally visible and
/// `available_profiles` is always empty).
fn drain_initial_startup_events(backend: &mut dyn AppUiBackend, store: &mut Store) -> Result<bool> {
    if !is_first_launch(store) {
        return Ok(false);
    }
    let deadline = Instant::now() + INITIAL_CAPABILITIES_HANDSHAKE_TIMEOUT;
    let mut applied = false;
    while should_wait_for_initial_capabilities(store) {
        applied |= drain_backend_events(backend, store)?;
        if !should_wait_for_initial_capabilities(store) || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(INITIAL_CAPABILITIES_HANDSHAKE_POLL);
    }
    Ok(applied)
}

/// First launch = the launch-time profile probe found no locally-spawned
/// profile to resume (no discovered profiles, no `--profile-id` pin), no
/// session is connected yet, and onboarding has not already opened. Only this
/// case blocks the first frame on the capabilities handshake.
fn is_first_launch(store: &Store) -> bool {
    store.state.sessions.is_empty()
        && store.state.onboarding.available_profiles.is_empty()
        && store.state.onboarding.launch_profile_id.is_none()
        && !store.state.menu_stack.is_active()
}

fn should_wait_for_initial_capabilities(store: &Store) -> bool {
    store.state.sessions.is_empty()
        && store.state.capabilities.is_none()
        && !store.state.menu_stack.is_active()
}

fn apply_client_event_and_send_followup(
    backend: &mut dyn AppUiBackend,
    store: &mut Store,
    event: ClientEvent,
) {
    if let Some(command) = store.apply_client_event(event) {
        send_command(backend, store, command);
    }
}

/// Send any queued reconnect hydration commands the store has staged
/// (e.g. on `session/opened` after reconnect). Bounded by the queue cap
/// inside `AppState` itself.
fn drain_pending_autonomy_hydration(backend: &mut dyn AppUiBackend, store: &mut Store) {
    while let Some(command) = store.state.dequeue_autonomy_hydration() {
        send_command(backend, store, command);
    }
}

fn send_command(backend: &mut dyn AppUiBackend, store: &mut Store, command: AppUiCommand) {
    let method = command.method();
    if let Err(err) = backend.send(command) {
        // OUTER_LOOP_REVIEW #27: never swallow a failed send silently — the
        // user (composer input above all) must see that THIS command did not
        // reach the backend, named by method, instead of the TUI sitting
        // quiet after a "reconnected" status while input goes nowhere.
        store.apply_event(AppUiEvent::error(
            "send_failed",
            format!("命令未送达 backend({method} 发送失败): {err:#}"),
        ));
    }
}

/// Dispatch a composer command, intercepting local shell escapes before the
/// backend. Returns `true` when the real terminal was handed to a child, which
/// tells the input loop to end its pre-handoff crossterm batch.
fn dispatch_input_command<B>(
    backend: &mut dyn AppUiBackend,
    terminal: &mut InlineTerminal<B>,
    guard: &mut TerminalGuard,
    store: &mut Store,
    command: AppUiCommand,
) -> Result<bool>
where
    B: Backend + io::Write,
{
    let AppUiCommand::LocalShellExec { cmd, local_id } = command else {
        send_command(backend, store, command);
        return Ok(false);
    };

    let outcome = run_local_shell_with_terminal(terminal, guard, cmd, local_id)?;
    apply_client_event_and_send_followup(backend, store, outcome.event);
    if let Some(error) = outcome.restore_error {
        return Err(error);
    }
    Ok(true)
}

struct LocalShellHandoffOutcome {
    event: ClientEvent,
    /// The child result must still be applied before a post-child terminal
    /// restoration error is surfaced, so its running report never wedges.
    restore_error: Option<eyre::Report>,
}

/// Suspend crossterm's TUI modes, run a `!` command with inherited stdio, and
/// restore the inline TUI afterwards. The handoff stays on the normal screen:
/// child output remains in native scrollback after return instead of flashing
/// briefly in an alternate screen and disappearing.
/// Cleanly suspend TUI modes, launch `$VISUAL`/`$EDITOR` on the current
/// composer draft, and restore raw/paste/focus/Kitty modes afterwards.
fn run_external_editor_with_terminal<B>(
    terminal: &mut InlineTerminal<B>,
    guard: &mut TerminalGuard,
    store: &mut Store,
    scrollback: &mut ScrollbackTracker,
) -> Result<()>
where
    B: Backend + io::Write,
{
    let prior_mode = guard.mode;
    let mouse_was_captured = guard.mouse_captured;
    guard.sync_mouse_capture(terminal, false)?;
    guard.leave_alt_screen(terminal)?;
    terminal.clear()?;

    #[cfg(not(test))]
    {
        release_keyboard_enhancement(terminal.backend_mut());
        let _ = disable_raw_mode();
        let _ = execute!(
            terminal.backend_mut(),
            DisableBracketedPaste,
            DisableFocusChange,
            Show
        );
    }

    let edit_result = crate::composer::edit_in_external_editor(&store.state.composer);

    #[cfg(not(test))]
    {
        let _ = enable_raw_mode();
        let _ = execute!(
            terminal.backend_mut(),
            EnableBracketedPaste,
            EnableFocusChange
        );
        let _ = resume_keyboard_enhancement(terminal.backend_mut());
    }

    if prior_mode == RenderMode::AltScreen {
        let _ = guard.enter_alt_screen(terminal);
    }
    if mouse_was_captured {
        let _ = guard.sync_mouse_capture(terminal, true);
    }
    scrollback.mark_flushed_stale();
    terminal.invalidate_viewport();
    let _ = terminal.clear();

    match edit_result {
        Ok(Some(updated)) => {
            store.state.replace_composer_from_external_editor(updated);
            store.state.status = "Updated composer draft from external editor".into();
        }
        Ok(None) => {
            store.state.status = "External editor closed without changes".into();
        }
        Err(err) => {
            store.state.status = format!("External editor failed: {err}");
        }
    }
    Ok(())
}

fn run_editor_on_path_with_terminal<B>(
    terminal: &mut InlineTerminal<B>,
    guard: &mut TerminalGuard,
    store: &mut Store,
    scrollback: &mut ScrollbackTracker,
    path: &std::path::Path,
) -> Result<()>
where
    B: Backend + io::Write,
{
    let prior_mode = guard.mode;
    let mouse_was_captured = guard.mouse_captured;
    guard.sync_mouse_capture(terminal, false)?;
    guard.leave_alt_screen(terminal)?;
    terminal.clear()?;

    #[cfg(not(test))]
    {
        release_keyboard_enhancement(terminal.backend_mut());
        let _ = disable_raw_mode();
        let _ = execute!(
            terminal.backend_mut(),
            DisableBracketedPaste,
            DisableFocusChange,
            Show
        );
    }

    let editor = crate::composer::resolve_external_editor();
    let tokens = crate::profiles::command_tokens(&editor);
    let open_result = if let Some((program, extra_args)) = tokens.split_first() {
        std::process::Command::new(program)
            .args(extra_args)
            .arg(path)
            .status()
            .map_err(|err| format!("failed to launch `{editor}`: {err}"))
    } else {
        Err("external editor command is empty".into())
    };

    #[cfg(not(test))]
    {
        let _ = enable_raw_mode();
        let _ = execute!(
            terminal.backend_mut(),
            EnableBracketedPaste,
            EnableFocusChange
        );
        let _ = resume_keyboard_enhancement(terminal.backend_mut());
    }

    if prior_mode == RenderMode::AltScreen {
        let _ = guard.enter_alt_screen(terminal);
    }
    if mouse_was_captured {
        let _ = guard.sync_mouse_capture(terminal, true);
    }
    scrollback.mark_flushed_stale();
    terminal.invalidate_viewport();
    let _ = terminal.clear();

    let reloaded = store.state.artifact_picker.reload_edited_path(path);
    store.state.status = match open_result {
        Ok(status) if status.success() && reloaded => {
            format!("Reloaded edited artifact {}", path.display())
        }
        Ok(status) if status.success() => format!("Closed editor for {}", path.display()),
        Ok(status) => format!("Editor exited with {status} for {}", path.display()),
        Err(err) => format!("Artifact editor failed: {err}"),
    };
    Ok(())
}

fn run_local_shell_with_terminal<B>(
    terminal: &mut InlineTerminal<B>,
    guard: &mut TerminalGuard,
    cmd: String,
    local_id: String,
) -> Result<LocalShellHandoffOutcome>
where
    B: Backend + io::Write,
{
    // Install the parent shield before cooked mode makes terminal-generated
    // signals possible, closing the gap between disabling raw mode and spawn.
    crate::transport::install_local_shell_parent_signal_shield()?;
    let prior_mode = guard.mode;
    let mouse_was_captured = guard.mouse_captured;
    guard.sync_mouse_capture(terminal, false)?;
    guard.leave_alt_screen(terminal)?;
    let reserved_rows = terminal.viewport_area.height.max(1);
    // Remove the live composer/status rows before placing the child at their
    // top. Finalized transcript above the viewport is left untouched.
    terminal.clear()?;

    #[cfg(not(test))]
    {
        // The child gets the terminal's legacy keys, as any shell expects.
        release_keyboard_enhancement(terminal.backend_mut());
        disable_raw_mode()?;
        if let Err(error) = execute!(
            terminal.backend_mut(),
            DisableBracketedPaste,
            DisableFocusChange,
            Show
        ) {
            // Raw mode may already be off and the execute may have applied a
            // prefix of its commands. Roll every mode forward before
            // returning instead of leaving a half-suspended TUI.
            let _ = enable_raw_mode();
            let _ = execute!(
                terminal.backend_mut(),
                EnableBracketedPaste,
                EnableFocusChange
            );
            let _ = resume_keyboard_enhancement(terminal.backend_mut());
            return Err(error.into());
        }
    }

    let mut event = crate::transport::run_attached_local_shell_command(
        cmd,
        std::env::current_dir().ok(),
        local_id,
    );

    // Restore every mode before the next crossterm poll. Keep the terminal
    // round-trip independent of the child's exit status: a failed command is
    // still a normal result, not a reason to strand the parent in cooked mode.
    // Every cleanup step is attempted; the first error is returned only AFTER
    // the result event settles the running activity report.
    let mut restore_error: Option<eyre::Report> = None;
    #[cfg(not(test))]
    {
        if let Err(error) = enable_raw_mode() {
            restore_error = Some(error.into());
        }
        if let Err(error) = execute!(
            terminal.backend_mut(),
            EnableBracketedPaste,
            EnableFocusChange
        ) && restore_error.is_none()
        {
            restore_error = Some(error.into());
        }
        if let Err(error) = resume_keyboard_enhancement(terminal.backend_mut())
            && restore_error.is_none()
        {
            restore_error = Some(error.into());
        }
    }

    let screen_size = match terminal.size() {
        Ok(size) => size,
        Err(error) => {
            if restore_error.is_none() {
                restore_error = Some(error.into());
            }
            terminal.last_known_screen_size
        }
    };
    let fallback_cursor = ratatui::layout::Position {
        x: 0,
        y: screen_size.height.saturating_sub(1),
    };
    let (cursor, cursor_known) = match terminal.backend_mut().get_cursor_position() {
        Ok(cursor) => (cursor, true),
        Err(_) => (fallback_cursor, false),
    };
    let rows_below_cursor = screen_size
        .height
        .saturating_sub(1)
        .saturating_sub(cursor.y);
    let rows_to_reserve = if cursor_known {
        reserved_rows.max(rows_below_cursor)
    } else {
        // Without CPR evidence, walk a full screen: wherever the child left
        // the cursor, this reaches the bottom and scrolls at least the old
        // viewport height clear. Output may move farther into scrollback, but
        // it cannot be overwritten by the restored composer.
        screen_size.height.max(reserved_rows)
    };

    // Reserve fresh rows for the TUI before repainting it. Because the child
    // started at the old viewport top, these line feeds push its last output
    // above the bottom-pinned composer (and into native scrollback when needed)
    // instead of letting the first restored frame overwrite it. On a failed
    // cursor query the bottom-row fallback still guarantees the old viewport's
    // full-screen fallback still guarantees the old viewport is reserved.
    let reserve_result: io::Result<()> = (|| {
        for _ in 0..rows_to_reserve {
            terminal.backend_mut().write_all(b"\r\n")?;
        }
        io::Write::flush(terminal.backend_mut())
    })();
    if let Err(error) = reserve_result
        && restore_error.is_none()
    {
        restore_error = Some(error.into());
    }
    terminal.last_known_cursor_pos = fallback_cursor;
    terminal.set_visible_history_extent(terminal.viewport_area.top(), terminal.viewport_area.top());
    terminal.invalidate_viewport();

    if prior_mode == RenderMode::AltScreen
        && let Err(error) = guard.enter_alt_screen(terminal)
        && restore_error.is_none()
    {
        restore_error = Some(error);
    }
    if let Err(error) = guard.sync_mouse_capture(terminal, mouse_was_captured)
        && restore_error.is_none()
    {
        restore_error = Some(error);
    }

    if event.stdout.is_empty() && event.stderr.is_empty() {
        event.stdout = t!("status.bang_terminal_complete").into_owned();
    }
    Ok(LocalShellHandoffOutcome {
        event: ClientEvent::LocalShellResult(event),
        restore_error,
    })
}

/// Window in which a preceding text key counts as evidence that a paste
/// burst (rapid char delivery) is in progress, used to gate the initial
/// activation of the unbracketed-paste newline heuristic. A real paste
/// delivers all characters within microseconds; manual typing has gaps of
/// 50ms+ even for fast typists. 50ms is conservative enough to avoid
/// false positives while still catching every paste.
const PASTE_RAPID_TEXT_WINDOW: Duration = Duration::from_millis(50);

/// Hard ceiling for an unbracketed paste burst. The per-event 80ms extension
/// below assumes bytes keep arriving; a pathological stream (or a terminal that
/// stopped sending the bracketed-paste END sequence, OUTER_LOOP_REVIEW #10.2)
/// would otherwise keep Enter swallowed as "paste newline" forever. Past this
/// window from the FIRST paste byte, the burst is declared over and Enter
/// recovers its submit semantics regardless of `next_event_waiting`.
const UNBRACKETED_PASTE_MAX_WINDOW: Duration = Duration::from_millis(200);

#[derive(Default)]
struct TerminalInputState {
    unbracketed_paste_until: Option<Instant>,
    /// Timestamp of the most recent plain-text key (Char with no/ctrl-only
    /// modifiers) while the composer was focused. Used to distinguish a real
    /// unbracketed paste (rapid chars followed by Enter) from a lone manual
    /// Enter on Windows, where next_event_waiting is always true because a
    /// key-release event is queued right after every press.
    last_text_key_at: Option<Instant>,
    /// When the current paste burst STARTED — bounds the total burst length so
    /// a lost bracketed-paste END (or a terminal stuck mid-paste after a
    /// suspend) cannot swallow Enter forever (OUTER_LOOP_REVIEW #10.2).
    unbracketed_paste_started: Option<Instant>,
}

impl TerminalInputState {
    fn should_insert_unbracketed_paste_newline(
        &mut self,
        now: Instant,
        next_event_waiting: bool,
    ) -> bool {
        // The max-window ceiling takes priority over everything below: a
        // burst older than UNBRACKETED_PASTE_MAX_WINDOW means the END
        // sequence was lost — Enter must recover its submit semantics even
        // while bytes keep arriving (OUTER_LOOP_REVIEW #10.2). Reset the
        // burst so subsequent keys start fresh instead of staying stuck.
        if self.paste_burst_exceeded_max_window(now) {
            self.reset_paste_state();
            return false;
        }
        // Already inside a paste burst: every Enter (and text key) keeps the
        // window alive so multi-line pastes round-trip correctly.
        if self.unbracketed_paste_active(now) {
            self.extend_unbracketed_paste(now);
            return true;
        }
        // Initial activation. next_event_waiting alone is insufficient: on
        // Windows a manual Enter press queues a key-release event, making
        // next_event_waiting true for every keypress — which used to turn
        // every manual Enter into a composer newline. Require a recently
        // typed text key as evidence that a paste burst (rapid char delivery)
        // is in progress, not just a lone manual Enter.
        if next_event_waiting && self.recent_text_key_indicates_paste(now) {
            self.extend_unbracketed_paste(now);
            return true;
        }
        false
    }

    /// True when the current paste burst started longer than
    /// [`UNBRACKETED_PASTE_MAX_WINDOW`] ago — the bracketed-paste END was lost
    /// and the burst must be declared over regardless of incoming bytes.
    fn paste_burst_exceeded_max_window(&self, now: Instant) -> bool {
        self.unbracketed_paste_started
            .is_some_and(|started| now.duration_since(started) > UNBRACKETED_PASTE_MAX_WINDOW)
    }

    fn note_text_key(&mut self, now: Instant) {
        // Always record the timestamp so the paste-detection gate can see
        // rapid char delivery. Extending the active paste window is kept
        // separate so a lone manual char does not by itself start paste mode.
        self.last_text_key_at = Some(now);
        if self.unbracketed_paste_active(now) {
            self.extend_unbracketed_paste(now);
        }
    }

    fn recent_text_key_indicates_paste(&self, now: Instant) -> bool {
        self.last_text_key_at
            .is_some_and(|at| now <= at + PASTE_RAPID_TEXT_WINDOW)
    }

    fn unbracketed_paste_active(&self, now: Instant) -> bool {
        // Timeout fallback (#10.2): even if the 80ms deadline hasn't elapsed,
        // a burst older than the max window is over — the END sequence was
        // lost and we must not keep treating Enter as a paste newline.
        let within_max_window = self
            .unbracketed_paste_started
            .is_some_and(|started| now.duration_since(started) <= UNBRACKETED_PASTE_MAX_WINDOW);
        within_max_window
            && self
                .unbracketed_paste_until
                .is_some_and(|deadline| now <= deadline)
    }

    fn extend_unbracketed_paste(&mut self, now: Instant) {
        if self.unbracketed_paste_started.is_none() {
            self.unbracketed_paste_started = Some(now);
        }
        self.unbracketed_paste_until = Some(now + Duration::from_millis(80));
    }

    /// Forget any in-flight paste burst. Called on focus change / resize and
    /// on the suspend/resume path: those are the observable seams where a
    /// suspend (Ctrl+Z) or a terminal reset can silently drop the
    /// bracketed-paste END sequence — without the reset the very next Enter
    /// would still be misread as a paste newline (OUTER_LOOP_REVIEW #10.2).
    fn reset_paste_state(&mut self) {
        self.unbracketed_paste_until = None;
        self.unbracketed_paste_started = None;
        self.last_text_key_at = None;
    }
}

/// Public so contract tests (`tests/*.rs`) can drive the key/mouse pipeline
/// exactly as the run loop does and assert on the resulting action.
pub enum KeyAction {
    Continue,
    Quit,
    Send(Box<AppUiCommand>),
}

impl KeyAction {
    fn send(command: AppUiCommand) -> Self {
        Self::Send(Box::new(command))
    }
}

fn handle_terminal_event_with_input_state(
    store: &mut Store,
    event: Event,
    input_state: &mut TerminalInputState,
    next_event_waiting: bool,
    now: Instant,
) -> KeyAction {
    if let Event::Key(key) = event {
        // Skip the unbracketed-paste newline heuristic while a modal, a peek,
        // or a menu owns the keyboard — all three can leave Composer focus in
        // place (menus are overlays that do not switch focus), so without this
        // an Enter (or pasted newline) lands in the draft behind the overlay
        // and never reaches the overlay's own Enter handler. On Windows terminals
        // a manual Enter press often has next_event_waiting=true (key-release
        // event queued), which made the heuristic fire for a real Enter and
        // insert a composer newline instead of selecting the onboarding item.
        if !modal_owns_keyboard(store)
            && !app::agent_view_active(&store.state)
            && !store.state.menu_stack.is_active()
            && is_plain_composer_enter(store, &key)
            && input_state.should_insert_unbracketed_paste_newline(now, next_event_waiting)
        {
            store.state.insert_composer_text("\n");
            store.state.focus = FocusPane::Composer;
            return KeyAction::Continue;
        }

        let text_key = is_plain_text_key(&key);
        let action = handle_key(store, key);
        if text_key && store.state.focus == FocusPane::Composer {
            input_state.note_text_key(now);
        }
        return action;
    }

    // Focus change / resize are the observable seams where a suspend or a
    // terminal reset can silently drop a bracketed-paste END sequence. Reset
    // the paste heuristic so the next Enter recovers its submit semantics
    // instead of being swallowed as a paste newline (OUTER_LOOP_REVIEW #10.2).
    if matches!(
        event,
        Event::FocusGained | Event::FocusLost | Event::Resize(_, _)
    ) {
        input_state.reset_paste_state();
    }

    handle_terminal_event(store, event)
}

pub fn handle_terminal_event(store: &mut Store, event: Event) -> KeyAction {
    match event {
        Event::Key(key) => handle_key(store, key),
        Event::Paste(text) => handle_paste(store, &text),
        Event::Mouse(mouse) => handle_mouse(store, mouse),
        Event::FocusGained => {
            store.state.terminal_focused = true;
            KeyAction::Continue
        }
        Event::FocusLost => {
            store.state.terminal_focused = false;
            KeyAction::Continue
        }
        Event::Resize(_, _) => KeyAction::Continue,
    }
}

fn handle_mouse(store: &mut Store, mouse: MouseEvent) -> KeyAction {
    const MOUSE_SCROLL_LINES: usize = 4;
    // Inside the pager the wheel steps a single line: macOS trackpads deliver
    // dozens of fine-grained scroll events per second during momentum
    // scrolling, and multiplying each by 4 makes the transcript jump instead
    // of glide. Other surfaces (modals, workspace/git panes) keep the coarser
    // step that suits clicky wheel mice.
    let lines = if store.state.transcript_pager_active
        || store.state.scroll_mode == crate::cli::ScrollMode::Sticky
    {
        1
    } else {
        MOUSE_SCROLL_LINES
    };
    match mouse.kind {
        MouseEventKind::ScrollUp => scroll_current_surface_up(store, lines),
        MouseEventKind::ScrollDown => scroll_current_surface_down(store, lines),
        MouseEventKind::Down(MouseButton::Left)
            if !modal_owns_keyboard(store)
                && !store.state.menu_stack.is_active()
                && !app::agent_view_active(&store.state)
                && (store.state.transcript_pager_active
                    || store.state.scroll_mode == crate::cli::ScrollMode::Sticky)
                && store
                    .state
                    .scroll_to_bottom_button
                    .get()
                    .is_some_and(|hit| hit.contains(mouse.column, mouse.row)) =>
        {
            // Mouse counterpart of End: stay in the pager but return to its
            // live tail. The pager gate prevents a stale hit rect from eating
            // clicks after close while pinned mode keeps capture enabled.
            store.state.scroll_transcript_to_latest();
        }
        MouseEventKind::Down(MouseButton::Left) if question_header_available(store) => {
            let area = ratatui::layout::Rect::new(
                0,
                0,
                store.state.last_terminal_width,
                store.state.last_terminal_height,
            );
            if app::chat_layout_areas(&store.state, area)
                .question
                .contains(ratatui::layout::Position::new(mouse.column, mouse.row))
            {
                app::pinned_question::open(&mut store.state);
            }
        }
        _ => {}
    }
    KeyAction::Continue
}

fn is_plain_composer_enter(store: &Store, key: &KeyEvent) -> bool {
    key.kind == KeyEventKind::Press
        && key.code == KeyCode::Enter
        && key.modifiers.is_empty()
        && store.state.focus == FocusPane::Composer
}

fn is_plain_text_key(key: &KeyEvent) -> bool {
    key.kind == KeyEventKind::Press
        && matches!(key.code, KeyCode::Char(_))
        && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
}

/// True while a modal overlay (not a menu) owns the keyboard — the same set,
/// in the same order, that `handle_plain_key` routes to before the menu/global
/// arms: the activity navigator, the approval modal, the AskUserQuestion
/// picker, the task-output / artifact / thread-graph / turn-state detail
/// viewers, and the expanded diff-preview overlay. While any of these is up,
/// global composer edits (Ctrl+U, modified cursor/word keys) and pastes must
/// not mutate the composer hidden underneath — `show_pending_approval`
/// force-focuses the composer, so a focus check alone cannot catch this.
fn modal_owns_keyboard(store: &Store) -> bool {
    store.state.activity_navigator.active
        || store
            .state
            .approval
            .as_ref()
            .is_some_and(|approval| approval.visible)
        || store
            .state
            .user_question
            .as_ref()
            .is_some_and(|picker| picker.visible)
        || store.state.task_output.active
        || store.state.artifact_detail.active
        || store.state.thread_graph_detail.active
        || store.state.turn_state_detail.active
        || store.state.diff_preview.overlay_active()
        || store.state.question_detail.active
        || store.state.swarm_cockpit.active
        || store.state.artifact_picker.active
}

fn question_header_available(store: &Store) -> bool {
    store.state.scroll_mode == crate::cli::ScrollMode::Sticky
        && !modal_owns_keyboard(store)
        && !store.state.menu_stack.is_active()
        && matches!(
            store.state.focus,
            FocusPane::Composer | FocusPane::Transcript
        )
        && !app::agent_view_active(&store.state)
}

fn terminal_event_needs_redraw(event: &Event) -> bool {
    match event {
        Event::Key(key) => matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat),
        Event::Mouse(mouse) => matches!(
            mouse.kind,
            MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::Down(MouseButton::Left)
        ),
        Event::Paste(_) | Event::Resize(_, _) => true,
        Event::FocusGained | Event::FocusLost => false,
    }
}

pub(crate) fn handle_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return KeyAction::Continue;
    }

    if is_control_char(&key, 'q') {
        return KeyAction::Quit;
    }

    if is_control_char(&key, 'c') {
        // A turn parked on a decision (approval / question) can be waiting BEFORE
        // any reply streams, so `active_turn()` — hence `interrupt_command()` —
        // is a no-op there. Route through the decision-aware interrupt so Ctrl+C
        // reliably cancels a parked turn (and tears down its server-side waiter).
        // task-esc-reconciles-phantom-turn: a phantom InProgress session is
        // handled INSIDE `interrupt_command()` (evidence → drain, probe, or
        // user-decided reset). A reset with an empty queue yields no command
        // but was still a real action — don't fall through to the quit hint.
        let was_phantom = store.active_session_phantom_in_progress();
        let command = if app::active_session_has_pending_decision(&store.state) {
            store.interrupt_active_decision_command()
        } else {
            store.interrupt_command()
        };
        if let Some(command) = command {
            store.state.ctrl_c_quit_armed = false;
            return KeyAction::send(command);
        }
        if was_phantom && !store.active_session_phantom_in_progress() {
            store.state.ctrl_c_quit_armed = false;
            return KeyAction::Continue;
        }
        // Nothing to interrupt. A silent no-op here left users trapped on
        // surfaces that eat plain keys (onboarding wizard/menus, where `q` and
        // `/exit` type into the filter) with kill -9 as the only exit. Double
        // press quits; the first press says so in the status line.
        if store.state.ctrl_c_quit_armed {
            return KeyAction::Quit;
        }
        store.state.ctrl_c_quit_armed = true;
        store.state.status = t!("status.ctrl_c_quit_hint").into_owned();
        return KeyAction::Continue;
    }
    // Any other key press means the user moved on — the next idle Ctrl+C
    // hints again instead of quitting out from under them.
    store.state.ctrl_c_quit_armed = false;

    // A read-only question viewer must not leak edits or sends into the draft.
    // Incoming approval/question dialogs take priority over this reader.
    if app::pinned_question::detail_visible(&store.state) {
        let detail = &mut store.state.question_detail;
        match key.code {
            KeyCode::Esc | KeyCode::F(2) | KeyCode::Enter => *detail = Default::default(),
            KeyCode::Up | KeyCode::Char('k') => detail.scroll = detail.scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                detail.scroll = detail.scroll.saturating_add(1).min(detail.max_scroll.get())
            }
            KeyCode::PageUp => detail.scroll = detail.scroll.saturating_sub(10),
            KeyCode::PageDown => {
                detail.scroll = detail
                    .scroll
                    .saturating_add(10)
                    .min(detail.max_scroll.get())
            }
            KeyCode::Home => detail.scroll = 0,
            KeyCode::End => detail.scroll = detail.max_scroll.get(),
            _ => {}
        }
        return KeyAction::Continue;
    }
    if key.code == KeyCode::F(2) && question_header_available(store) {
        app::pinned_question::open(&mut store.state);
        return KeyAction::Continue;
    }

    // A live sub-agent peek OWNS the keyboard, exactly like a modal: routed here
    // — after the always-on quit/interrupt keys but BEFORE every composer /
    // Ctrl / paste mutation path — so typing, Ctrl+U, word-deletes, Vim edits
    // and paste can't leak into the composer that is hidden behind the overlay.
    // `agent_view_active` is false while any modal is up (so the modal keeps the
    // keyboard) or when the selected agent has vanished (so the inline composer
    // stays editable).
    if app::agent_view_active(&store.state) {
        return handle_agent_peek_key(store, key);
    }

    // Active leader-key chord (`Ctrl+X <letter>`): resolve if still within timeout.
    if let Some(armed_at) = store.state.leader_pending_since.take() {
        if armed_at.elapsed() <= LEADER_CHORD_TIMEOUT {
            if key.code == KeyCode::Esc {
                store.state.status = "Leader chord cancelled".into();
                return KeyAction::Continue;
            }
            if let Some(action) = store.state.keymap.resolve_leader(&key) {
                return dispatch_bound_action(store, action);
            }
            if let KeyCode::Char(ch) = key.code {
                match ch.to_ascii_lowercase() {
                    'z' => {
                        if !store.state.undo_composer() {
                            store.state.status = "Nothing to undo".into();
                        }
                        return KeyAction::Continue;
                    }
                    'v' => {
                        if !store.state.yank_composer_kill_ring() {
                            store.state.status = "Kill ring is empty".into();
                        }
                        return KeyAction::Continue;
                    }
                    'd' => {
                        store.open_artifact_picker();
                        return KeyAction::Continue;
                    }
                    'c' => {
                        store.state.plan_hud_collapsed = !store.state.plan_hud_collapsed;
                        store.state.status = if store.state.plan_hud_collapsed {
                            "Plan checklist HUD collapsed".into()
                        } else {
                            "Plan checklist HUD expanded".into()
                        };
                        return KeyAction::Continue;
                    }
                    _ => {}
                }
            }
            store.state.status = "Unknown leader chord".into();
            return KeyAction::Continue;
        }
    }

    // Inline searches yield immediately whenever a decision/detail modal owns
    // the keyboard so incoming approvals or AskUserQuestion dialogs always win.
    if !modal_owns_keyboard(store) {
        if store.state.history_search.active {
            return handle_history_search_key(store, key);
        }
        if store.state.transcript_search.active {
            return handle_transcript_search_key(store, key);
        }
        // User-customized `[bindings]` overrides from `keymap.toml` take priority
        // before built-in shortcuts and readline handlers.
        if !store.state.menu_stack.is_active()
            && store.state.file_picker.is_none()
            && let Some(action) = store.state.keymap.resolve_custom_direct(&key)
        {
            return dispatch_bound_action(store, action);
        }
    }

    if is_control_char(&key, 'u') {
        // Swallowed (not cleared) while a modal owns the keyboard: clearing
        // staged messages / the hidden draft under a dialog is invisible data
        // loss.
        if !modal_owns_keyboard(store) {
            store.clear_composer_or_staged_messages();
        }
        return KeyAction::Continue;
    }

    if is_control_char(&key, 'o') {
        // With a renderable diff preview open, Ctrl+O toggles the diff's OWN
        // full-screen overlay instead of the global tool-output expansion —
        // the dedicated bit keeps a user's transcript-wide expansion
        // preference out of the modal's lifecycle (auto-opened previews must
        // never fling a surprise full-screen modal, and collapsing the
        // overlay must not collapse every other tool output). Expansion is
        // gated on no OTHER modal owning the keyboard, so Ctrl+O can't stack
        // an overlay over a dialog that would keep routing the keys.
        // Collapse checks the raw `expanded` bit (not `overlay_active`) so a
        // preview that lost its renderable diff while expanded still resets
        // instead of popping the overlay back later.
        if store.state.diff_preview.active && store.state.diff_preview.expanded {
            store.state.collapse_diff_preview_overlay();
        } else if !modal_owns_keyboard(store)
            && store.state.diff_preview.active
            && store.state.diff_preview.has_renderable_diff()
        {
            store.state.expand_diff_preview_overlay();
        } else {
            store.state.toggle_tool_output_expansion();
        }
        return KeyAction::Continue;
    }

    if is_control_char(&key, 'y') {
        // Yank: copy the last assistant reply to the clipboard. The store
        // stages the text; `flush_pending_clipboard` (called each tick from the
        // run loop) emits the OSC 52 escape sequence so the copy reaches the
        // operator's local clipboard even over SSH.
        store.copy_last_reply();
        return KeyAction::Continue;
    }

    if is_control_char(&key, 't') {
        toggle_transcript_pager(store);
        return KeyAction::Continue;
    }

    // Ctrl+P folds/unfolds the ◆ Goal banner objective. A huge pasted objective
    // (e.g. shader code) folds to one compact preview row by default; Ctrl+P
    // expands it (and re-folds). Only claimed while the active session has a
    // goal — otherwise the key falls through unswallowed so it stays free.
    // (Ctrl+P — Ctrl+G collides with browser bindings, Ctrl+E is the composer's
    // cursor-to-end-of-line, and Alt/Option+E is a dead accent key on macOS
    // unless "Option as Meta" is enabled. Ctrl+P is free and works everywhere.)
    if is_control_char(&key, 'p') {
        if app::active_session_has_goal(&store.state) {
            store.state.toggle_goal_objective_fold();
            return KeyAction::Continue;
        }
        if !modal_owns_keyboard(store) && store.state.file_picker.is_none() {
            store.open_menu(crate::menu::MenuId::from(
                crate::menu::registry::MENU_COMMAND_PALETTE,
            ));
            return KeyAction::Continue;
        }
    }

    // Modified-key composer edits are gated on no modal owning the keyboard:
    // the approval/question modals force-focus the composer, so without the
    // gate Ctrl+W / Alt+b / Shift+Enter kept mutating the hidden draft while a
    // dialog was up. Menus are NOT gated here — `handle_menu_key` routes to
    // `handle_composer_modified_key` itself where composer editing is intended
    // — EXCEPT the `@` file picker: its Esc-restore contract ("delete the
    // trigger `@`, composer back to its pre-`@` text") relies on the composer
    // being frozen while the picker is up, so a Ctrl+W leaking through here
    // would silently mutate the hidden draft and break the restore (#363).
    if store.state.focus == FocusPane::Composer
        && !modal_owns_keyboard(store)
        && store.state.file_picker.is_none()
        && handle_composer_modified_key(store, key)
    {
        return KeyAction::Continue;
    }

    if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT {
        return handle_plain_key(store, key);
    }

    if is_alt_char(&key, 'a') || is_ctrl_char(&key, 'r') {
        // Recovery key: re-open a hidden pending modal so an accidental Esc never
        // wedges the turn (DO-NOT-SHIP #1). When no hidden modal exists and Ctrl+R
        // was pressed in the composer, open fuzzy reverse-history search!
        let has_hidden_question = store
            .state
            .user_question
            .as_ref()
            .is_some_and(|picker| !picker.visible);
        let has_hidden_approval = store
            .state
            .approval
            .as_ref()
            .is_some_and(|approval| !approval.visible);
        if has_hidden_question || has_hidden_approval || is_alt_char(&key, 'a') {
            if !store.show_pending_user_question() {
                store.show_pending_approval();
            }
            return KeyAction::Continue;
        }
        if !modal_owns_keyboard(store)
            && !store.state.menu_stack.is_active()
            && store.state.focus == FocusPane::Composer
        {
            if store.state.vim_mode
                && store.state.composer_mode == crate::model::ComposerMode::Normal
            {
                store.state.redo_composer();
            } else {
                store.open_history_search();
            }
            return KeyAction::Continue;
        }
        if !store.show_pending_user_question() {
            store.show_pending_approval();
        }
        return KeyAction::Continue;
    }

    if is_alt_char(&key, 'j') {
        move_down(store);
        return KeyAction::Continue;
    }

    if is_alt_char(&key, 'k') {
        move_up(store);
        return KeyAction::Continue;
    }

    // Diff preview (Alt+V family): the always-available path, usable from ANY
    // focus. The plain `d`/`[`/`]`/`c`/`v` keys are deliberately gated on
    // `focus != Composer` (#485) — a bare letter cannot be both text and a
    // command — which leaves the composer, the most common focus, with no way
    // in. These modified binds are that way in.
    //
    // Alt+V is two-in-one: open the preview when closed, toggle
    // unified <-> side-by-side when open. Alt+C stages the selected hunk and
    // Alt+H walks them; the latter two are gated on the preview being active so
    // the binds stay free otherwise.
    //
    // NOT Alt+D — the composer readline layer claims it as
    // delete-word-forward (see the Agent Dock note below).
    //
    // Ctrl+V and Ctrl+N remain portable alternatives for terminals without
    // Option-as-Meta. Ctrl+X belongs exclusively to Send now.
    if is_alt_char(&key, 'v') || is_ctrl_char(&key, 'v') {
        if store.state.diff_preview.active {
            store.toggle_diff_view_mode();
            return KeyAction::Continue;
        }
        // `read_diff_preview_command` moves focus to Transcript so the PLAIN
        // keys become reachable. That is right for the `d` path but wrong
        // here: the point of the Alt family is that it works without leaving
        // the composer, and yanking focus mid-typing would strand the draft.
        // Restore whatever focus the user had.
        let focus_before = store.state.focus;
        let command = store.read_diff_preview_command();
        store.state.focus = focus_before;
        if let Some(command) = command {
            return KeyAction::send(command);
        }
        return KeyAction::Continue;
    }

    // Quoting is secondary; Ctrl+X is reserved for sending pending input now.
    if is_alt_char(&key, 'c') && store.state.diff_preview.active {
        // Same contract as the overlay's plain `c` (spec R6): staging lands
        // the hunk prompt in the composer, so a still-expanded overlay would
        // hide what just happened and keep swallowing plain keys over it.
        let had_context = store.state.diff_preview.selected_hunk_context().is_some();
        store.stage_selected_diff_context();
        if had_context {
            store.state.diff_preview.expanded = false;
        }
        return KeyAction::Continue;
    }

    if is_ctrl_char(&key, 'x')
        && store.state.focus == FocusPane::Composer
        && !store.state.transcript_pager_active
    {
        if let Some(command) = store.send_pending_now_command() {
            return KeyAction::send(command);
        }
        if !modal_owns_keyboard(store) && !store.state.menu_stack.is_active() {
            store.state.leader_pending_since = Some(Instant::now());
            store.state.status =
                "Leader (Ctrl+X): e=editor · y=copy code · p=palette · f=find · r=history · z=undo"
                    .into();
        }
        return KeyAction::Continue;
    }

    // ONE key, cycling. `select_next_hunk` wraps ((current + 1) % len), so a
    // single bind reaches every hunk and no "previous" key is needed.
    //
    // Alt+H, not Alt+N/Alt+M. Alt+N is already the peer-approval DENY bind
    // (see `first_blocked_peer_with_approval` below) and this arm runs first,
    // so an Alt+N here would swallow "no" exactly when a diff preview is
    // open — which is precisely when a reviewer is deciding. Alt+M is unusable
    // as a pair anyway: Ctrl+M is carriage return, so it cannot be aliased for
    // terminals without Option-as-Meta. Alt+H also dodges the macOS dead keys
    // (Option+E/I/N/U compose accents and emit nothing on their own).
    //
    // The Ctrl twin IS Ctrl+N ("next"), which does not reopen the Alt+N problem
    // above: peer-deny is bound to Alt+N only, so the two never collide. Ctrl+H
    // was unavailable anyway — the composer readline layer claims it as
    // backspace before this arm runs.
    if (is_alt_char(&key, 'h') || is_ctrl_char(&key, 'n')) && store.state.diff_preview.active {
        store.select_next_diff_hunk();
        return KeyAction::Continue;
    }

    // Agent Dock (#323): Ctrl+G/Alt+G toggles the sub-agent strip between the
    // one-line summary pill and the per-agent rows. NOT Alt+D — the composer
    // claims that as readline delete-word-forward (handle_composer_modified_key
    // runs first while the composer has focus, mini4 soak catch). Only claimed
    // while a roster exists — with no agents the strip is height-0 and the key
    // stays free.
    if (is_alt_char(&key, 'g') || is_ctrl_char(&key, 'g'))
        && !store.state.active_session_agents().is_empty()
    {
        store.state.agent_dock_collapsed = !store.state.agent_dock_collapsed;
        return KeyAction::Continue;
    }

    // #407: Alt+P / Ctrl+L — toggle the Peer Dock's collapsed state. Mirrors
    // Alt+G / Ctrl+G (agent dock) and Alt+S / Ctrl+S (sessions): Alt+P is the
    // primary bind (P = peer), with a Ctrl alias for terminals where Option
    // doesn't send Meta. The alias is Ctrl+L — NOT Ctrl+J (that is the
    // composer's portable newline, handled in `handle_composer_modified_key`
    // which runs BEFORE this arm, so a Ctrl+J bind here was dead) and NOT
    // Ctrl+P (that is the Goal-banner fold). Ctrl+L is the one genuinely-free
    // Ctrl letter left after #408: unbound in both the global arms above and
    // the composer readline map. Gated exactly like the #817 composer arm — no
    // modal or `@` file picker owning the keyboard — so the toggle can't fire
    // behind an approval/question dialog or the picker. Only claimed when peers
    // exist (durable `peer_session_meta` roster, not the transient
    // `pending_peer_kickoffs` — review F1/F3) so the keys stay free for
    // single-session users.
    if (is_alt_char(&key, 'p') || is_ctrl_char(&key, 'l'))
        && !store.state.peer_session_meta.is_empty()
        && !modal_owns_keyboard(store)
        && store.state.file_picker.is_none()
    {
        store.state.peer_dock_collapsed = !store.state.peer_dock_collapsed;
        return KeyAction::Continue;
    }

    // Peer operator console: when a peer's `[Alt+Y approve · Alt+N deny]`
    // affordance is ACTUALLY DRAWN this frame, Alt+Y approves / Alt+N denies the
    // TOPMOST such peer — addressed to that peer's own session, so the operator
    // answers it WITHOUT switching to the peer. Three visibility guards keep the
    // key from acting on an affordance the user can't see:
    //   1. no full-screen overlay / inspector covering the dock;
    //   2. no modal or `@` picker owning the keyboard;
    //   3. the peer's row is on screen at the CURRENT terminal height —
    //      `first_blocked_peer_with_approval` returns None for a collapsed,
    //      height-0, or below-the-row-cap peer.
    // The height is queried LIVE (not the cached `last_terminal_height`) so a
    // resize in the same input batch as the keypress can't act on a row that
    // just moved off-screen; the cached value is the fallback when the query
    // fails (e.g. headless CI). Alt (not plain y/n) so a peer-focused composer's
    // typed text is untouched.
    if (is_alt_char(&key, 'y') || is_alt_char(&key, 'n'))
        && !modal_owns_keyboard(store)
        && store.state.file_picker.is_none()
        && !app::wants_fullscreen_overlay(&store.state)
    {
        let terminal_height = crossterm::terminal::size()
            .map(|(_cols, rows)| rows)
            .unwrap_or(store.state.last_terminal_height);
        if let Some(peer) = store
            .state
            .first_blocked_peer_with_approval(terminal_height)
        {
            let action = if is_alt_char(&key, 'y') {
                ApprovalModalAction::ApproveRequest
            } else {
                ApprovalModalAction::DenyRequest
            };
            if let Some(command) = store.respond_peer_approval_command(&peer, action) {
                return KeyAction::send(command);
            }
            return KeyAction::Continue;
        }
    }

    // #324: Ctrl+S/Alt+S — the session switcher popup (open sessions with live-turn
    // and unread annotations). Only claimed with 2+ sessions so the key stays
    // free for single-session users. `handle_key` runs BEFORE the menu-active
    // routing, so without a guard a repeated Ctrl+S kept pushing duplicate
    // MENU_SESSIONS frames ("sessions / sessions / …"). Make it a TOGGLE and
    // never fire behind an approval/question modal.
    if (is_alt_char(&key, 's') || is_ctrl_char(&key, 's'))
        && store.state.sessions.len() >= 2
        && !modal_owns_keyboard(store)
    {
        let sessions_menu_open = store
            .state
            .menu_stack
            .active()
            .is_some_and(|frame| frame.id.as_str() == crate::menu::registry::MENU_SESSIONS);
        if sessions_menu_open {
            // Second press dismisses the switcher instead of stacking a frame.
            store.close_all_menus();
            return KeyAction::Continue;
        }
        // Open only from a clean state; if a DIFFERENT menu owns the keyboard,
        // fall through so that menu handles the key.
        if !store.state.menu_stack.is_active() {
            store.open_menu(crate::menu::MenuId::from(
                crate::menu::registry::MENU_SESSIONS,
            ));
            // Return-to-parent: opening the switcher from a peer pre-highlights the
            // parent (first main/non-peer session), so Ctrl+S → Enter drops you
            // home. `open_menu` already advanced the cursor to the first selectable
            // row; override it to the parent (which is selectable — it isn't the
            // focused peer). No-op when not on a peer.
            if let Some(parent_idx) = store.state.parent_session_row_index() {
                if let Some(frame) = store.state.menu_stack.active_mut() {
                    frame.selected_index = parent_idx;
                }
            }
            return KeyAction::Continue;
        }
    }

    KeyAction::Continue
}

fn handle_paste(store: &mut Store, text: &str) -> KeyAction {
    // A peek owns the keyboard and hides the composer; drop pastes so they can't
    // silently accumulate in the hidden draft.
    if text.is_empty() || app::agent_view_active(&store.state) {
        return KeyAction::Continue;
    }

    // The composer is a PLAIN-TEXT field. Strip styling/control noise from a paste
    // (web copies carry ANSI/CSI/OSC escapes, zero-width + format chars, CR, tabs).
    // Inserted raw, those have zero/odd display width but still occupy buffer bytes,
    // so the byte-cursor and the width-based render desync: the text fails to render
    // and backspace leaves residue (it deletes the invisible bytes, not the glyphs).
    let text = sanitize_pasted_text(text);
    if text.is_empty() {
        return KeyAction::Continue;
    }

    // Route the paste to whoever owns the keyboard, mirroring the plain-key
    // dispatch order — a paste used to bypass every modal and land invisibly
    // in the force-focused composer underneath.
    //
    // (a) The AskUserQuestion free-text "Other" box is actively capturing:
    // append there, exactly like the per-char capture arm (newlines flattened —
    // the box is single-line and Enter means "advance/submit" in the picker).
    if store
        .state
        .user_question
        .as_ref()
        .is_some_and(|picker| picker.visible)
        && store.user_question_editing_free_text()
    {
        for ch in text.chars() {
            store.user_question_push_free_text(if ch == '\n' { ' ' } else { ch });
        }
        return KeyAction::Continue;
    }

    // (b) Any other keyboard-owning modal (approval, question without its
    // free-text box active, detail viewers, activity navigator): dropping the
    // paste with a visible status beats silently editing the hidden composer.
    if modal_owns_keyboard(store) {
        store.state.status = t!("status.paste_ignored_dialog_open").into_owned();
        return KeyAction::Continue;
    }

    // (b2) Active inline history or transcript search owns paste input so
    // pasted queries refine the search instead of leaking into the composer.
    if store.state.history_search.active {
        let single_line = text.replace(['\n', '\r'], " ");
        store.state.history_search.query.push_str(&single_line);
        store.refresh_history_search_matches();
        return KeyAction::Continue;
    }
    if store.state.transcript_search.active {
        let single_line = text.replace(['\n', '\r'], " ");
        store.state.transcript_search.query.push_str(&single_line);
        store.update_transcript_search_matches();
        return KeyAction::Continue;
    }

    // (c) A searchable menu is filtering (and the composer is not the menu's
    // text target — slash-popup drafts and menu composer-edit fields still
    // paste into the composer below): extend the search query, the same target
    // the plain-char capture arm feeds.
    if store.state.menu_stack.is_active()
        && !slash_help_capture_active(store)
        && !menu_composer_edit_active(store)
        && active_menu_searchable(store)
    {
        append_active_menu_search_text(store, &text);
        return KeyAction::Continue;
    }

    // (d) Default: the composer. A paste is literal text and must NEVER trigger
    // a slash command — a pasted file path ("/Users/...") or multi-line snippet
    // beginning with '/' is not a command. Unlike a typed leading '/', we do
    // not open the slash-command menu here. (Regression: pasting a path
    // opened/ran the slash menu.)
    store.state.insert_pasted_text(&text);
    store.state.focus = FocusPane::Composer;

    // Only keep an ALREADY-open slash search in sync (e.g. the user typed '/' to
    // open the menu, then pasted an argument); never open it from a paste.
    if store.state.menu_stack.is_active() && slash_help_menu_active(store) {
        sync_slash_help_search_query(store);
    }

    KeyAction::Continue
}

/// Reduce pasted text to the plain text the composer can render. Strips ANSI/CSI/OSC
/// escape sequences and control + zero-width/format chars (which web copies carry and
/// which desync the byte-cursor from the width-based render), normalizes CR/CRLF to
/// LF, and turns tabs into a space. Newlines are kept (the composer is multi-line).
fn sanitize_pasted_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.peek() {
                // CSI: ESC [ ... <final byte 0x40..=0x7e>
                Some('[') => {
                    chars.next();
                    while let Some(&n) = chars.peek() {
                        chars.next();
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... terminated by BEL or ESC \
                Some(']') => {
                    chars.next();
                    while let Some(&n) = chars.peek() {
                        chars.next();
                        if n == '\u{7}' {
                            break;
                        }
                        if n == '\u{1b}' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                // Other two-char ESC sequence (e.g. ESC + a letter): drop both.
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            // 8-bit C1 CSI (U+009B) / OSC (U+009D): the single-char forms of ESC[
            // and ESC]. Drop the whole sequence, not just the introducer (else the
            // params/text like "31m…" leak into the composer).
            '\u{9b}' => {
                while let Some(&n) = chars.peek() {
                    chars.next();
                    if ('\u{40}'..='\u{7e}').contains(&n) {
                        break;
                    }
                }
            }
            '\u{9d}' => {
                while let Some(&n) = chars.peek() {
                    chars.next();
                    if n == '\u{7}' || n == '\u{9c}' {
                        break;
                    }
                    if n == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            '\n' => out.push('\n'),
            // CR / CRLF -> single LF (web copies often use \r\n).
            '\r' => {
                out.push('\n');
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            '\t' => out.push(' '),
            // Unicode line / paragraph separators -> newline (composer is multi-line).
            '\u{2028}' | '\u{2029}' => out.push('\n'),
            // Invisible / non-rendering format codepoints (zero-width, bidi controls,
            // variation selectors, BOM, ...). Inserted raw they have zero/odd display
            // width but still occupy buffer bytes, so the byte-cursor desyncs from the
            // width-based render: text fails to render and backspace leaves residue.
            c if is_invisible_format_char(c) => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Invisible / non-rendering format codepoints that rich (HTML) clipboard copies
/// carry: zero-width spaces & joiners, bidi (Trojan-Source) controls, variation
/// selectors, BOM, interlinear-annotation marks, and tag chars. The plain-text
/// composer can't render these — raw, they desync the byte-cursor from the
/// width-based render. Mirrors codex's curated strip set
/// (codex-rs/tui/src/terminal_title.rs::is_disallowed_terminal_title_char), widened
/// to the full tags / variation-selectors-supplement plane.
fn is_invisible_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'                    // soft hyphen
            | '\u{034f}'              // combining grapheme joiner
            | '\u{061c}'              // arabic letter mark
            | '\u{115f}'..='\u{1160}' // hangul choseong/jungseong fillers
            | '\u{17b4}'..='\u{17b5}' // khmer inherent vowels (invisible)
            | '\u{180b}'..='\u{180e}' // mongolian free variation selectors + vowel sep
            | '\u{200b}'..='\u{200f}' // ZWSP, ZWNJ, ZWJ, LRM, RLM
            | '\u{202a}'..='\u{202e}' // bidi embedding / override
            | '\u{2060}'..='\u{206f}' // word joiner, invisibles, deprecated format
            | '\u{3164}'              // hangul filler
            | '\u{fe00}'..='\u{fe0f}' // variation selectors
            | '\u{feff}'              // BOM / zero-width no-break space
            | '\u{ffa0}'              // halfwidth hangul filler
            | '\u{fff9}'..='\u{fffb}' // interlinear annotation
            | '\u{1bca0}'..='\u{1bca3}' // shorthand format controls
            | '\u{1d173}'..='\u{1d17a}' // musical symbol formatting
            | '\u{e0000}'..='\u{e0fff}' // tags + variation selectors supplement
    )
}

/// Keyboard handler for the full-screen sub-agent peek. Reached from
/// `handle_key` only while `agent_view_active` — i.e. the peek is the active
/// surface — so it runs ahead of every composer / Ctrl / paste path and the peek
/// can safely OWN the keyboard. Navigation and scroll act; Ctrl+C / Ctrl+Q are
/// already handled upstream in `handle_key`; every other key is swallowed so it
/// can't reach the composer hidden behind the overlay.
fn handle_agent_peek_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    // Ctrl+R/Alt+A stays a global recovery valve even while peeking: re-show a hidden
    // pending question/approval. A hidden modal does NOT make the peek yield
    // (nothing is visible to render), so without this the peek would swallow the
    // one key that recovers it. Once re-shown the modal is visible, the peek
    // yields, and the modal owns the keyboard.
    if is_alt_char(&key, 'a') || is_ctrl_char(&key, 'r') {
        if !store.show_pending_user_question() {
            store.show_pending_approval();
        }
        return KeyAction::Continue;
    }
    match key.code {
        // Cycle to the next / previous target (wrapping through `main`).
        // #334 (Phase 2): after landing on a sub-agent, pull its full output so
        // the detail view renders `final_output`, not just the streamed tail.
        KeyCode::Tab => {
            store.state.select_next_chat_view();
            if let Some(command) = store.agent_view_output_fetch_command() {
                return KeyAction::send(command);
            }
        }
        KeyCode::BackTab => {
            store.state.select_prev_chat_view();
            if let Some(command) = store.agent_view_output_fetch_command() {
                return KeyAction::send(command);
            }
        }
        // Leave the peek back to the inline chat.
        KeyCode::Esc => {
            store
                .state
                .set_chat_view(crate::model::ChatViewTarget::Main);
        }
        // Scroll the agent output via its own from-bottom offset.
        KeyCode::Up => store.state.scroll_agent_view_up(1),
        KeyCode::Down => store.state.scroll_agent_view_down(1),
        KeyCode::PageUp => store.state.scroll_agent_view_up(8),
        KeyCode::PageDown => store.state.scroll_agent_view_down(8),
        KeyCode::Home => store.state.scroll_agent_view_up(usize::MAX),
        KeyCode::End => store.state.scroll_agent_view_down(usize::MAX),
        // #335 (Phase 3): cancel the viewed sub-agent (no-op if it is already
        // terminal or the backend can't interrupt).
        KeyCode::Char('x') => {
            if let Some(command) = store.interrupt_viewed_agent_command() {
                return KeyAction::send(command);
            }
        }
        // Everything else (text, Enter, Backspace, `/`, Vim keys, …) is swallowed.
        _ => {}
    }
    KeyAction::Continue
}

fn handle_plain_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    if store
        .state
        .approval
        .as_ref()
        .is_some_and(|approval| approval.visible)
    {
        return handle_approval_modal_key(store, key);
    }

    if store
        .state
        .user_question
        .as_ref()
        .is_some_and(|picker| picker.visible)
    {
        return handle_user_question_key(store, key);
    }

    if store.state.swarm_cockpit.active {
        return handle_swarm_cockpit_key(store, key);
    }

    if store.state.artifact_picker.active {
        return handle_artifact_picker_key(store, key);
    }

    if store.state.activity_navigator.active {
        return handle_activity_navigator_key(store, key);
    }

    if store.state.task_output.active {
        return handle_task_output_key(store, key);
    }

    if store.state.artifact_detail.active {
        return handle_artifact_detail_key(store, key);
    }

    if store.state.thread_graph_detail.active {
        return handle_thread_graph_detail_key(store, key);
    }

    if store.state.turn_state_detail.active {
        return handle_turn_state_detail_key(store, key);
    }

    // Expanded (Ctrl+O) diff preview is a full-screen overlay; give it the
    // same modal scrolling keys as the other detail panes before any
    // composer/focus routing sees the key. LAST among the modals — every
    // other modal takes keys ahead of it, matching the render order where the
    // overlay draws beneath them.
    if store.state.diff_preview.overlay_active() {
        return handle_diff_preview_key(store, key);
    }

    if store.state.menu_stack.is_active() {
        return handle_menu_key(store, key);
    }

    // Vim modal editing: only after every overlay/menu has had its say, so Vim
    // never hijacks their keys. No-op (returns None) unless Vim is enabled and
    // the composer is focused.
    if let Some(action) = handle_composer_vim_key(store, &key) {
        return action;
    }

    if key.code == KeyCode::Tab
        && key.modifiers.is_empty()
        && store.state.focus == FocusPane::Composer
        && !store.state.transcript_pager_active
        && store.state.active_turn().is_some()
        && !store.state.composer.trim().is_empty()
    {
        return store
            .queue_composer_command()
            .map_or(KeyAction::Continue, KeyAction::send);
    }

    match key.code {
        // Tab / Shift+Tab ENTER the sub-agent peek from the inline chat: they
        // cycle the main pane across `[main, …running sub-agents]` and select as
        // they move, repurposing Tab away from the now-disabled side-panel focus
        // cycle. Gated to the inline composer (not the pager or an inspector
        // pane) so a peek is only entered from a clean inline state; once a peek
        // is active `handle_agent_peek_key` owns Tab (this arm is unreachable
        // then). No-op when the session has no sub-agents.
        KeyCode::Tab
            if store.state.focus == FocusPane::Composer && !store.state.transcript_pager_active =>
        {
            store.state.select_next_chat_view();
            // #334 (Phase 2): pull the child's full output when the peek opens.
            if let Some(command) = store.agent_view_output_fetch_command() {
                return KeyAction::send(command);
            }
        }
        KeyCode::BackTab
            if store.state.focus == FocusPane::Composer && !store.state.transcript_pager_active =>
        {
            if !store.state.active_session_agents().is_empty() {
                store.state.select_prev_chat_view();
                if let Some(command) = store.agent_view_output_fetch_command() {
                    return KeyAction::send(command);
                }
            } else {
                store.cycle_coding_mode();
            }
        }
        // Esc clears a stale peek selection (an `Agent(id)` whose agent has
        // vanished, so `agent_view_active` is false and this handler — not
        // `handle_agent_peek_key` — sees the key). A live peek's Esc is handled
        // upstream in `handle_key`.
        KeyCode::Esc if store.state.chat_view != crate::model::ChatViewTarget::Main => {
            store
                .state
                .set_chat_view(crate::model::ChatViewTarget::Main);
        }
        KeyCode::Esc if store.state.transcript_pager_active => {
            store.state.exit_transcript_pager();
        }
        // An open diff preview owns Esc: close the surface AND return focus.
        // This must sit ABOVE the side-pane arm below, which only refocuses.
        // Without it `diff_preview.active` stays set forever — `close_modal`'s
        // `diff_preview.close()` is unreachable from the keyboard whenever the
        // diff is the only active surface (its ladder returns early on any
        // visible approval/question/detail pane first), so a stuck `active`
        // bit would keep the `d` arm hijacking the letter for the rest of the
        // session.
        KeyCode::Esc if store.state.diff_preview.active => {
            store.state.diff_preview.close();
            store.state.focus = FocusPane::Composer;
        }
        // Side-pane focus (reachable via `/ps` / `!cmd`, and via the diff
        // preview above, now that Tab no longer cycles panes): Esc simply
        // returns focus to the composer. Without this arm the plain-Esc
        // handler below would fire and INTERRUPT a running turn — a
        // destructive exit from a read-only inspection pane (codex
        // final-gate P2).
        KeyCode::Esc if store.state.focus != FocusPane::Composer => {
            store.state.focus = FocusPane::Composer;
        }
        // Shell-escape mode (#364): Esc cancels the `!` draft — never runs it,
        // never interrupts the turn. The NEXT Esc (composer now plain/empty)
        // falls through to the ordinary interrupt semantics below.
        KeyCode::Esc if store.shell_escape_mode_active() => {
            store.cancel_shell_escape_mode();
        }
        KeyCode::Esc => {
            if store.state.active_turn().is_some() {
                let command = if store.state.has_pending_messages() {
                    store.interrupt_staged_command()
                } else {
                    store.interrupt_command()
                };
                if let Some(command) = command {
                    return KeyAction::send(command);
                }
            } else if store.active_session_phantom_in_progress() {
                // task-esc-reconciles-phantom-turn: no live turn but the chip
                // says Working — the store's interrupt path owns the recovery
                // (evidence → drain; else probe; else the user's repeated Esc
                // is the decision). Without this arm the phantom shape was
                // exactly the case the branch above skipped.
                if let Some(command) = store.interrupt_command() {
                    return KeyAction::send(command);
                }
            } else if let Some(command) = store.cancel_running_background_task_command() {
                // No live foreground turn, but a spawn_only background task
                // (deep_research / run_pipeline / sub-agent orchestration) is
                // still running: the foreground turn already finished and
                // handed off, so `active_turn()` is None and the interrupt path
                // above is a no-op. Esc should still stop the work, so cancel
                // the first running background task — independent of the
                // Tasks-pane selection, which may sit on an older completed
                // task. The command builder returns None (falling through to
                // refocus) when nothing is cancellable or the server doesn't
                // advertise task control.
                return KeyAction::send(command);
            }
            store.state.focus = FocusPane::Composer;
        }
        KeyCode::Char('q') if store.state.focus != FocusPane::Composer => {
            return KeyAction::Quit;
        }
        KeyCode::Char('j') if store.state.focus != FocusPane::Composer => {
            move_down(store);
        }
        KeyCode::Char('k') if store.state.focus != FocusPane::Composer => {
            move_up(store);
        }
        KeyCode::Down if store.state.transcript_pager_active => {
            store.state.scroll_transcript_down(1);
        }
        KeyCode::Up if store.state.transcript_pager_active => {
            store.state.scroll_transcript_up(1);
        }
        // In the composer, Up/Down move the cursor between logical lines; at the
        // first/last line they fall back to the existing transcript scroll so
        // that affordance isn't lost.
        KeyCode::Down if store.state.focus == FocusPane::Composer => {
            // Mirror of Up: while browsing, step to a newer entry first (past the
            // newest, recall_next returns an empty draft); recall_next returns
            // None once the entry is edited, then ordinary cursor movement
            // resumes. Otherwise move the cursor down a line and, only at the
            // last line, try newer history then transcript scroll.
            let current = store.state.composer.clone();
            if store.state.composer_history.is_navigating() {
                if let Some(text) = store.state.composer_history.recall_next(&current) {
                    store.state.set_composer_text(text);
                } else if !store.state.move_composer_cursor_down() {
                    store.state.scroll_transcript_down(1);
                }
            } else if !store.state.move_composer_cursor_down() {
                match store.state.composer_history.recall_next(&current) {
                    Some(text) => store.state.set_composer_text(text),
                    None => store.state.scroll_transcript_down(1),
                }
            }
        }
        KeyCode::Up if store.state.focus == FocusPane::Composer => {
            // While browsing history, Up steps to an older entry FIRST, so a
            // recalled multiline entry doesn't trap the cursor inside it;
            // recall_prev returns None once the entry is edited, and ordinary
            // cursor movement resumes. Otherwise move the cursor up a line and,
            // only at the first line, try history (empty composer) then scroll.
            let current = store.state.composer.clone();
            if store.state.composer_history.is_navigating() {
                if let Some(text) = store.state.composer_history.recall_prev(&current) {
                    store.state.set_composer_text(text);
                } else if !store.state.move_composer_cursor_up() {
                    store.state.scroll_transcript_up(1);
                }
            } else if !store.state.move_composer_cursor_up() {
                match store.state.composer_history.recall_prev(&current) {
                    Some(text) => store.state.set_composer_text(text),
                    None => store.state.scroll_transcript_up(1),
                }
            }
        }
        KeyCode::Down => {
            move_down(store);
        }
        KeyCode::Up => {
            move_up(store);
        }
        KeyCode::PageDown if btw_aside_open(&store.state) => {
            scroll_open_btw_aside(store, 8);
        }
        KeyCode::PageUp if btw_aside_open(&store.state) => {
            scroll_open_btw_aside(store, -8);
        }
        KeyCode::PageDown => match store.state.focus {
            FocusPane::Workspace => store.state.workspace.scroll_down(8),
            FocusPane::Git => store.state.git.scroll_down(8),
            _ => store.state.scroll_transcript_down(8),
        },
        KeyCode::PageUp => match store.state.focus {
            FocusPane::Workspace => store.state.workspace.scroll_up(8),
            FocusPane::Git => store.state.git.scroll_up(8),
            // In the inline chat flow PageUp can only reach the live tail —
            // committed history lives in native scrollback — so the first
            // press opens the pager (at the bottom) instead; inside the pager
            // it pages through the full transcript.
            _ => {
                if store.state.scroll_mode != crate::cli::ScrollMode::Sticky
                    && transcript_pager_available(&store.state)
                {
                    store.state.enter_transcript_pager();
                } else {
                    store.state.scroll_transcript_up(8);
                }
            }
        },
        KeyCode::End => match store.state.focus {
            FocusPane::Workspace => store.state.workspace.scroll = 0,
            FocusPane::Git => store.state.git.scroll = 0,
            FocusPane::Composer => store.state.move_composer_cursor_line_end(),
            _ => store.state.scroll_transcript_to_latest(),
        },
        KeyCode::Home if store.state.focus == FocusPane::Composer => {
            store.state.move_composer_cursor_line_start();
        }
        KeyCode::Left if store.state.focus == FocusPane::Composer => {
            store.state.move_composer_cursor_left();
        }
        KeyCode::Right if store.state.focus == FocusPane::Composer => {
            store.state.move_composer_cursor_right();
        }
        KeyCode::Delete if store.state.focus == FocusPane::Composer => {
            store.state.delete_composer_next_char();
        }
        KeyCode::Backspace if store.state.focus == FocusPane::Composer => {
            store.state.delete_composer_prev_char();
        }
        KeyCode::Enter if store.state.focus == FocusPane::Composer => {
            return handle_composer_enter(store);
        }
        KeyCode::Char('o') if store.state.focus == FocusPane::Tasks => {
            if let Some(command) = store.read_task_output_command() {
                return KeyAction::send(command);
            }
        }
        KeyCode::Char('x') if store.state.focus == FocusPane::Tasks => {
            if let Some(command) = store.cancel_task_command() {
                return KeyAction::send(command);
            }
        }
        // Diff-view keys: two gates must both pass —
        //   1. diff_preview.active: the diff pane is open (set by
        //      open_loading, cleared by close/Esc). Without this the keys
        //      fall through to the composer as text input.
        //   2. focus != Composer: the user is NOT typing in the composer.
        //      Without this, typing `v`, `c`, `[`, `]` into the composer
        //      would hijack the keys instead of inserting characters.
        // Previously these were gated on focus alone, which made them dead
        // because focus never leaves Composer in normal use (Tab cycles
        // sub-agent peek, not panes). The diff_preview.active gate makes
        // them available from ANY non-composer pane (Transcript, Git, etc).
        // `d` opens the diff preview (first press) and re-reads it (while
        // already open). The approval modal has its own `d` arm upstream
        // (handle_approval_key), so this arm only fires outside the modal.
        // `focus != Composer` gates BOTH paths. Putting it only on the
        // open path (and letting a bare `diff_preview.active` reach the
        // reload path) makes the letter `d` untypeable while a preview is
        // open: `c` returns focus to the composer without closing the
        // preview, as do approval arrival and file-mutation events, so
        // typing "done" yields "one" and yanks focus to the transcript.
        KeyCode::Char('d')
            if store.state.focus != FocusPane::Composer
                && (store.state.diff_preview.active
                    || store.state.active_diff_preview_id().is_some()) =>
        {
            if let Some(command) = store.read_diff_preview_command() {
                return KeyAction::send(command);
            }
        }
        KeyCode::Char(']')
            if store.state.diff_preview.active && store.state.focus != FocusPane::Composer =>
        {
            store.select_next_diff_hunk();
        }
        KeyCode::Char('[')
            if store.state.diff_preview.active && store.state.focus != FocusPane::Composer =>
        {
            store.select_prev_diff_hunk();
        }
        KeyCode::Char('c')
            if store.state.diff_preview.active && store.state.focus != FocusPane::Composer =>
        {
            store.stage_selected_diff_context();
        }
        KeyCode::Char('v')
            if store.state.diff_preview.active && store.state.focus != FocusPane::Composer =>
        {
            store.toggle_diff_view_mode();
        }
        KeyCode::Char(ch) => {
            // Store-level composer input: inserts the char and runs the prefix
            // triggers (`/` slash popup, `!` shell-escape hint #364, `@` file
            // picker #363) so the trigger decisions stay store-testable.
            store.handle_composer_char_input(ch);
        }
        _ => {}
    }

    KeyAction::Continue
}

fn handle_activity_navigator_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    match key.code {
        KeyCode::Esc if store.state.activity_navigator.search_active => {
            store.state.activity_navigator.search_active = false;
        }
        KeyCode::Esc => {
            store.state.activity_navigator.close();
        }
        KeyCode::Down | KeyCode::Char('j') if !store.state.activity_navigator.search_active => {
            let len = app::activity_navigator_model(&store.state).rows.len();
            store.state.activity_navigator.select_next(len);
        }
        KeyCode::Up | KeyCode::Char('k') if !store.state.activity_navigator.search_active => {
            store.state.activity_navigator.select_prev();
        }
        KeyCode::Tab | KeyCode::Char('f') if !store.state.activity_navigator.search_active => {
            store.state.activity_navigator.cycle_filter();
        }
        KeyCode::Char('/') if !store.state.activity_navigator.search_active => {
            store.state.activity_navigator.search_active = true;
        }
        KeyCode::Backspace if store.state.activity_navigator.search_active => {
            store.state.activity_navigator.pop_query_char();
        }
        KeyCode::Delete if store.state.activity_navigator.search_active => {
            store.state.activity_navigator.clear_query();
        }
        KeyCode::Enter => {
            if let Some(session_id) = app::selected_activity_navigator_session(&store.state)
                && let Some(idx) = store
                    .state
                    .sessions
                    .iter()
                    .position(|session| session.id == session_id)
            {
                // Full switch bundle (drafts, staged-message stash, task/scroll
                // resets) — a bare `selected_session` assignment here left the
                // OLD session's staged prompts on the active queue, so a later
                // terminal event would submit them into the newly selected
                // session (codex P1 on the per-session staged-queue fix).
                store.switch_selected_session_locally(idx);
                store.state.status = t!(
                    "status.activity_navigator_selected_session",
                    title = store.state.sessions[idx].title.clone()
                )
                .into_owned();
            }
        }
        KeyCode::Char(ch) if store.state.activity_navigator.search_active => {
            store.state.activity_navigator.push_query_char(ch);
        }
        KeyCode::Char(ch) if !ch.is_control() => {
            store.state.activity_navigator.start_search_with_char(ch);
        }
        _ => {}
    }

    KeyAction::Continue
}

fn handle_composer_modified_key(store: &mut Store, key: KeyEvent) -> bool {
    // Shift+Enter is the primary, most intuitive newline key. It only reaches
    // the app when the terminal reports the modifier (the Kitty keyboard
    // protocol, or terminals like Warp that map it directly); otherwise plain
    // Enter is indistinguishable and submits, which is why Ctrl+J is the
    // portable fallback. Handled here, before the Enter→submit arm.
    if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT) {
        store.state.insert_composer_text("\n");
        return true;
    }

    if key.modifiers.contains(KeyModifiers::ALT) {
        match key.code {
            // Alt+Enter also inserts a newline where the terminal reports it as
            // Enter+ALT (e.g. iTerm2). Some terminals (Warp) send Option+Enter
            // as ESC+CR instead, where it can't be caught — use Shift+Enter or
            // Ctrl+J there.
            KeyCode::Enter => {
                store.state.insert_composer_text("\n");
                return true;
            }
            KeyCode::Char('b') | KeyCode::Left => {
                store.state.move_composer_cursor_prev_word();
                return true;
            }
            KeyCode::Char('f') | KeyCode::Right => {
                store.state.move_composer_cursor_next_word();
                return true;
            }
            KeyCode::Char('d') => {
                store.state.delete_composer_next_word();
                return true;
            }
            KeyCode::Backspace => {
                store.state.delete_composer_prev_word();
                return true;
            }
            KeyCode::Char('z') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                store.state.redo_composer();
                return true;
            }
            KeyCode::Char('Z') => {
                store.state.redo_composer();
                return true;
            }
            KeyCode::Char('z') => {
                store.state.undo_composer();
                return true;
            }
            KeyCode::Char('Y') => {
                store.state.yank_composer_kill_ring();
                return true;
            }
            _ => {}
        }
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            // Ctrl+J is a literal line feed and works in every terminal (no
            // Kitty/modifyOtherKeys needed), so it is the portable newline key
            // alongside Alt+Enter. (Terminals that fold Ctrl+J into Enter will
            // submit instead — Alt+Enter is the fallback there.)
            KeyCode::Char('j') => {
                store.state.insert_composer_text("\n");
                return true;
            }
            KeyCode::Char('a') | KeyCode::Home => {
                store.state.move_composer_cursor_line_start();
                return true;
            }
            KeyCode::Char('e') | KeyCode::End => {
                store.state.move_composer_cursor_line_end();
                return true;
            }
            KeyCode::Char('b') | KeyCode::Left => {
                store.state.move_composer_cursor_left();
                return true;
            }
            KeyCode::Char('f') | KeyCode::Right => {
                store.state.move_composer_cursor_right();
                return true;
            }
            KeyCode::Char('w') => {
                store.state.delete_composer_prev_word();
                return true;
            }
            KeyCode::Char('d') | KeyCode::Delete => {
                store.state.delete_composer_next_char();
                return true;
            }
            KeyCode::Char('h') | KeyCode::Backspace => {
                store.state.delete_composer_prev_char();
                return true;
            }
            KeyCode::Char('k') => {
                store.state.kill_composer_to_line_end();
                return true;
            }
            KeyCode::Char('_') => {
                store.state.undo_composer();
                return true;
            }
            _ => {}
        }
    }

    false
}

/// Vim modal editing for the composer (pragmatic subset). Returns `Some` when
/// the key was consumed, `None` to fall through to the normal composer/global
/// handling. No-op unless `vim_mode` is on and the composer is focused — so
/// non-Vim users (and every overlay, which is checked earlier) are unaffected.
fn handle_composer_vim_key(store: &mut Store, key: &KeyEvent) -> Option<KeyAction> {
    use crate::model::ComposerMode;

    if !store.state.vim_mode || store.state.focus != FocusPane::Composer {
        return None;
    }

    // Insert mode behaves like a plain field; only Esc is special (→ Normal).
    if store.state.composer_mode == ComposerMode::Insert {
        if key.code == KeyCode::Esc {
            store.state.composer_mode = ComposerMode::Normal;
            store.state.composer_vim_pending = None;
            return Some(KeyAction::Continue);
        }
        return None;
    }

    // ----- Normal mode -----
    // Enter still submits: fall through to the Enter→submit arm.
    if key.code == KeyCode::Enter {
        store.state.composer_vim_pending = None;
        return None;
    }
    // Esc with a pending operator clears it and stays in Normal. Without one,
    // fall through (None) to the global Esc arms: Esc in Normal mode is a vim
    // no-op, but globally it interrupts the running turn, cancels a background
    // task, or exits the transcript pager — swallowing it here made vim mode
    // permanently eat all of those.
    if key.code == KeyCode::Esc {
        if store.state.composer_vim_pending.take().is_some() {
            return Some(KeyAction::Continue);
        }
        return None;
    }
    // Non-character keys (arrows, etc.) fall through so they keep moving the
    // cursor via the normal composer arms.
    let KeyCode::Char(c) = key.code else {
        return None;
    };

    // Resolve a pending two-key sequence (gg / dd / dw / cc).
    if let Some(pending) = store.state.composer_vim_pending.take() {
        match (pending, c) {
            ('g', 'g') => store.state.move_composer_cursor_buffer_start(),
            ('d', 'd') => store.state.delete_composer_line(),
            ('d', 'w') => store.state.delete_composer_word_forward(),
            ('c', 'c') => {
                store.state.clear_composer_line();
                store.state.composer_mode = ComposerMode::Insert;
            }
            // Unknown sequence — pending already cleared, swallow the key.
            _ => {}
        }
        return Some(KeyAction::Continue);
    }

    // `!` on an EMPTY composer is the shell-escape trigger (#364), not vim
    // text entry: fall through (None) so the plain-char arm runs the prefix
    // trigger (inserts the `!`, surfaces the cwd hint), and flip to Insert so
    // the command text can be typed — mirroring the plain-composer flow.
    // Normal mode swallowing it made `!` silently dead for vim users after
    // any reflexive Esc ("`!` stopped working"). Only on empty: mid-text `!`
    // stays a swallowed Normal-mode key (text entry requires Insert), and a
    // pending operator above still owns the key (`d!` never triggers).
    if c == '!' && store.state.composer.is_empty() {
        store.state.composer_mode = ComposerMode::Insert;
        return None;
    }

    match c {
        // Motions.
        'h' => store.state.move_composer_cursor_left(),
        'l' => store.state.move_composer_cursor_right(),
        'j' => {
            store.state.move_composer_cursor_down();
        }
        'k' => {
            store.state.move_composer_cursor_up();
        }
        '0' => store.state.move_composer_cursor_line_start(),
        '$' => store.state.move_composer_cursor_line_end(),
        'w' => store.state.move_composer_cursor_word_forward(),
        'b' => store.state.move_composer_cursor_prev_word(),
        'e' => store.state.move_composer_cursor_word_end(),
        'G' => store.state.move_composer_cursor_buffer_end(),
        // Edits.
        'x' => store.state.delete_composer_next_char(),
        'u' => {
            store.state.undo_composer();
        }
        // Operator/jump prefixes — wait for the second key.
        'g' | 'd' | 'c' => store.state.composer_vim_pending = Some(c),
        // Enter Insert mode (positioning variants).
        'i' => store.state.composer_mode = ComposerMode::Insert,
        'a' => {
            store.state.move_composer_cursor_right();
            store.state.composer_mode = ComposerMode::Insert;
        }
        'A' => {
            store.state.move_composer_cursor_line_end();
            store.state.composer_mode = ComposerMode::Insert;
        }
        'I' => {
            store.state.move_composer_cursor_line_start();
            store.state.composer_mode = ComposerMode::Insert;
        }
        'o' => {
            store.state.open_composer_line_below();
            store.state.composer_mode = ComposerMode::Insert;
        }
        'O' => {
            store.state.open_composer_line_above();
            store.state.composer_mode = ComposerMode::Insert;
        }
        // Any other key in Normal mode is swallowed (never inserts text).
        _ => {}
    }
    Some(KeyAction::Continue)
}

/// Whether the active session has a `/btw` overlay on screen (so PageUp/PageDown
/// scroll it instead of the transcript). The overlay is non-modal — it floats
/// over the live tail — so it takes the paging keys only while present.
fn btw_aside_open(state: &crate::model::AppState) -> bool {
    state
        .active_session()
        .is_some_and(|session| state.btw_aside_for(&session.id).is_some())
}

/// Scroll the active session's `/btw` overlay by `delta` rows (render clamps to
/// the true content max).
fn scroll_open_btw_aside(store: &mut Store, delta: i32) {
    if let Some(session_id) = store
        .state
        .active_session()
        .map(|session| session.id.clone())
    {
        store.state.nudge_btw_scroll(&session_id, delta);
    }
}

fn handle_composer_enter(store: &mut Store) -> KeyAction {
    // Codex-style dialog dismissal: Enter on an EMPTY composer closes the
    // `/btw` aside pane and returns to the live session (submitting a real
    // prompt already dismisses it via `clear_settled_btw_aside`). Codex's
    // bottom-pane views close on plain Enter; the aside is non-modal, so the
    // empty-composer guard keeps Enter-to-send untouched.
    if store.state.composer.is_empty() {
        let dismissed = store
            .state
            .active_session()
            .map(|session| session.id.clone())
            .is_some_and(|session_id| store.state.dismiss_btw_aside(&session_id));
        if dismissed {
            store.state.status = t!("app.btw.closed").into_owned();
            return KeyAction::Continue;
        }
    }
    let command = store.compose_command();
    if store.state.exit_requested {
        KeyAction::Quit
    } else {
        command.map_or(KeyAction::Continue, KeyAction::send)
    }
}

fn handle_menu_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    if menu_composer_edit_active(store) {
        if handle_composer_modified_key(store, key) {
            return KeyAction::Continue;
        }
        match key.code {
            KeyCode::Esc => {
                store.state.set_composer_text("");
            }
            KeyCode::Backspace => {
                store.state.delete_composer_prev_char();
            }
            KeyCode::Delete => {
                store.state.delete_composer_next_char();
            }
            KeyCode::Home => {
                store.state.move_composer_cursor_line_start();
            }
            KeyCode::End => {
                store.state.move_composer_cursor_line_end();
            }
            KeyCode::Left => {
                store.state.move_composer_cursor_left();
            }
            KeyCode::Right => {
                store.state.move_composer_cursor_right();
            }
            KeyCode::Enter => {
                return handle_composer_enter(store);
            }
            // The page keys are not composer edits, and the preview pane is on
            // screen behind this draft — scroll it rather than swallowing them.
            // (`<`/`>` are NOT bound here: in this branch a character is text.)
            KeyCode::PageUp => {
                scroll_menu_preview(store, -(preview_layout::PREVIEW_SCROLL_STEP as isize));
            }
            KeyCode::PageDown => {
                scroll_menu_preview(store, preview_layout::PREVIEW_SCROLL_STEP as isize);
            }
            KeyCode::Char(ch) => {
                store.state.insert_composer_char(ch);
            }
            _ => {}
        }
        return KeyAction::Continue;
    }

    // Numeric shortcuts: menus RENDER a "1".."9" column but had no dispatch
    // arm, so the advertised digit was dead — and in searchable menus it
    // corrupted the filter instead. Resolve the digit against the ACTIVE
    // (already search-filtered) spec and accept the item exactly like Enter.
    // Deliberately after slash-help capture (digits there are composer
    // filter/argument text) and skipped when no enabled item advertises the
    // digit, so it falls through to the existing search-capture behavior.
    if let KeyCode::Char(ch) = key.code
        // Unmodified digits only: some terminals report Shift+digit as
        // Char(digit)+SHIFT, and handle_key routes SHIFT through the
        // plain-key path — shifted input in a searchable menu must filter,
        // not fire the shortcut (codex P3).
        && key.modifiers.is_empty()
        && !slash_help_capture_active(store)
        && let Some(index) = active_menu_digit_shortcut_index(store, ch)
    {
        if let Some(frame) = store.state.menu_stack.active_mut() {
            frame.selected_index = index;
        }
        let command = store.accept_active_menu_item();
        if store.state.exit_requested {
            return KeyAction::Quit;
        }
        if let Some(command) = command {
            return KeyAction::send(command);
        }
        return KeyAction::Continue;
    }

    match key.code {
        // `@` file picker (#363): Esc closes WITHOUT inserting and removes the
        // auto-typed `@`, restoring the composer to its pre-`@` text.
        KeyCode::Esc if file_picker_menu_active(store) => {
            store.cancel_composer_file_picker();
        }
        KeyCode::Esc => {
            // Esc on the slash popup dismisses its composer draft too (the
            // token that opened/filtered it — codex's dismiss semantics).
            // Leaving "/the" behind made the NEXT `/` append into it instead
            // of reopening the popup, and read as a user draft to the settled
            // interrupt-restore's menu-close retry (which must never clobber
            // real text). Cleared BEFORE the close so that retry sees the
            // empty composer it needs.
            //
            // Scoped to the popup's OWN token: once the draft carries
            // arguments the composer holds the user's work, not the popup's,
            // and dismissing the autocomplete must not destroy it.
            if slash_help_capture_active(store) && slash_help_draft_is_bare_token(store) {
                store.state.set_composer_text("");
            }
            // Esc closes/backs out of menus, EXCEPT the root onboarding wizard
            // step while onboarding is in progress: that menu is only auto-opened
            // on first launch, so closing it would strand the user (issue #5).
            store.handle_menu_escape();
        }
        KeyCode::Backspace if slash_help_capture_active(store) => {
            // Covers the bare `/` too (capture is active from the first char),
            // so Backspace can still delete an accidental slash — the
            // `menu_composer_edit_active` branch no longer handles it.
            store.state.delete_composer_prev_char();
            if store.state.composer.starts_with('/') {
                sync_slash_help_search_query(store);
            } else {
                // Backspaced away the bare `/`: the slash draft is gone, so
                // close the popup instead of leaving it open over an empty
                // composer.
                store.close_menu();
            }
        }
        KeyCode::Backspace if active_menu_search_has_query(store) => {
            delete_active_menu_search_prev_char(store);
        }
        // Backspacing past an EMPTY picker filter deletes the `@` that opened
        // it and closes the picker — the same dismiss the slash popup performs
        // when the bare `/` is backspaced away.
        KeyCode::Backspace if file_picker_menu_active(store) => {
            store.cancel_composer_file_picker();
        }
        KeyCode::Char(ch) if slash_help_should_capture_char(store, ch) => {
            store.state.insert_composer_char(ch);
            sync_slash_help_search_query(store);
        }
        KeyCode::Char(ch) if active_menu_should_capture_search_char(store, ch) => {
            append_active_menu_search_char(store, ch);
        }
        KeyCode::Enter => {
            if slash_help_query_active(store) && slash_help_enter_executes(store) {
                // Executing the slash draft: the popup's job is done — CLOSE
                // it before submitting. Leaving it open buried the command's
                // result surface (e.g. the /btw aside pane) under a stale
                // "No options available" box, which read as the command not
                // running at all (live-terminal bug).
                store.close_menu();
                return handle_composer_enter(store);
            }
            let command = store.accept_active_menu_item();
            if store.state.exit_requested {
                return KeyAction::Quit;
            }
            if let Some(command) = command {
                return KeyAction::send(command);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            store.select_next_menu_item();
        }
        KeyCode::Up | KeyCode::Char('k') => {
            store.select_prev_menu_item();
        }
        // The preview pane (the Snapshot rows) scrolls on PgUp/PgDn — menus
        // bind neither, so Up/Down/j/k keep driving the item selection on the
        // left while these move the pane on the right. Rows below the pane
        // used to be simply unreachable.
        //
        // `<`/`>` (and the unshifted `,`/`.`) are the SAME scroll, bound
        // because PgUp/PgDn are not reliably deliverable here: the chat runs
        // in the terminal's NORMAL buffer (see `run` — inline viewport, no
        // alternate screen), and terminals bind the page keys to their own
        // scrollback in exactly that mode. VS Code is the case in hand — its
        // `terminal.scrollUpPage`/`scrollDownPage` default to plain PgUp/PgDn
        // on macOS, `when: terminalFocus && !terminalAltBufferActive`, and
        // both sit in `commandsToSkipShell`, so the escape sequence never
        // reaches this process. A plain character always does. Deliberately
        // placed AFTER the search-capture arms, so in a SEARCHABLE menu these
        // still type into the filter; previews live on the info menus, which
        // are not searchable.
        KeyCode::PageUp | KeyCode::Char('<') | KeyCode::Char(',') => {
            scroll_menu_preview(store, -(preview_layout::PREVIEW_SCROLL_STEP as isize));
        }
        KeyCode::PageDown | KeyCode::Char('>') | KeyCode::Char('.') => {
            scroll_menu_preview(store, preview_layout::PREVIEW_SCROLL_STEP as isize);
        }
        // RIGHT fires the selected row's quick secondary action (e.g. the
        // loops list's pause⇄resume toggle) and keeps the menu open. Rows
        // without a `right_action` leave the key a no-op, as before.
        KeyCode::Right => {
            if let Some(command) = store.trigger_menu_right_action() {
                return KeyAction::send(command);
            }
        }
        _ => {}
    }

    KeyAction::Continue
}

fn menu_composer_edit_active(store: &Store) -> bool {
    store.state.focus == FocusPane::Composer
        && !store.state.composer.is_empty()
        // While the slash popup is open and the composer holds a slash draft
        // (even the bare `/`), keystrokes must flow into the menu's inline
        // filter — NOT the generic composer-edit branch. Gating on the broader
        // `slash_help_capture_active` (any length) rather than
        // `slash_help_query_active` (len > 1) is what removes the dead first
        // keystroke: the FIRST letter typed after `/` now reaches
        // `slash_help_should_capture_char` and syncs the search query, matching
        // codex's inline `/` behaviour.
        && !slash_help_capture_active(store)
        // The `@` file picker freezes the composer the same way: the draft
        // holds real prompt text (plus the `@` trigger), but every keystroke
        // belongs to the picker's search filter until it closes.
        && !file_picker_menu_active(store)
        // The Command Palette (`Ctrl+P` / `Ctrl+X p`) always owns typing, Esc,
        // and Enter so opening it with an existing draft filters actions instead
        // of editing or clearing the user's draft.
        && !command_palette_menu_active(store)
}

/// True while the fuzzy Command Palette is the active menu frame.
fn command_palette_menu_active(store: &Store) -> bool {
    store
        .state
        .menu_stack
        .active()
        .is_some_and(|frame| frame.id.as_str() == crate::menu::registry::MENU_COMMAND_PALETTE)
}

/// True while the `@` composer file picker (#363) is the active menu frame.
fn file_picker_menu_active(store: &Store) -> bool {
    store
        .state
        .menu_stack
        .active()
        .is_some_and(|frame| frame.id.as_str() == crate::menu::registry::MENU_FILE_PICKER)
}

/// True whenever the slash popup is open and the composer is a slash draft
/// (`/`, `/t`, `/theme`, ...). Used to route keystrokes into the inline filter
/// from the very first character — distinct from [`slash_help_query_active`],
/// which gates submit/backspace semantics and only fires once a query exists
/// (composer longer than the bare `/`).
fn slash_help_capture_active(store: &Store) -> bool {
    slash_help_menu_active(store) && store.state.composer.starts_with('/')
}

fn slash_help_query_active(store: &Store) -> bool {
    slash_help_capture_active(store) && store.state.composer.len() > 1
}

/// True when the composer holds NOTHING BUT the token the slash popup opened
/// on and filters by — `/`, `/mcp`, or `/mcp ` mid-completion. That text is the
/// popup's own, so Esc dismisses it along with the popup.
///
/// Anything more is the user's draft and survives the dismiss. Two shapes count
/// as more: arguments after the command token (`sync_slash_help_search_query`
/// explicitly supports these — it filters on the FIRST token precisely so
/// "/btw what are you…" keeps matching), and a boxed-up paste, which need not
/// contain whitespace at all (a pasted URL or base64 body is one long token).
fn slash_help_draft_is_bare_token(store: &Store) -> bool {
    if matches!(
        store.state.composer_presentation(),
        crate::model::ComposerPresentation::Collapsed(_)
    ) {
        return false;
    }
    store
        .state
        .composer
        .trim_end()
        .strip_prefix('/')
        .is_some_and(|stripped| !stripped.contains(char::is_whitespace))
}

/// With the slash popup filtering, Enter EXECUTES the draft only when it
/// already names a command exactly (optionally with arguments) or matches
/// nothing at all; while the name is still a partial prefix, Enter falls
/// through to `accept_active_menu_item` and COMPLETES the highlighted command
/// into the composer (codex's two-step flow: pick, add arguments, run).
fn slash_help_enter_executes(store: &Store) -> bool {
    let draft = store.state.composer.trim();
    let Some(stripped) = draft.strip_prefix('/') else {
        return true;
    };
    if stripped.contains(char::is_whitespace) {
        // Arguments present: the command name part is final — run it.
        return true;
    }
    let registry = crate::menu::CommandRegistry::with_core_commands();
    if let crate::menu::CommandResolution::Found { command, .. } = registry.resolve(draft) {
        // Resolvable name with NO arguments typed yet: dispatch directly
        // unless the command REQUIRES arguments — bare dispatch of those is
        // only a usage error, so they route to the accept path and complete
        // as "/name " for argument typing (codex completes there too, via
        // Tab; Enter doubles as our completion key for required-arg drafts).
        return command.inline_args != crate::menu::types::InlineArgMode::Required;
    }
    // Partial name: execute only if the popup has nothing left to offer.
    store
        .state
        .active_menu
        .as_ref()
        .is_none_or(|menu| match menu {
            crate::menu::MenuBuildResult::Ready(spec) => spec.items.is_empty(),
            _ => true,
        })
}

fn slash_help_should_capture_char(store: &Store, ch: char) -> bool {
    // With a query already typed (`/t...`) every printable char is captured.
    // On the bare `/` we still reserve `j`/`k` for vim-style list navigation,
    // so a user who opened the popup but hasn't started filtering can move the
    // selection. Any other first letter starts the inline filter immediately.
    slash_help_capture_active(store) && (store.state.composer.len() > 1 || !matches!(ch, 'j' | 'k'))
}

/// Move the active frame's preview scroll, clamped to the SAME bound the
/// renderer uses ([`preview_layout::max_preview_scroll`]) — so a keypress
/// either moves the pane or is a genuine no-op at an end, never a press that
/// silently ticks a counter the renderer has already clamped away.
fn scroll_menu_preview(store: &mut Store, delta: isize) {
    let max = preview_layout::max_preview_scroll(active_menu_preview_row_count(store)) as isize;
    if let Some(frame) = store.state.menu_stack.active_mut() {
        let next = frame.preview_scroll as isize + delta;
        frame.preview_scroll = next.clamp(0, max) as usize;
    }
}

/// Rows the active menu's preview would render, counted the same way
/// `menu::render::preview_lines` splits them.
fn active_menu_preview_row_count(store: &Store) -> usize {
    let Some(crate::menu::MenuBuildResult::Ready(spec)) = store.state.active_menu.as_ref() else {
        return 0;
    };
    match spec.preview.as_ref() {
        Some(crate::menu::MenuPreview::Text { body, .. }) => body.lines().count(),
        Some(crate::menu::MenuPreview::KeyValues { rows, .. }) => rows.len(),
        None => 0,
    }
}

fn slash_help_menu_active(store: &Store) -> bool {
    store
        .state
        .menu_stack
        .active()
        .is_some_and(|frame| frame.id.as_str() == crate::menu::registry::MENU_HELP)
}

fn sync_slash_help_search_query(store: &mut Store) {
    if let Some(frame) = store.state.menu_stack.active_mut() {
        // Filter by the COMMAND TOKEN only (codex command_popup behavior):
        // once the user types arguments ("/btw what are you…"), matching the
        // whole draft against the registry yields "No options available" for
        // a perfectly valid command. The first token keeps the command
        // matched + highlighted while arguments are typed.
        let draft = store
            .state
            .composer
            .strip_prefix('/')
            .unwrap_or(store.state.composer.as_str());
        frame.search_query = draft.split_whitespace().next().unwrap_or("").to_string();
        frame.selected_index = 0;
    }
    store.refresh_active_menu();
}

fn active_menu_should_capture_search_char(store: &Store, ch: char) -> bool {
    active_menu_searchable(store)
        && (active_menu_search_has_query(store)
            // File names legitimately start with j/k (`justfile`,
            // `keymap.rs`): in the `@` picker every printable char filters
            // from the first keystroke; Up/Down still navigate.
            || file_picker_menu_active(store)
            || !matches!(ch, 'j' | 'k'))
}

/// Index of the ENABLED item in the active (search-filtered) menu spec whose
/// advertised shortcut is exactly the plain digit `ch` ('1'..='9'), or `None`
/// (not a digit / no menu / nothing advertises it) so the caller falls through
/// to search capture.
fn active_menu_digit_shortcut_index(store: &Store, ch: char) -> Option<usize> {
    if !ch.is_ascii_digit() || ch == '0' {
        return None;
    }
    let Some(crate::menu::MenuBuildResult::Ready(spec)) = store.state.active_menu.as_ref() else {
        return None;
    };
    spec.items.iter().position(|item| {
        item.is_enabled()
            && item.shortcut.as_ref().is_some_and(|binding| {
                binding.code == KeyCode::Char(ch) && binding.modifiers.is_empty()
            })
    })
}

fn active_menu_searchable(store: &Store) -> bool {
    matches!(
        store.state.active_menu.as_ref(),
        Some(crate::menu::MenuBuildResult::Ready(spec)) if spec.searchable
    )
}

fn active_menu_search_has_query(store: &Store) -> bool {
    store
        .state
        .menu_stack
        .active()
        .is_some_and(|frame| !frame.search_query.is_empty())
}

fn append_active_menu_search_char(store: &mut Store, ch: char) {
    let mut buf = [0u8; 4];
    append_active_menu_search_text(store, ch.encode_utf8(&mut buf));
}

/// Append text to the active menu frame's search query (single refresh — a
/// paste must not rebuild the menu once per character). The query is a
/// single-line filter, so newlines flatten to spaces.
fn append_active_menu_search_text(store: &mut Store, text: &str) {
    if let Some(frame) = store.state.menu_stack.active_mut() {
        for ch in text.chars() {
            frame.search_query.push(if ch == '\n' { ' ' } else { ch });
        }
        frame.selected_index = 0;
    }
    store.refresh_active_menu();
}

fn delete_active_menu_search_prev_char(store: &mut Store) {
    if let Some(frame) = store.state.menu_stack.active_mut() {
        frame.search_query.pop();
        frame.selected_index = 0;
    }
    store.refresh_active_menu();
}

fn handle_approval_modal_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    match key.code {
        KeyCode::Esc => {
            // A parked decision: Esc INTERRUPTS the turn in ONE press (the user
            // traded the peek-behind-the-card affordance for a reliable escape),
            // mirroring Ctrl+C. The server-side interrupt drops the parked
            // approval waiter so no zombie decision is left. Falls back to hiding
            // the card only when there is no parked turn to interrupt.
            if let Some(command) = store.interrupt_active_decision_command() {
                return KeyAction::send(command);
            }
            store.close_modal();
        }
        KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'y') => {
            if let Some(command) =
                store.respond_approval_command(ApprovalModalAction::ApproveRequest)
            {
                return KeyAction::send(command);
            }
        }
        KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'s') => {
            if let Some(command) =
                store.respond_approval_command(ApprovalModalAction::ApproveSession)
            {
                return KeyAction::send(command);
            }
        }
        KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'n') => {
            if let Some(command) = store.respond_approval_command(ApprovalModalAction::DenyRequest)
            {
                return KeyAction::send(command);
            }
        }
        KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'d') => {
            if let Some(command) = store.read_diff_preview_command() {
                return KeyAction::send(command);
            }
        }
        KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'v') && store.state.diff_preview.active => {
            store.toggle_diff_view_mode();
        }
        _ => {}
    }

    KeyAction::Continue
}

/// UPCR-2026-023: drive the AskUserQuestion picker. Keyboard model mirrors the
/// multi-select menu (Up/Down move, Space toggle) plus typing-to-Other and
/// Enter to step questions / submit. Esc INTERRUPTS the parked turn in one press
/// (mirroring Ctrl+C), cancelling the question rather than merely hiding it.
fn handle_user_question_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    match key.code {
        KeyCode::Esc => {
            // One-press interrupt of the turn parked on this question; the
            // server-side interrupt drops the parked question waiter. Falls back
            // to hiding only when there is no parked turn to interrupt.
            if let Some(command) = store.interrupt_active_decision_command() {
                return KeyAction::send(command);
            }
            store.close_modal();
        }
        KeyCode::Up => store.user_question_cursor_up(),
        KeyCode::Down => store.user_question_cursor_down(),
        KeyCode::Char(' ') if !store.user_question_editing_free_text() => {
            store.user_question_toggle();
        }
        KeyCode::Char(']') => store.user_question_cursor_down(),
        KeyCode::Char('[') => store.user_question_cursor_up(),
        KeyCode::Tab => {
            // Step forward through questions without submitting.
            store.user_question_advance();
        }
        KeyCode::BackTab => store.user_question_back(),
        KeyCode::Backspace => store.user_question_pop_free_text(),
        KeyCode::Enter => {
            // Navigate + Enter must CHOOSE the highlighted option (only Space
            // toggled before, so an arrow-key highlight + Enter submitted an
            // EMPTY answer `[{}]` and the model saw no selection). Refuse to
            // advance/submit a question with no answer so a stray Enter on an
            // empty free-text row can never send an empty answer either — the
            // user picks an option or types, then Enter proceeds.
            if !store.user_question_commit_highlight() {
                store.state.status = t!("status.question_needs_answer").into_owned();
                return KeyAction::Continue;
            }
            // Stepping through questions; submit only on the final one.
            if store.user_question_advance()
                && let Some(command) = store.respond_user_question_command()
            {
                return KeyAction::send(command);
            }
        }
        KeyCode::Char(ch) => {
            // Any other character is captured into the free-text "Other" box.
            store.user_question_push_free_text(ch);
        }
        _ => {}
    }

    KeyAction::Continue
}

/// Cap the diff overlay's from-bottom scroll at the top of its content, so
/// holding k/PageUp at the top can't bank an offset the user then has to
/// scroll back through before the view moves again ("dead zone").
fn clamp_diff_overlay_scroll(store: &mut Store) {
    let palette = Palette::for_theme(store.state.theme);
    let max_scroll = app::diff_preview_overlay_max_scroll(&store.state, palette);
    let scroll = &mut store.state.diff_preview.scroll;
    *scroll = (*scroll).min(max_scroll);
}

/// Key handling for the expanded (Ctrl+O) diff preview overlay. Keeps the
/// diff-specific keys (hunk nav / stage / view toggle) and adds the same
/// scroll keys the other full-screen detail panes have, so a long diff is
/// actually readable end-to-end.
fn dispatch_bound_action(
    store: &mut Store,
    action: crate::keymap_config::BoundAction,
) -> KeyAction {
    use crate::keymap_config::BoundAction;
    match action {
        BoundAction::CommandPalette => {
            store.open_menu(crate::menu::MenuId::from(
                crate::menu::registry::MENU_COMMAND_PALETTE,
            ));
        }
        BoundAction::ReverseHistorySearch => {
            store.open_history_search();
        }
        BoundAction::TranscriptSearch => {
            store.open_transcript_search();
        }
        BoundAction::OpenExternalEditor => {
            store.state.pending_external_editor = true;
            store.state.status = "Opening composer in external editor…".into();
        }
        BoundAction::CopyLastCodeBlock => {
            store.copy_last_code_block();
        }
        BoundAction::SwarmCockpit => {
            store.open_swarm_cockpit();
        }
        BoundAction::ToggleWorkMode => {
            store.cycle_coding_mode();
        }
        BoundAction::ComposerUndo => {
            store.state.undo_composer();
        }
        BoundAction::ComposerRedo => {
            store.state.redo_composer();
        }
        BoundAction::LeaderPrefix => {
            store.state.leader_pending_since = Some(Instant::now());
        }
    }
    KeyAction::Continue
}

fn handle_history_search_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    match key.code {
        KeyCode::Esc => store.cancel_history_search(),
        KeyCode::Enter => store.accept_history_search(),
        KeyCode::Down => store.state.history_search.select_next(),
        KeyCode::Up => store.state.history_search.select_prev(),
        KeyCode::Backspace => {
            store.state.history_search.query.pop();
            store.refresh_history_search_matches();
        }
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            store.state.history_search.select_next();
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            store.state.history_search.query.push(ch);
            store.refresh_history_search_matches();
        }
        _ => {}
    }
    KeyAction::Continue
}

fn handle_transcript_search_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    match key.code {
        KeyCode::Esc => store.state.transcript_search.close(),
        KeyCode::Enter | KeyCode::Down => store.state.transcript_search.select_next(),
        KeyCode::Up => store.state.transcript_search.select_prev(),
        KeyCode::Backspace => {
            store.state.transcript_search.query.pop();
            store.update_transcript_search_matches();
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            store.state.transcript_search.query.push(ch);
            store.update_transcript_search_matches();
        }
        _ => {}
    }
    KeyAction::Continue
}

fn handle_swarm_cockpit_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    use crate::swarm_cockpit::{
        SwarmBoardMessage, SwarmCockpitTab, WorktreeLandingAction, collect_swarm_workers,
        execute_worktree_action, inspect_worktree_diff_stat,
    };

    if store.state.swarm_cockpit.steering {
        match key.code {
            KeyCode::Esc => {
                store.state.swarm_cockpit.steering = false;
                store.state.swarm_cockpit.steer_input.clear();
                store.state.status = "Steer input cancelled".into();
            }
            KeyCode::Backspace => {
                store.state.swarm_cockpit.steer_input.pop();
            }
            KeyCode::Enter => {
                let text = store.state.swarm_cockpit.steer_input.trim().to_string();
                if text.is_empty() {
                    store.state.swarm_cockpit.steering = false;
                    return KeyAction::Continue;
                }
                if store.state.readonly {
                    store.state.status =
                        "Read-only mode: steering is disabled (input preserved).".into();
                    return KeyAction::Continue;
                }
                let workers = collect_swarm_workers(&store.state);
                let selected = workers.get(
                    store
                        .state
                        .swarm_cockpit
                        .selected_worker
                        .min(workers.len().saturating_sub(1)),
                );
                let active_sid = store.active_session().map(|s| s.id.clone());
                if store.state.swarm_cockpit.tab == SwarmCockpitTab::Board {
                    if let Some(sid) = active_sid {
                        store.state.swarm_cockpit.steering = false;
                        store.state.swarm_cockpit.steer_input.clear();
                        store
                            .state
                            .swarm_cockpit
                            .push_board_message(SwarmBoardMessage {
                                sender: "operator".into(),
                                recipient: "all".into(),
                                body: text.clone(),
                                kind: "broadcast".into(),
                            });
                        store.state.status = "Broadcasting message to workspace team…".into();
                        return KeyAction::send(AppUiCommand::WorkspaceTeam(
                            crate::workspace_team::Command::Message {
                                session_id: sid,
                                agent_id: None,
                                broadcast: true,
                                message: text,
                                occurrence_id: crate::workspace_team::occurrence(),
                            },
                        ));
                    }
                    store.state.status = "No active session to broadcast to.".into();
                } else if let Some(worker) = selected {
                    let expected_turn_id = store
                        .state
                        .sessions
                        .iter()
                        .find(|s| s.id == worker.session_id)
                        .and_then(|s| s.live_reply.as_ref().map(|r| r.turn_id.clone()));
                    let cmd = if worker.is_live {
                        AppUiCommand::TurnSteer(crate::model::TurnSteerParams {
                            session_id: worker.session_id.clone(),
                            expected_turn_id,
                            input: vec![octos_ui_protocol::ui_protocol::InputItem::Text {
                                text: text.clone(),
                            }],
                        })
                    } else {
                        AppUiCommand::SubmitPrompt(
                            octos_ui_protocol::ui_protocol::TurnStartParams {
                                origin: None,
                                tool_context: None,
                                session_id: worker.session_id.clone(),
                                turn_id: octos_ui_protocol::ui_protocol::TurnId::new(),
                                input: vec![octos_ui_protocol::ui_protocol::InputItem::Text {
                                    text: text.clone(),
                                }],
                                media: Vec::new(),
                                topic: None,
                                rewrite_for: None,
                                reasoning_effort: None,
                                live_video: false,
                            },
                        )
                    };
                    store.state.swarm_cockpit.steering = false;
                    store.state.swarm_cockpit.steer_input.clear();
                    store
                        .state
                        .swarm_cockpit
                        .push_board_message(SwarmBoardMessage {
                            sender: "operator".into(),
                            recipient: worker.label.clone(),
                            body: text,
                            kind: if worker.is_live { "steer" } else { "prompt" }.into(),
                        });
                    store.state.status = format!("Steering worker `{}`…", worker.label);
                    return KeyAction::send(cmd);
                } else {
                    store.state.status = "No worker selected to steer (input preserved).".into();
                }
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                store.state.swarm_cockpit.steer_input.push(ch);
            }
            _ => {}
        }
        return KeyAction::Continue;
    }

    if let Some(pending) = store.state.swarm_cockpit.pending_worktree_action.clone() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                store.state.swarm_cockpit.pending_worktree_action = None;
                if let Some(root) = store.effective_workspace_root() {
                    match execute_worktree_action(&root, &pending) {
                        Ok(msg) => {
                            store.state.status = msg;
                            let refreshed = crate::swarm_cockpit::discover_peer_worktrees(
                                Some(&root),
                                &store.state.peer_session_meta,
                            );
                            store.state.swarm_cockpit.worktrees = refreshed;
                            if store.state.swarm_cockpit.selected_worktree
                                >= store.state.swarm_cockpit.worktrees.len()
                            {
                                store.state.swarm_cockpit.selected_worktree = 0;
                            }
                        }
                        Err(err) => {
                            store.state.status = format!("Worktree action failed: {err}");
                        }
                    }
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                store.state.swarm_cockpit.pending_worktree_action = None;
                store.state.status = "Worktree action cancelled".into();
            }
            _ => {}
        }
        return KeyAction::Continue;
    }

    match key.code {
        KeyCode::Esc => {
            store.state.swarm_cockpit.close();
            store.state.status = "Swarm Cockpit closed".into();
        }
        KeyCode::Tab => {
            store.state.swarm_cockpit.tab = store.state.swarm_cockpit.tab.next();
        }
        KeyCode::BackTab => {
            store.state.swarm_cockpit.tab = store.state.swarm_cockpit.tab.prev();
        }
        KeyCode::Char('1') => store.state.swarm_cockpit.tab = SwarmCockpitTab::Workers,
        KeyCode::Char('2') => store.state.swarm_cockpit.tab = SwarmCockpitTab::Board,
        KeyCode::Char('3') => store.state.swarm_cockpit.tab = SwarmCockpitTab::Worktrees,
        KeyCode::Char('s') => {
            store.state.swarm_cockpit.steering = true;
            store.state.swarm_cockpit.steer_input.clear();
        }
        KeyCode::Down | KeyCode::Char('j') => match store.state.swarm_cockpit.tab {
            SwarmCockpitTab::Workers => {
                let count = collect_swarm_workers(&store.state).len();
                if count > 0 {
                    store.state.swarm_cockpit.selected_worker =
                        (store.state.swarm_cockpit.selected_worker + 1) % count;
                }
            }
            SwarmCockpitTab::Board => {
                let max = store
                    .state
                    .swarm_cockpit
                    .board_messages
                    .len()
                    .saturating_sub(1);
                store.state.swarm_cockpit.board_scroll =
                    (store.state.swarm_cockpit.board_scroll + 1).min(max);
            }
            SwarmCockpitTab::Worktrees => {
                let count = store.state.swarm_cockpit.worktrees.len();
                if count > 0 {
                    store.state.swarm_cockpit.selected_worktree =
                        (store.state.swarm_cockpit.selected_worktree + 1) % count;
                }
            }
        },
        KeyCode::Up | KeyCode::Char('k') => match store.state.swarm_cockpit.tab {
            SwarmCockpitTab::Workers => {
                let count = collect_swarm_workers(&store.state).len();
                if count > 0 {
                    store.state.swarm_cockpit.selected_worker =
                        (store.state.swarm_cockpit.selected_worker + count - 1) % count;
                }
            }
            SwarmCockpitTab::Board => {
                store.state.swarm_cockpit.board_scroll =
                    store.state.swarm_cockpit.board_scroll.saturating_sub(1);
            }
            SwarmCockpitTab::Worktrees => {
                let count = store.state.swarm_cockpit.worktrees.len();
                if count > 0 {
                    store.state.swarm_cockpit.selected_worktree =
                        (store.state.swarm_cockpit.selected_worktree + count - 1) % count;
                }
            }
        },
        KeyCode::Enter if store.state.swarm_cockpit.tab == SwarmCockpitTab::Workers => {
            let workers = collect_swarm_workers(&store.state);
            if let Some(worker) = workers.get(
                store
                    .state
                    .swarm_cockpit
                    .selected_worker
                    .min(workers.len().saturating_sub(1)),
            ) && let Some(idx) = store
                .state
                .sessions
                .iter()
                .position(|s| s.id == worker.session_id)
            {
                store.switch_selected_session_locally(idx);
                store.state.swarm_cockpit.close();
                store.state.status = format!("Focused worker session `{}`", worker.label);
            }
        }
        KeyCode::Char(ch @ ('y' | 'n'))
            if store.state.swarm_cockpit.tab == SwarmCockpitTab::Workers =>
        {
            let workers = collect_swarm_workers(&store.state);
            if let Some(worker) = workers.get(
                store
                    .state
                    .swarm_cockpit
                    .selected_worker
                    .min(workers.len().saturating_sub(1)),
            ) {
                let approve = ch == 'y';
                let modal_action = if approve {
                    crate::model::ApprovalModalAction::ApproveRequest
                } else {
                    crate::model::ApprovalModalAction::DenyRequest
                };
                if store
                    .state
                    .pending_session_approvals
                    .contains_key(&worker.session_id)
                {
                    if let Some(cmd) =
                        store.respond_peer_approval_command(&worker.session_id, modal_action)
                    {
                        return KeyAction::send(cmd);
                    }
                } else if let Some(ref approval) = store.state.approval
                    && approval.session_id == worker.session_id
                {
                    let cmd = AppUiCommand::RespondApproval(
                        octos_ui_protocol::ui_protocol::ApprovalRespondParams {
                            session_id: approval.session_id.clone(),
                            approval_id: approval.approval_id.clone(),
                            decision: modal_action.decision(),
                            approval_scope: Some(modal_action.approval_scope().into()),
                            client_note: Some(if approve {
                                "approved in Swarm Cockpit".into()
                            } else {
                                "denied in Swarm Cockpit".into()
                            }),
                            notification_event_id: None,
                        },
                    );
                    store.state.approval = None;
                    store.state.status = if approve {
                        format!("Approved pending request for `{}`", worker.label)
                    } else {
                        format!("Denied pending request for `{}`", worker.label)
                    };
                    return KeyAction::send(cmd);
                }
            }
        }
        KeyCode::Char('d') if store.state.swarm_cockpit.tab == SwarmCockpitTab::Worktrees => {
            if let Some(wt) = store
                .state
                .swarm_cockpit
                .worktrees
                .get(store.state.swarm_cockpit.selected_worktree)
                .cloned()
                && let Some(root) = store.effective_workspace_root()
            {
                let preview = inspect_worktree_diff_stat(&root, &wt.branch);
                store.state.swarm_cockpit.worktree_diff_preview = Some(preview);
            }
        }
        KeyCode::Char('m') if store.state.swarm_cockpit.tab == SwarmCockpitTab::Worktrees => {
            if let Some(wt) = store
                .state
                .swarm_cockpit
                .worktrees
                .get(store.state.swarm_cockpit.selected_worktree)
            {
                store.state.swarm_cockpit.pending_worktree_action =
                    Some(WorktreeLandingAction::Merge {
                        branch: wt.branch.clone(),
                    });
            }
        }
        KeyCode::Char('c') if store.state.swarm_cockpit.tab == SwarmCockpitTab::Worktrees => {
            if let Some(wt) = store
                .state
                .swarm_cockpit
                .worktrees
                .get(store.state.swarm_cockpit.selected_worktree)
            {
                store.state.swarm_cockpit.pending_worktree_action =
                    Some(WorktreeLandingAction::CherryPick {
                        branch: wt.branch.clone(),
                    });
            }
        }
        KeyCode::Char('x') if store.state.swarm_cockpit.tab == SwarmCockpitTab::Worktrees => {
            if let Some(wt) = store
                .state
                .swarm_cockpit
                .worktrees
                .get(store.state.swarm_cockpit.selected_worktree)
            {
                store.state.swarm_cockpit.pending_worktree_action =
                    Some(WorktreeLandingAction::Discard {
                        branch: wt.branch.clone(),
                        path: wt.path.clone(),
                    });
            }
        }
        _ => {}
    }
    KeyAction::Continue
}

fn handle_artifact_picker_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    match key.code {
        KeyCode::Esc => {
            store.state.artifact_picker.close();
            store.state.status = "Artifact Picker closed".into();
        }
        KeyCode::Down | KeyCode::Char('j') => store.state.artifact_picker.select_next(),
        KeyCode::Up | KeyCode::Char('k') => store.state.artifact_picker.select_prev(),
        KeyCode::PageDown => {
            store.state.artifact_picker.preview_scroll = store
                .state
                .artifact_picker
                .preview_scroll
                .saturating_add(10);
        }
        KeyCode::PageUp => {
            store.state.artifact_picker.preview_scroll = store
                .state
                .artifact_picker
                .preview_scroll
                .saturating_sub(10);
        }
        KeyCode::Char('e') => {
            if let Some(path) = store
                .state
                .artifact_picker
                .selected_entry()
                .and_then(|e| e.file_path.clone())
            {
                store.state.artifact_picker.pending_open_in_editor = Some(path.clone());
                store.state.status = format!("Opening {} in $EDITOR…", path.display());
            } else {
                store.state.status = "Selected artifact is in-memory (no local file path).".into();
            }
        }
        _ => {}
    }
    KeyAction::Continue
}

fn handle_diff_preview_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    if store.state.diff_preview.browsing {
        if key.code == KeyCode::Tab || key.code == KeyCode::Char('r') {
            let workspace = store.state.diff_preview.workspace ^ (key.code == KeyCode::Tab);
            return store
                .open_changes_command(if workspace { "workspace" } else { "turn" })
                .map_or(KeyAction::Continue, KeyAction::send);
        }
        if key.code == KeyCode::Esc {
            if store.state.diff_preview.files_open {
                store.state.diff_preview.close();
                store.state.focus = FocusPane::Composer;
            } else {
                store.state.diff_preview.files_open = true;
                store.state.diff_preview.scroll = usize::MAX;
            }
            return KeyAction::Continue;
        }
        if store.state.diff_preview.files_open {
            let diff = &mut store.state.diff_preview;
            let count = diff.preview.as_ref().map_or(0, |p| p.files.len());
            match key.code {
                KeyCode::Down | KeyCode::Char('j') if count > 0 => {
                    diff.selected_file = (diff.selected_file + 1) % count
                }
                KeyCode::Up | KeyCode::Char('k') if count > 0 => {
                    diff.selected_file = (diff.selected_file + count - 1) % count
                }
                KeyCode::Enter if count > 0 => {
                    diff.files_open = false;
                    diff.selected_hunk = 0;
                    diff.scroll = usize::MAX;
                }
                _ => {}
            }
            return KeyAction::Continue;
        }
    }
    match key.code {
        KeyCode::Esc => {
            // Collapse back to the inline preview (keep the preview open);
            // Ctrl+O toggles the same way. A second Esc closes it entirely —
            // handled by the inline Esc arm once we're no longer expanded.
            store.state.collapse_diff_preview_overlay();
        }
        KeyCode::Down | KeyCode::Char('j') => {
            store.state.diff_preview.scroll_down(1);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            store.state.diff_preview.scroll_up(1);
            clamp_diff_overlay_scroll(store);
        }
        KeyCode::PageDown => {
            store.state.diff_preview.scroll_down(8);
        }
        KeyCode::PageUp => {
            store.state.diff_preview.scroll_up(8);
            clamp_diff_overlay_scroll(store);
        }
        KeyCode::Home => {
            store.state.diff_preview.scroll_up(usize::MAX);
            clamp_diff_overlay_scroll(store);
        }
        KeyCode::End => {
            store.state.diff_preview.scroll = 0;
        }
        KeyCode::Right | KeyCode::Char('l') => {
            store.state.diff_preview.scroll_right(8);
        }
        KeyCode::Left | KeyCode::Char('h') => {
            store.state.diff_preview.scroll_left(8);
        }
        KeyCode::Char('0') => {
            store.state.diff_preview.scroll_x = 0;
        }
        KeyCode::Char(']') => {
            store.select_next_diff_hunk();
        }
        KeyCode::Char('[') => {
            store.select_prev_diff_hunk();
        }
        KeyCode::Char('c') => {
            // Quote into the composer, then reveal it so the user can edit
            // and send the question. Never automatically queue the quotation.
            let had_context = store.state.diff_preview.selected_hunk_context().is_some();
            store.stage_selected_diff_context();
            if had_context {
                store.state.diff_preview.expanded = false;
            }
        }
        KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'v') => {
            store.toggle_diff_view_mode();
        }
        KeyCode::Char('d') => {
            if let Some(command) = store.read_diff_preview_command() {
                return KeyAction::send(command);
            }
        }
        _ => {}
    }

    KeyAction::Continue
}

fn handle_task_output_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    match key.code {
        KeyCode::Esc => {
            store.close_modal();
        }
        KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'o') => {
            if let Some(command) = store.read_task_output_command() {
                return KeyAction::send(command);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            store.state.task_output.scroll_down(1);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            store.state.task_output.scroll_up(1);
        }
        KeyCode::PageDown => {
            store.state.task_output.scroll_down(8);
        }
        KeyCode::PageUp => {
            store.state.task_output.scroll_up(8);
        }
        KeyCode::End => {
            store.state.task_output.scroll = 0;
        }
        _ => {}
    }

    KeyAction::Continue
}

fn handle_artifact_detail_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    match key.code {
        KeyCode::Esc => {
            store.close_modal();
        }
        KeyCode::Down | KeyCode::Char('j') => {
            store.state.artifact_detail.scroll_down(1);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            store.state.artifact_detail.scroll_up(1);
        }
        KeyCode::PageDown => {
            store.state.artifact_detail.scroll_down(8);
        }
        KeyCode::PageUp => {
            store.state.artifact_detail.scroll_up(8);
        }
        KeyCode::End => {
            store.state.artifact_detail.scroll = 0;
        }
        _ => {}
    }

    KeyAction::Continue
}

fn handle_thread_graph_detail_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    match key.code {
        KeyCode::Esc => {
            store.close_modal();
        }
        KeyCode::Down | KeyCode::Char('j') => {
            store.state.thread_graph_detail.scroll_down(1);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            store.state.thread_graph_detail.scroll_up(1);
        }
        KeyCode::PageDown => {
            store.state.thread_graph_detail.scroll_down(8);
        }
        KeyCode::PageUp => {
            store.state.thread_graph_detail.scroll_up(8);
        }
        KeyCode::End => {
            store.state.thread_graph_detail.scroll = 0;
        }
        _ => {}
    }

    KeyAction::Continue
}

fn handle_turn_state_detail_key(store: &mut Store, key: KeyEvent) -> KeyAction {
    match key.code {
        KeyCode::Esc => {
            store.close_modal();
        }
        KeyCode::Down | KeyCode::Char('j') => {
            store.state.turn_state_detail.scroll_down(1);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            store.state.turn_state_detail.scroll_up(1);
        }
        KeyCode::PageDown => {
            store.state.turn_state_detail.scroll_down(8);
        }
        KeyCode::PageUp => {
            store.state.turn_state_detail.scroll_up(8);
        }
        KeyCode::End => {
            store.state.turn_state_detail.scroll = 0;
        }
        _ => {}
    }

    KeyAction::Continue
}

fn move_down(store: &mut Store) {
    match store.state.focus {
        FocusPane::Sessions => {
            let len = store.state.sessions.len();
            if len > 0 {
                let next = (store.state.selected_session + 1) % len;
                store.switch_selected_session_locally(next);
            }
        }
        FocusPane::Tasks => store.state.select_next_task(),
        FocusPane::Artifacts => store.state.select_next_artifact(),
        FocusPane::Workspace => store.state.select_next_workspace_entry(),
        FocusPane::Git => store.state.select_next_git_entry(),
        FocusPane::Transcript | FocusPane::Composer => store.state.scroll_transcript_down(1),
    }
}

fn move_up(store: &mut Store) {
    match store.state.focus {
        FocusPane::Sessions => {
            let len = store.state.sessions.len();
            if len > 0 {
                let previous = if store.state.selected_session == 0 {
                    len - 1
                } else {
                    store.state.selected_session - 1
                };
                store.switch_selected_session_locally(previous);
            }
        }
        FocusPane::Tasks => store.state.select_prev_task(),
        FocusPane::Artifacts => store.state.select_prev_artifact(),
        FocusPane::Workspace => store.state.select_prev_workspace_entry(),
        FocusPane::Git => store.state.select_prev_git_entry(),
        FocusPane::Transcript | FocusPane::Composer => store.state.scroll_transcript_up(1),
    }
}

/// The transcript pager opens only from the plain chat flow. Any full-screen
/// surface (inspector, onboarding, detail modals — covered by
/// `wants_fullscreen_overlay`), an open menu, or a visible approval/question
/// modal keeps the toggle inert so Ctrl+T can't rip the screen out from under
/// an interaction that owns the keyboard.
pub fn transcript_pager_available(state: &AppState) -> bool {
    !app::wants_fullscreen_overlay(state)
        && !state.menu_stack.is_active()
        && !state
            .approval
            .as_ref()
            .is_some_and(|approval| approval.visible)
        && !state
            .user_question
            .as_ref()
            .is_some_and(|picker| picker.visible)
}

fn toggle_transcript_pager(store: &mut Store) {
    if store.state.transcript_pager_active {
        store.state.exit_transcript_pager();
    } else if transcript_pager_available(&store.state) {
        store.state.enter_transcript_pager();
    }
}

fn scroll_current_surface_down(store: &mut Store, lines: usize) {
    if app::pinned_question::detail_visible(&store.state) {
        let detail = &mut store.state.question_detail;
        detail.scroll = detail
            .scroll
            .saturating_add(lines)
            .min(detail.max_scroll.get());
        return;
    }
    // See `scroll_current_surface_up` for the surface precedence.
    if app::agent_view_active(&store.state) {
        store.state.scroll_agent_view_down(lines);
        return;
    }
    if store.state.task_output.active {
        store.state.task_output.scroll_down(lines);
        return;
    }
    if store.state.artifact_detail.active {
        store.state.artifact_detail.scroll_down(lines);
        return;
    }
    if store.state.thread_graph_detail.active {
        store.state.thread_graph_detail.scroll_down(lines);
        return;
    }
    if store.state.turn_state_detail.active {
        store.state.turn_state_detail.scroll_down(lines);
        return;
    }
    // Expanded (Ctrl+O) diff preview is a full-screen scrollable surface too.
    if store.state.diff_preview.overlay_active() {
        store.state.diff_preview.scroll_down(lines);
        return;
    }
    // Mirrors `scroll_current_surface_up`: /btw sits under the detail modals but
    // over the focused pane.
    if btw_aside_open(&store.state) {
        scroll_open_btw_aside(store, lines as i32);
        return;
    }

    match store.state.focus {
        FocusPane::Workspace => store.state.workspace.scroll_down(lines),
        FocusPane::Git => store.state.git.scroll_down(lines),
        // Pinned scroll-mode: wheeling down past the pager bottom drops back
        // to the inline tail-following view, completing the "the composer is
        // always pinned, the wheel just moves the content" illusion. A pager
        // opened manually in native mode keeps its position instead.
        _ => {
            if store.state.scroll_mode == crate::cli::ScrollMode::Pinned
                && store.state.transcript_pager_active
                && store.state.transcript_scroll == 0
            {
                store.state.exit_transcript_pager();
            } else {
                store.state.scroll_transcript_down(lines);
            }
        }
    }
}

fn scroll_current_surface_up(store: &mut Store, lines: usize) {
    if app::pinned_question::detail_visible(&store.state) {
        store.state.question_detail.scroll =
            store.state.question_detail.scroll.saturating_sub(lines);
        return;
    }
    // A live peek is a full-screen overlay above everything, so it takes the
    // wheel first. When a real modal is up the peek yields (agent_view_active is
    // false) and the surface precedence below applies: detail modals (rendered on
    // top) beat a /btw aside, which beats the focused pane.
    if app::agent_view_active(&store.state) {
        store.state.scroll_agent_view_up(lines);
        return;
    }
    if store.state.task_output.active {
        store.state.task_output.scroll_up(lines);
        return;
    }
    if store.state.artifact_detail.active {
        store.state.artifact_detail.scroll_up(lines);
        return;
    }
    if store.state.thread_graph_detail.active {
        store.state.thread_graph_detail.scroll_up(lines);
        return;
    }
    if store.state.turn_state_detail.active {
        store.state.turn_state_detail.scroll_up(lines);
        return;
    }
    // Expanded (Ctrl+O) diff preview is a full-screen scrollable surface too.
    if store.state.diff_preview.overlay_active() {
        store.state.diff_preview.scroll_up(lines);
        clamp_diff_overlay_scroll(store);
        return;
    }
    // The /btw aside sits under any detail modal (which renders on top of it) but
    // over the focused pane, so it takes the wheel after the modals, before focus.
    if btw_aside_open(&store.state) {
        scroll_open_btw_aside(store, -(lines as i32));
        return;
    }

    match store.state.focus {
        FocusPane::Workspace => store.state.workspace.scroll_up(lines),
        FocusPane::Git => store.state.git.scroll_up(lines),
        // Pinned scroll-mode: the first wheel-up in the chat flow opens the
        // pager at the bottom (committed history is unreachable inline), the
        // wheel then scrolls inside it. Native mode keeps the wheel on the
        // terminal, so this arm only sees synthetic/test events there.
        _ => {
            if store.state.scroll_mode == crate::cli::ScrollMode::Pinned
                && transcript_pager_available(&store.state)
            {
                store.state.enter_transcript_pager();
            } else {
                store.state.scroll_transcript_up(lines);
            }
        }
    }
}

fn is_control_char(key: &KeyEvent, expected: char) -> bool {
    matches!(
        key.code,
        KeyCode::Char(ch)
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && ch.eq_ignore_ascii_case(&expected)
    )
}

/// Ctrl-based twin for the Alt surface binds: macOS Option only sends Alt
/// when the terminal is configured for it (Option-as-Meta / Esc+), so every
/// Alt surface bind gets a Ctrl alias that works on all platforms out of the
/// box. Raw mode disables IXON, so Ctrl+S is deliverable too.
fn is_ctrl_char(key: &KeyEvent, expected: char) -> bool {
    matches!(
        key.code,
        KeyCode::Char(ch)
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && ch.eq_ignore_ascii_case(&expected)
    )
}

fn is_alt_char(key: &KeyEvent, expected: char) -> bool {
    matches!(
        key.code,
        KeyCode::Char(ch)
            if key.modifiers.contains(KeyModifiers::ALT)
                && ch.eq_ignore_ascii_case(&expected)
    )
}

/// Tracks the current screen model and restores terminal state on drop.
struct TerminalGuard {
    mode: RenderMode,
    saved_inline_viewport: Option<ratatui::layout::Rect>,
    saved_visible_history_extent: Option<(u16, u16)>,
    /// Screen size the INLINE layout was last laid out for, saved on entering
    /// the alt screen. The overlay draw path consumes resizes by updating
    /// `last_known_screen_size` itself, so without restoring this on leave a
    /// resize that happened while the overlay was up would be invisible to
    /// the inline flow — `resize_viewport_to` would take the incremental path
    /// against a stale viewport while the emulator had already rewrapped the
    /// hidden normal screen (reflow ghosts).
    saved_inline_screen_size: Option<ratatui::layout::Size>,
    /// Mouse capture is on ONLY while the transcript pager is up (so the wheel
    /// scrolls the pager). It must never be on in the inline chat flow, where
    /// it would defeat native terminal selection/copy.
    mouse_captured: bool,
    /// Whether Kitty keyboard protocol progressive enhancement was pushed at startup.
    #[cfg_attr(test, allow(dead_code))]
    /// The live inline viewport while running in Inline mode. On drop we
    /// clear from this row down so the composer's last frames (status bar,
    /// menu, spinner) don't fossilize in the user's scrollback — the inline
    /// model deliberately owns NO screen real estate once the TUI is gone
    /// (finalized output lives above the viewport via `insert_history`).
    live_inline_viewport: Option<ratatui::layout::Rect>,
}

impl TerminalGuard {
    /// Restore the screen buffer and erase any inline viewport owned by this
    /// process. An alternate-screen exit must clear the SAVED inline viewport:
    /// `enter_alt_screen` deliberately sets `live_inline_viewport` to `None`,
    /// but leaving the alternate screen reveals the normal-buffer composer that
    /// was painted before the overlay opened.
    fn restore_render_surface_on_exit<W: io::Write>(&self, stdout: &mut W) {
        if self.mouse_captured {
            let _ = execute!(stdout, DisableMouseCapture);
        }
        release_keyboard_enhancement(stdout);
        if self.mode == RenderMode::AltScreen {
            let _ = execute!(stdout, LeaveAlternateScreen);
        }
        let viewport = match self.mode {
            RenderMode::Inline => self.live_inline_viewport,
            RenderMode::AltScreen => self.saved_inline_viewport,
        };
        // An empty saved viewport means the overlay was the first frame, so the
        // normal buffer contains no TUI-owned rows and must be left untouched
        // (for example, to preserve first-install output above the shell).
        if let Some(viewport) = viewport.filter(|viewport| !viewport.is_empty()) {
            let _ = execute!(
                stdout,
                crossterm::cursor::MoveTo(0, viewport.top()),
                crossterm::terminal::Clear(crossterm::terminal::ClearType::FromCursorDown)
            );
        }
    }

    /// Bring the terminal's mouse-capture state in line with the policy
    /// (`app::wants_mouse_capture`). Idempotent: only writes the escape
    /// sequence on an actual transition.
    fn sync_mouse_capture<B>(&mut self, terminal: &mut InlineTerminal<B>, want: bool) -> Result<()>
    where
        B: Backend + io::Write,
    {
        if want == self.mouse_captured {
            return Ok(());
        }
        if want {
            execute!(terminal.backend_mut(), EnableMouseCapture)?;
        } else {
            execute!(terminal.backend_mut(), DisableMouseCapture)?;
        }
        self.mouse_captured = want;
        Ok(())
    }

    /// Switch into the alternate screen for a full-screen overlay (if not
    /// already there). The viewport is resized to the full screen by the caller.
    fn enter_alt_screen<B>(&mut self, terminal: &mut InlineTerminal<B>) -> Result<()>
    where
        B: Backend + io::Write,
    {
        if self.mode == RenderMode::AltScreen {
            return Ok(());
        }
        self.saved_inline_viewport = Some(terminal.viewport_area);
        self.saved_visible_history_extent = Some((
            terminal.visible_history_rows(),
            terminal.visible_history_bottom(),
        ));
        // Save BEFORE the overwrite below: this is the size the inline layout
        // was laid out for, restored by `leave_alt_screen` so the next inline
        // draw can detect any resize that happened while the overlay was up.
        self.saved_inline_screen_size = Some(terminal.last_known_screen_size);
        switch_screen_with_keyboard_enhancement(
            terminal.backend_mut(),
            RenderMode::AltScreen,
            &KEYBOARD_ENHANCEMENT_WANTED,
            &KEYBOARD_ENHANCEMENT_PUSHED,
        )?;
        let size = terminal.size()?;
        terminal.set_viewport_area(ratatui::layout::Rect::new(0, 0, size.width, size.height));
        terminal.clear_visible_screen()?;
        terminal.invalidate_viewport();
        terminal.last_known_screen_size = size;
        self.mode = RenderMode::AltScreen;
        // While the overlay owns the alternate screen there is no inline
        // viewport for Drop to clear.
        self.live_inline_viewport = None;
        Ok(())
    }

    /// Return to the inline-viewport model (normal scrollback). On the way back
    /// we force the next inline draw to repaint the whole viewport.
    fn leave_alt_screen<B>(&mut self, terminal: &mut InlineTerminal<B>) -> Result<()>
    where
        B: Backend + io::Write,
    {
        if self.mode == RenderMode::Inline {
            return Ok(());
        }
        switch_screen_with_keyboard_enhancement(
            terminal.backend_mut(),
            RenderMode::Inline,
            &KEYBOARD_ENHANCEMENT_WANTED,
            &KEYBOARD_ENHANCEMENT_PUSHED,
        )?;
        let fallback = {
            let size = terminal.size()?;
            ratatui::layout::Rect::new(0, size.height.saturating_sub(1), size.width, 1)
        };
        let saved_visible_history_extent = self.saved_visible_history_extent.take();
        terminal.set_viewport_area(self.saved_inline_viewport.take().unwrap_or(fallback));
        if let Some((rows, bottom)) = saved_visible_history_extent {
            terminal.set_visible_history_extent(rows, bottom);
        }
        // Restore the inline-era screen size so `resize_viewport_to` compares
        // the real size against what the inline layout last saw, not against
        // whatever the overlay draw path recorded while consuming a resize on
        // the alt screen. A size that changed anywhere across the overlay
        // round-trip then takes the full-reset path (the emulator rewrapped
        // the hidden normal screen); an unchanged size stays a cheap
        // invalidate-only repaint exactly as before.
        if let Some(size) = self.saved_inline_screen_size.take() {
            terminal.last_known_screen_size = size;
        }
        terminal.invalidate_viewport();
        self.mode = RenderMode::Inline;
        self.live_inline_viewport = Some(terminal.viewport_area);
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        #[cfg(not(test))]
        {
            let mut stdout = io::stdout();
            let _ = std::io::Write::write_all(
                &mut stdout,
                crate::terminal_proto::CursorShape::Default
                    .decscusr_sequence()
                    .as_bytes(),
            );
            let _ = std::io::Write::write_all(
                &mut stdout,
                crate::terminal_proto::osc_reset_title().as_bytes(),
            );
            self.restore_render_surface_on_exit(&mut stdout);
            let _ = disable_raw_mode();
            let _ = execute!(stdout, DisableBracketedPaste, DisableFocusChange, Show);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Windows never pushes: crossterm's `supports_keyboard_enhancement` is
    // always false there, and its legacy console API rejects the command.
    #[cfg(not(windows))]
    #[test]
    fn keyboard_enhancement_pushes_once_and_pops_once() {
        let wanted = AtomicBool::new(true);
        let pushed = AtomicBool::new(false);
        let mut out = Vec::new();
        push_keyboard_enhancement(&mut out, &wanted, &pushed).unwrap();
        push_keyboard_enhancement(&mut out, &wanted, &pushed).unwrap();
        assert_eq!(out, b"\x1b[>1u", "the disambiguate level, pushed once");
        out.clear();
        pop_keyboard_enhancement(&mut out, &pushed);
        pop_keyboard_enhancement(&mut out, &pushed);
        assert_eq!(out, b"\x1b[<1u", "popped exactly once");
    }

    #[test]
    fn keyboard_enhancement_stays_off_when_unsupported_or_never_pushed() {
        let wanted = AtomicBool::new(false);
        let pushed = AtomicBool::new(false);
        let mut out = Vec::new();
        push_keyboard_enhancement(&mut out, &wanted, &pushed).unwrap();
        pop_keyboard_enhancement(&mut out, &pushed);
        assert!(
            out.is_empty(),
            "a legacy terminal sees no protocol bytes at all"
        );
    }

    // Windows never pushes: crossterm's `supports_keyboard_enhancement` is
    // always false there, and its legacy console API rejects the command.
    #[cfg(not(windows))]
    #[test]
    fn keyboard_enhancement_tracks_independent_screen_stacks() {
        let wanted = AtomicBool::new(true);
        let pushed = AtomicBool::new(false);
        let mut out = Vec::new();
        push_keyboard_enhancement(&mut out, &wanted, &pushed).unwrap();
        for mode in [
            RenderMode::AltScreen,
            RenderMode::Inline,
            RenderMode::AltScreen,
        ] {
            switch_screen_with_keyboard_enhancement(&mut out, mode, &wanted, &pushed).unwrap();
        }
        // Exit while the pager owns the alternate screen, as Drop/panic/suspend
        // do: pop its flags before restoring the normal screen.
        pop_keyboard_enhancement(&mut out, &pushed);
        execute!(out, LeaveAlternateScreen).unwrap();

        // Replay the actual emitted commands against two independent stacks,
        // preserving pre-existing flags as a parent terminal application would.
        let mut stacks = [vec![8], vec![4]];
        let mut screen = 0;
        let mut enhanced_screens = Vec::new();
        for command in out
            .split(|byte| *byte == b'\x1b')
            .filter(|part| !part.is_empty())
        {
            match command {
                b"[>1u" => {
                    stacks[screen].push(1);
                    enhanced_screens.push(screen);
                }
                b"[<1u" => assert_eq!(stacks[screen].pop(), Some(1)),
                b"[?1049h" => screen = 1,
                b"[?1049l" => screen = 0,
                _ => panic!("unexpected terminal command: {command:?}"),
            }
        }
        assert_eq!(enhanced_screens, vec![0, 1, 0, 1]);
        assert_eq!(stacks, [vec![8], vec![4]], "both parent modes are restored");
        assert!(!pushed.load(Ordering::Acquire));
    }

    #[test]
    fn keyboard_enhancement_screen_switches_preserve_legacy_mode() {
        let wanted = AtomicBool::new(false);
        let pushed = AtomicBool::new(false);
        let mut out = Vec::new();
        for mode in [RenderMode::AltScreen, RenderMode::Inline] {
            switch_screen_with_keyboard_enhancement(&mut out, mode, &wanted, &pushed).unwrap();
        }
        assert_eq!(out, b"\x1b[?1049h\x1b[?1049l");
    }

    use crate::model::{ActivityKind, AppState, LiveReply, SessionView, TaskView};
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use octos_core::{Message, SessionKey, TaskId};
    use octos_ui_protocol::ui_protocol::{
        ApprovalDecision, ApprovalId, ApprovalRequestedEvent, PreviewId, QuestionId,
        TaskRuntimeState, TurnId, UiNotification, UiProtocolCapabilities, UserQuestion,
        UserQuestionOption, UserQuestionRequestedEvent, approval_scopes,
    };
    use ratatui::{
        backend::{ClearType, WindowSize},
        layout::{Position, Rect, Size},
    };
    use std::collections::VecDeque;
    use std::io::Write;

    fn sent_command(action: KeyAction) -> AppUiCommand {
        let KeyAction::Send(command) = action else {
            panic!("expected command action");
        };
        *command
    }

    struct FakeBackend {
        events: VecDeque<ClientEvent>,
        sent: Vec<AppUiCommand>,
    }

    impl FakeBackend {
        fn new(events: Vec<ClientEvent>) -> Self {
            Self {
                events: events.into(),
                sent: Vec::new(),
            }
        }
    }

    struct RecordingBackend {
        buf: Vec<u8>,
        size: Size,
        cursor: Position,
        clears: Vec<ClearType>,
    }

    impl RecordingBackend {
        fn new(width: u16, height: u16) -> Self {
            Self {
                buf: Vec::new(),
                size: Size::new(width, height),
                cursor: Position { x: 0, y: 0 },
                clears: Vec::new(),
            }
        }
    }

    impl Write for RecordingBackend {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Backend for RecordingBackend {
        fn draw<'a, I>(&mut self, _content: I) -> io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
        {
            Ok(())
        }

        fn hide_cursor(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn show_cursor(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn get_cursor_position(&mut self) -> io::Result<Position> {
            Ok(self.cursor)
        }

        fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
            self.cursor = position.into();
            Ok(())
        }

        fn clear(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
            self.clears.push(clear_type);
            Ok(())
        }

        fn size(&self) -> io::Result<Size> {
            Ok(self.size)
        }

        fn window_size(&mut self) -> io::Result<WindowSize> {
            Ok(WindowSize {
                columns_rows: self.size,
                pixels: Size::new(0, 0),
            })
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl AppUiBackend for FakeBackend {
        fn bootstrap(&mut self) -> Result<octos_ui_protocol::app_ui::AppUiSnapshot> {
            unreachable!("drain tests do not bootstrap the backend")
        }

        fn send(&mut self, command: AppUiCommand) -> Result<()> {
            self.sent.push(command);
            Ok(())
        }

        fn next_event(&mut self) -> Result<Option<ClientEvent>> {
            Ok(self.events.pop_front())
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::empty())
    }

    fn modified_key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn store_with_sessions(count: usize) -> Store {
        let sessions = (0..count)
            .map(|idx| SessionView {
                id: SessionKey(format!("local:test-{idx}")),
                title: format!("test {idx}"),
                profile_id: Some("coding".into()),
                messages: vec![],
                tasks: vec![],
                live_reply: None,
            })
            .collect();

        Store {
            state: AppState::new(sessions, 0, "ready".into(), None, false),
        }
    }

    fn store_with_one_peer() -> Store {
        let mut store = store_with_sessions(1);
        store.state.peer_session_meta.insert(
            SessionKey("local:tui#peer-ci-red".into()),
            crate::model::PeerMeta {
                slug: "ci-red".into(),
                brief_path: "/tmp/brief.md".into(),
                agent_staged: false,
                created: std::time::Instant::now(),
                finished_at: None,
            },
        );
        store.state.focus = FocusPane::Composer;
        store
    }

    /// #407 review P1: the dock toggle must fire on its ACTUAL bind (Alt+P and
    /// the Ctrl+L alias) — NOT Ctrl+J, which the composer eats as a newline.
    #[test]
    fn peer_dock_toggle_flips_on_alt_p_and_ctrl_l() {
        for chord in [
            modified_key(KeyCode::Char('p'), KeyModifiers::ALT),
            modified_key(KeyCode::Char('l'), KeyModifiers::CONTROL),
        ] {
            let mut store = store_with_one_peer();
            let before = store.state.peer_dock_collapsed;
            assert!(matches!(handle_key(&mut store, chord), KeyAction::Continue));
            assert_ne!(
                store.state.peer_dock_collapsed, before,
                "the dock toggle must flip on {chord:?}"
            );
        }
    }

    /// Peer operator console (BUG C): Alt+Y answers a peer's stashed approval
    /// from the dock — but ONLY when the peer's `[Alt+Y approve · Alt+N deny]`
    /// affordance is actually DRAWN this frame. It fires with the dock expanded
    /// on a normal terminal, and stays INERT (no command, stash intact) when the
    /// dock is collapsed or a full-screen overlay covers it. (The height/row-cap
    /// gate is exercised deterministically by the pure-function unit test
    /// `respond_peer_approval_targets_the_peer_and_clears_the_stash`, which calls
    /// `first_blocked_peer_with_approval` with explicit heights — here the height
    /// is queried live, so those thresholds aren't asserted through the keybind.)
    #[test]
    fn peer_dock_alt_y_answers_a_drawn_peer_approval_only_when_visible() {
        let peer = SessionKey("local:tui#peer-ci-red".into());
        let stash = |store: &mut Store| {
            store.state.pending_session_approvals.insert(
                peer.clone(),
                crate::model::ApprovalModalState::from_event(ApprovalRequestedEvent::generic(
                    peer.clone(),
                    ApprovalId::new(),
                    TurnId::new(),
                    "shell",
                    "Run shell command?",
                    "run: rm -rf target",
                )),
            );
        };
        let alt_y = modified_key(KeyCode::Char('y'), KeyModifiers::ALT);

        // Visible: dock expanded, no overlay → the key answers the peer.
        let mut store = store_with_one_peer();
        stash(&mut store);
        store.state.last_terminal_height = 24;
        store.state.peer_dock_collapsed = false;
        let AppUiCommand::RespondApproval(params) = sent_command(handle_key(&mut store, alt_y))
        else {
            panic!("expected RespondApproval");
        };
        assert_eq!(params.session_id, peer, "addressed to the peer's session");
        assert_eq!(params.decision, ApprovalDecision::Approve);
        assert!(
            !store.state.pending_session_approvals.contains_key(&peer),
            "the peer's stash entry is cleared once answered"
        );

        // Collapsed dock (pill only, no per-row affordance) → inert, stash intact.
        let mut store = store_with_one_peer();
        stash(&mut store);
        store.state.last_terminal_height = 24;
        store.state.peer_dock_collapsed = true;
        assert!(matches!(handle_key(&mut store, alt_y), KeyAction::Continue));
        assert!(
            store.state.pending_session_approvals.contains_key(&peer),
            "a collapsed dock shows no affordance — stash intact"
        );

        // Full-screen overlay covering the dock (e.g. the transcript pager) →
        // inert even with a tall height, stash intact.
        let mut store = store_with_one_peer();
        stash(&mut store);
        store.state.last_terminal_height = 24;
        store.state.peer_dock_collapsed = false;
        store.state.transcript_pager_active = true;
        assert!(app::wants_fullscreen_overlay(&store.state));
        assert!(matches!(handle_key(&mut store, alt_y), KeyAction::Continue));
        assert!(
            store.state.pending_session_approvals.contains_key(&peer),
            "a dock hidden behind a full-screen overlay is not actionable"
        );
    }

    /// Ctrl+S/Alt+S is a TOGGLE and must never stack duplicate MENU_SESSIONS
    /// frames ("sessions / sessions / …" — user report): `handle_key` runs
    /// before the menu-active routing, so an unguarded repeat kept pushing.
    #[test]
    fn ctrl_s_toggles_the_session_switcher_without_stacking() {
        let mut store = store_with_sessions(2);
        store.state.focus = FocusPane::Composer;
        let ctrl_s = modified_key(KeyCode::Char('s'), KeyModifiers::CONTROL);

        // First press opens exactly one frame.
        handle_key(&mut store, ctrl_s);
        assert_eq!(store.state.menu_stack.len(), 1);
        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .map(|f| f.id.as_str().to_string()),
            Some(crate::menu::registry::MENU_SESSIONS.to_string())
        );

        // Second press dismisses it — a toggle, NOT a second stacked frame.
        handle_key(&mut store, ctrl_s);
        assert_eq!(
            store.state.menu_stack.len(),
            0,
            "a second Ctrl+S closes the switcher instead of stacking"
        );

        // Third press opens again.
        handle_key(&mut store, ctrl_s);
        assert_eq!(store.state.menu_stack.len(), 1);
    }

    /// #407 review P1 regression: Ctrl+J stays the composer's portable newline
    /// even with peers open — the old bind was dead AND would have stolen it.
    #[test]
    fn ctrl_j_still_inserts_newline_with_peers_present() {
        let mut store = store_with_one_peer();
        let dock_before = store.state.peer_dock_collapsed;
        store.state.composer = "line one".into();
        handle_key(
            &mut store,
            modified_key(KeyCode::Char('j'), KeyModifiers::CONTROL),
        );
        assert!(
            store.state.composer.contains('\n'),
            "Ctrl+J must insert a newline: {:?}",
            store.state.composer
        );
        assert_eq!(
            store.state.peer_dock_collapsed, dock_before,
            "Ctrl+J must not toggle the dock"
        );
    }

    /// #407 review P1: the toggle must not fire behind a modal (it would land
    /// on the dock hidden under an approval/question dialog).
    #[test]
    fn peer_dock_toggle_ignored_while_modal_open() {
        let (mut store, _) = store_with_visible_approval();
        store.state.peer_session_meta.insert(
            SessionKey("local:tui#peer-ci-red".into()),
            crate::model::PeerMeta {
                slug: "ci-red".into(),
                brief_path: "/tmp/brief.md".into(),
                agent_staged: true,
                created: std::time::Instant::now(),
                finished_at: None,
            },
        );
        let before = store.state.peer_dock_collapsed;
        handle_key(
            &mut store,
            modified_key(KeyCode::Char('l'), KeyModifiers::CONTROL),
        );
        assert_eq!(
            store.state.peer_dock_collapsed, before,
            "the dock toggle must be inert while a modal owns the keyboard"
        );
    }

    fn sample_agent_record(
        session_id: &SessionKey,
        id: &str,
    ) -> octos_ui_protocol::ui_protocol::UiAgentRecord {
        octos_ui_protocol::ui_protocol::UiAgentRecord {
            agent_id: id.into(),
            parent_agent_id: None,
            session_id: session_id.clone(),
            task_id: None,
            path: "/root".into(),
            role: "worker".into(),
            nickname: id.into(),
            title: None,
            backend_kind: "native".into(),
            status: "running".into(),
            last_task: None,
            summary: None,
            output_tail: None,
            cwd: None,
            profile_id: "coding".into(),
            runtime_policy_stamp: None,
            artifact_count: 0,
            artifacts: vec![],
            created_at_ms: 1,
            updated_at_ms: 2,
        }
    }

    fn sample_goal(objective: &str) -> octos_ui_protocol::ui_protocol::UiGoalRecord {
        octos_ui_protocol::ui_protocol::UiGoalRecord {
            profile_id: Some("coding".into()),
            goal_id: "goal_01".into(),
            objective: objective.into(),
            status: "active".into(),
            token_budget: 2_000_000,
            tokens_used: 0,
            time_used_seconds: 0,
            created_at_ms: 1,
            updated_at_ms: 2,
        }
    }

    #[test]
    fn ctrl_p_toggles_goal_objective_fold_when_goal_present() {
        use crate::model::GoalObjectiveFold;
        let mut store = store_with_sessions(1);
        let sid = store.state.active_session().unwrap().id.clone();
        store.state.set_session_goal(
            &sid,
            Some(sample_goal("shader code …")),
            Some("user".into()),
        );

        // Simulate the banner having rendered FOLDED (Auto → long objective).
        store.state.goal_objective_folded_effective.set(true);
        handle_key(
            &mut store,
            modified_key(KeyCode::Char('p'), KeyModifiers::CONTROL),
        );
        assert_eq!(
            store.state.goal_objective_fold,
            GoalObjectiveFold::Unfolded,
            "Ctrl+P on a folded goal expands it",
        );

        // Simulate it now rendered UNFOLDED; Ctrl+P re-folds.
        store.state.goal_objective_folded_effective.set(false);
        handle_key(
            &mut store,
            modified_key(KeyCode::Char('p'), KeyModifiers::CONTROL),
        );
        assert_eq!(
            store.state.goal_objective_fold,
            GoalObjectiveFold::Folded,
            "Ctrl+P on an unfolded goal re-folds it",
        );
    }

    #[test]
    fn ctrl_p_is_a_noop_without_a_goal() {
        use crate::model::GoalObjectiveFold;
        let mut store = store_with_sessions(1);
        // No goal on the active session — Ctrl+P must not claim the key or
        // mutate the fold preference.
        handle_key(
            &mut store,
            modified_key(KeyCode::Char('p'), KeyModifiers::CONTROL),
        );
        assert_eq!(
            store.state.goal_objective_fold,
            GoalObjectiveFold::Auto,
            "Ctrl+P without a goal leaves the fold preference untouched",
        );
    }

    #[test]
    fn tab_cycles_chat_view_between_main_and_agents() {
        use crate::model::ChatViewTarget;
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let sid = store.state.active_session().unwrap().id.clone();
        store
            .state
            .upsert_session_agent(&sid, sample_agent_record(&sid, "ag-1"));
        store
            .state
            .upsert_session_agent(&sid, sample_agent_record(&sid, "ag-2"));

        assert_eq!(store.state.chat_view, ChatViewTarget::Main);

        // Tab cycles forward through [main, ag-1, ag-2] and wraps.
        handle_key(&mut store, key(KeyCode::Tab));
        assert_eq!(store.state.chat_view, ChatViewTarget::Agent("ag-1".into()));
        handle_key(&mut store, key(KeyCode::Tab));
        assert_eq!(store.state.chat_view, ChatViewTarget::Agent("ag-2".into()));
        handle_key(&mut store, key(KeyCode::Tab));
        assert_eq!(store.state.chat_view, ChatViewTarget::Main);

        // Shift+Tab (BackTab) steps backward.
        handle_key(&mut store, key(KeyCode::BackTab));
        assert_eq!(store.state.chat_view, ChatViewTarget::Agent("ag-2".into()));

        // Tab drives the switcher, not focus: the composer keeps focus and its
        // text is untouched by the view switch.
        assert_eq!(store.state.composer, "");
        assert_eq!(store.state.focus, FocusPane::Composer);
    }

    #[test]
    fn peeking_agent_swallows_composer_text_keys() {
        use crate::model::ChatViewTarget;
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let sid = store.state.active_session().unwrap().id.clone();
        store
            .state
            .upsert_session_agent(&sid, sample_agent_record(&sid, "ag-1"));

        // Enter the agent peek, then type: the hidden composer must not change.
        handle_key(&mut store, key(KeyCode::Tab));
        assert_eq!(store.state.chat_view, ChatViewTarget::Agent("ag-1".into()));
        handle_key(&mut store, key(KeyCode::Char('x')));
        handle_key(&mut store, key(KeyCode::Char('y')));
        assert_eq!(store.state.composer, "");

        // Esc backs out to the main chat, where typing works again.
        handle_key(&mut store, key(KeyCode::Esc));
        assert_eq!(store.state.chat_view, ChatViewTarget::Main);
        handle_key(&mut store, key(KeyCode::Char('z')));
        assert_eq!(store.state.composer, "z");
    }

    /// Open the `@` file picker over a fixed in-memory listing (no fs scan):
    /// composer holds "see @" (the trigger `@` last), the picker state is set,
    /// and the picker menu is the active frame — the exact state
    /// `handle_composer_char_input('@')` produces.
    fn open_file_picker(store: &mut Store) {
        store.state.set_composer_text("see @");
        store.state.file_picker = Some(crate::file_picker::FilePickerState {
            root: "ws".into(),
            files: vec!["a.rs".into()],
            truncated: false,
        });
        store.open_menu(crate::menu::MenuId::from(
            crate::menu::registry::MENU_FILE_PICKER,
        ));
    }

    #[test]
    fn modified_keys_leave_composer_frozen_while_file_picker_open() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        open_file_picker(&mut store);
        assert_eq!(store.state.composer, "see @");

        // #363 review: Ctrl+W must NOT reach the hidden draft while the
        // picker owns the keyboard — it would eat the trigger `@` (and the
        // word before it) and break Esc's exact-restore contract.
        handle_key(
            &mut store,
            modified_key(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        assert_eq!(
            store.state.composer, "see @",
            "composer is frozen while the picker owns the keyboard"
        );

        // Sanity: with the picker closed the same key edits the draft again —
        // proving the freeze above came from the picker gate specifically.
        store.cancel_composer_file_picker();
        assert_eq!(store.state.composer, "see ");
        handle_key(
            &mut store,
            modified_key(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        assert_ne!(store.state.composer, "see ");
    }

    #[test]
    fn esc_cancels_shell_escape_draft_before_interrupting_turn() {
        // #364 review: arm precedence — Esc on a `!` draft discards the draft
        // and must NEVER fall through to the interrupt arm, even mid-turn.
        let mut store = store_with_live_reply_text("working…");
        store.state.focus = FocusPane::Composer;
        assert!(
            store.state.active_turn().is_some(),
            "precondition: a turn is live, so plain Esc WOULD interrupt"
        );
        store.state.set_composer_text("!ls -la");

        let action = handle_key(&mut store, key(KeyCode::Esc));
        assert!(
            matches!(action, KeyAction::Continue),
            "first Esc cancels the draft without sending anything"
        );
        assert_eq!(store.state.composer, "");
        assert!(!store.shell_escape_mode_active());
    }

    #[test]
    fn esc_closes_file_picker_without_interrupting_turn() {
        // #363 review: arm precedence — Esc with the picker open cancels the
        // picker (restoring the pre-`@` draft) and never reaches the
        // interrupt arm.
        let mut store = store_with_live_reply_text("working…");
        store.state.focus = FocusPane::Composer;
        open_file_picker(&mut store);

        let action = handle_key(&mut store, key(KeyCode::Esc));
        assert!(matches!(action, KeyAction::Continue));
        assert!(store.state.file_picker.is_none(), "picker state cleared");
        assert_eq!(
            store.state.composer, "see ",
            "trigger `@` removed; draft restored to its pre-`@` text"
        );
        assert!(!store.state.menu_stack.is_active(), "picker frame closed");
    }

    #[test]
    fn peek_owns_keyboard_swallows_ctrl_u_and_scrolls_its_own_offset() {
        use crate::model::ChatViewTarget;
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.composer = "keep me".into();
        let sid = store.state.active_session().unwrap().id.clone();
        store
            .state
            .upsert_session_agent(&sid, sample_agent_record(&sid, "ag-1"));

        handle_key(&mut store, key(KeyCode::Tab));
        assert_eq!(store.state.chat_view, ChatViewTarget::Agent("ag-1".into()));

        // Ctrl+U runs BEFORE the old guard in handle_key; the peek must own it so
        // it can't clear the hidden draft.
        handle_key(
            &mut store,
            modified_key(KeyCode::Char('u'), KeyModifiers::CONTROL),
        );
        assert_eq!(store.state.composer, "keep me");

        // Up scrolls the peek's OWN offset, leaving the main transcript scroll be.
        handle_key(&mut store, key(KeyCode::Up));
        assert_eq!(store.state.agent_view_scroll, 1);
        assert_eq!(store.state.transcript_scroll, 0);
    }

    #[test]
    fn tab_in_pager_does_not_enter_peek() {
        use crate::model::ChatViewTarget;
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let sid = store.state.active_session().unwrap().id.clone();
        store
            .state
            .upsert_session_agent(&sid, sample_agent_record(&sid, "ag-1"));
        store.state.transcript_pager_active = true;

        // A peek is only entered from the inline chat; Tab in the pager is a
        // no-op (so leaving states never strands the app in alt-screen).
        handle_key(&mut store, key(KeyCode::Tab));
        assert_eq!(store.state.chat_view, ChatViewTarget::Main);
    }

    #[test]
    fn stale_agent_selection_keeps_composer_editable() {
        use crate::model::ChatViewTarget;
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        // Selection points at an agent absent from the roster: `agent_view_active`
        // is false, so the visible inline composer must remain editable.
        store.state.chat_view = ChatViewTarget::Agent("ghost".into());

        handle_key(&mut store, key(KeyCode::Char('z')));
        assert_eq!(store.state.composer, "z");
    }

    fn store_with_live_reply_text(text: &str) -> Store {
        let session = SessionView {
            id: SessionKey("local:test".into()),
            title: "test".into(),
            profile_id: Some("coding".into()),
            messages: vec![],
            tasks: vec![],
            live_reply: Some(LiveReply {
                turn_id: TurnId::new(),
                text: text.into(),
            }),
        };
        Store {
            state: AppState::new(vec![session], 0, "ready".into(), None, false),
        }
    }

    // --- command-history Up/Down recall wiring (crate::history) ---

    fn composer_store_with_history(entries: &[&str]) -> Store {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.composer_history = crate::history::ComposerHistory::from_entries(
            entries.iter().map(|s| s.to_string()).collect(),
        );
        store
    }

    /// Esc's slash dismiss is scoped to the popup's OWN token. A draft that
    /// carries arguments — typed or pasted — is the user's work and must
    /// survive: `set_composer_text("")` used to wipe the lot, so closing the
    /// autocomplete on `/mcp upsert server <pasted body>` destroyed the body.
    #[test]
    fn esc_keeps_a_slash_draft_that_carries_arguments() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        handle_key(&mut store, key(KeyCode::Char('/')));
        for ch in "mcp upsert server ".chars() {
            handle_key(&mut store, key(KeyCode::Char(ch)));
        }
        handle_terminal_event(
            &mut store,
            Event::Paste("{\n  \"name\": \"docs\",\n  \"cmd\": \"npx docs-mcp\"\n}".into()),
        );
        assert!(store.state.menu_stack.is_active(), "precondition: popup up");
        let draft = store.state.composer.clone();
        assert!(draft.starts_with("/mcp upsert server {"));

        handle_key(&mut store, key(KeyCode::Esc));
        assert!(
            !store.state.menu_stack.is_active(),
            "Esc still closes the popup"
        );
        assert_eq!(
            store.state.composer, draft,
            "the typed command and its pasted body survive the dismiss"
        );
    }

    /// The same protection for a whitespace-free pasted blob (a URL, a base64
    /// body): the argument test above keys on whitespace, which such a paste
    /// has none of — the boxed-up paste itself is what marks it as real work.
    #[test]
    fn esc_keeps_a_slash_draft_holding_a_whitespace_free_paste() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        handle_key(&mut store, key(KeyCode::Char('/')));
        for ch in "fetch".chars() {
            handle_key(&mut store, key(KeyCode::Char(ch)));
        }
        handle_terminal_event(&mut store, Event::Paste("x".repeat(500)));
        let draft = store.state.composer.clone();

        handle_key(&mut store, key(KeyCode::Esc));
        assert!(!store.state.menu_stack.is_active());
        assert_eq!(
            store.state.composer, draft,
            "a boxed paste is never 'just the filter token'"
        );
    }

    /// The bare token IS the popup's own text: Esc still dismisses it, so the
    /// next `/` reopens the popup instead of appending into a leftover.
    #[test]
    fn esc_still_dismisses_a_bare_slash_token() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        handle_key(&mut store, key(KeyCode::Char('/')));
        for ch in "mcp".chars() {
            handle_key(&mut store, key(KeyCode::Char(ch)));
        }

        handle_key(&mut store, key(KeyCode::Esc));
        assert!(!store.state.menu_stack.is_active());
        assert_eq!(
            store.state.composer, "",
            "a bare command token is the popup's own draft — Esc dismisses it"
        );

        // And a token completed to "/mcp " for argument typing is still bare.
        handle_key(&mut store, key(KeyCode::Char('/')));
        for ch in "mcp ".chars() {
            handle_key(&mut store, key(KeyCode::Char(ch)));
        }
        handle_key(&mut store, key(KeyCode::Esc));
        assert_eq!(
            store.state.composer, "",
            "a trailing space is not an argument"
        );
    }

    fn status_menu_store() -> Store {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.open_menu(crate::menu::MenuId::from(
            crate::menu::registry::MENU_STATUS,
        ));
        store
    }

    fn frame_preview_scroll(store: &Store) -> usize {
        store
            .state
            .menu_stack
            .active()
            .expect("active frame")
            .preview_scroll
    }

    /// PgUp/PgDn scroll the preview pane. Rows past the pane's height used to
    /// be unreachable entirely — the Snapshot pane silently dropped them.
    #[test]
    fn page_keys_scroll_the_menu_preview_and_clamp_at_both_ends() {
        let mut store = status_menu_store();
        let rows = active_menu_preview_row_count(&store);
        assert!(
            rows > 1,
            "precondition: the Snapshot preview has rows to scroll, got {rows}"
        );

        handle_key(&mut store, key(KeyCode::PageDown));
        assert_eq!(
            frame_preview_scroll(&store),
            preview_layout::PREVIEW_SCROLL_STEP.min(rows - 1)
        );

        // Paging past the end clamps to the shared bound, never beyond.
        for _ in 0..50 {
            handle_key(&mut store, key(KeyCode::PageDown));
        }
        assert_eq!(
            frame_preview_scroll(&store),
            preview_layout::max_preview_scroll(rows),
            "scrolling stops with the last row at the top of the pane"
        );

        // And back to the top, without going negative.
        for _ in 0..50 {
            handle_key(&mut store, key(KeyCode::PageUp));
        }
        assert_eq!(frame_preview_scroll(&store), 0);
    }

    /// `<`/`>` (and `,`/`.`) are the terminal-proof twin of PgUp/PgDn. The
    /// chat runs in the terminal's NORMAL buffer, where emulators claim the
    /// page keys for their own scrollback — VS Code's `terminal.scrollUpPage`
    /// / `scrollDownPage` default to plain PgUp/PgDn on macOS, gated on
    /// `!terminalAltBufferActive`, and are skipped from the shell — so the
    /// escape sequence never reaches this process and the pane looked frozen.
    /// A plain character always arrives.
    #[test]
    fn angle_keys_scroll_the_preview_when_the_terminal_eats_the_page_keys() {
        let mut store = status_menu_store();
        let rows = active_menu_preview_row_count(&store);
        assert!(rows > 1, "precondition: rows to scroll, got {rows}");
        let step = preview_layout::PREVIEW_SCROLL_STEP.min(rows - 1);

        // `>` arrives as a SHIFTED character on a US layout; `.` is the same
        // binding unshifted. Both must scroll, and both must come back.
        for (down, up) in [('>', '<'), ('.', ',')] {
            handle_key(
                &mut store,
                modified_key(KeyCode::Char(down), KeyModifiers::SHIFT),
            );
            assert_eq!(
                frame_preview_scroll(&store),
                step,
                "`{down}` pages the preview down"
            );
            handle_key(&mut store, key(KeyCode::Char(up)));
            assert_eq!(
                frame_preview_scroll(&store),
                0,
                "`{up}` pages it back to the top"
            );
        }
    }

    /// A menu opened over a non-empty composer routes keystrokes to the draft,
    /// which left the page keys dead there. They are not composer edits — the
    /// pane is on screen and must still scroll — while `<`/`>` stay TEXT.
    #[test]
    fn page_keys_still_scroll_the_preview_over_a_composer_draft() {
        let mut store = status_menu_store();
        store.state.set_composer_text("half-typed prompt");
        assert!(
            menu_composer_edit_active(&store),
            "precondition: draft branch"
        );

        handle_key(&mut store, key(KeyCode::PageDown));
        assert!(
            frame_preview_scroll(&store) > 0,
            "PgDn scrolls the pane instead of being swallowed by the draft"
        );

        handle_key(
            &mut store,
            modified_key(KeyCode::Char('>'), KeyModifiers::SHIFT),
        );
        assert_eq!(
            store.state.composer, "half-typed prompt>",
            "but a character is still text while a draft is being edited"
        );
    }

    /// The two axes are independent: item navigation must not disturb the
    /// preview's scroll, and scrolling must not move the selection.
    #[test]
    fn preview_scroll_and_item_selection_are_independent() {
        let mut store = status_menu_store();

        handle_key(&mut store, key(KeyCode::PageDown));
        let scrolled = frame_preview_scroll(&store);
        assert!(scrolled > 0, "precondition: the pane scrolled");

        handle_key(&mut store, key(KeyCode::Down));
        assert_eq!(
            frame_preview_scroll(&store),
            scrolled,
            "Down leaves the pane where it was"
        );
        let selected = store
            .state
            .menu_stack
            .active()
            .expect("active frame")
            .selected_index;
        assert_eq!(selected, 1, "and still moves the selection");

        handle_key(&mut store, key(KeyCode::PageUp));
        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .expect("active frame")
                .selected_index,
            selected,
            "PgUp scrolls the pane without moving the selection"
        );
    }

    #[test]
    fn esc_dismisses_slash_popup_draft_and_applies_settled_restore() {
        // Esc on the slash popup dismisses the WHOLE popup including its
        // composer draft (codex's dismiss semantics). Leaving "/" behind made
        // the next `/` append ("//", no popup) and blocked the settled
        // interrupt-restore's menu-close retry (the hook must never clobber a
        // real draft, and "/" read as one).
        let mut store = store_with_live_reply_text("streaming");
        let session_id = store.state.sessions[0].id.clone();
        let turn_id = store.state.sessions[0]
            .live_reply
            .as_ref()
            .expect("live turn")
            .turn_id
            .clone();
        store.state.record_submitted_user_prompt(
            session_id.clone(),
            turn_id.clone(),
            "the interrupted prompt".into(),
        );
        store.state.focus = FocusPane::Composer;

        // Esc interrupts (arms the deferred restore), `/` opens the popup.
        handle_key(&mut store, key(KeyCode::Esc));
        handle_key(&mut store, key(KeyCode::Char('/')));
        assert!(store.state.menu_stack.is_active());
        assert_eq!(store.state.composer, "/");

        // The turn settles while the popup is open: restore defers again.
        store.apply_event(AppUiEvent::Protocol(
            octos_ui_protocol::ui_protocol::UiNotification::TurnError(
                octos_ui_protocol::ui_protocol::TurnErrorEvent {
                    token_usage: None,
                    partial_result: None,
                    session_id,
                    topic: None,
                    turn_id,
                    code: "interrupted".into(),
                    message: "turn interrupted by client".into(),
                },
            ),
        ));
        assert!(store.state.menu_stack.is_active(), "popup stays up");

        // Esc dismisses the popup AND its slash draft; the settled restore
        // then lands in the now-empty composer.
        handle_key(&mut store, key(KeyCode::Esc));
        assert!(!store.state.menu_stack.is_active());
        assert_eq!(
            store.state.composer, "the interrupted prompt",
            "dismissing the popup hands the interrupted prompt back"
        );
    }

    #[test]
    fn slash_popup_opens_mid_turn_after_esc_interrupt() {
        // The reported flow: a long turn is streaming, the status line coaches
        // "Esc interrupt | /stop to close". The user presses Esc, the turn
        // keeps streaming (interrupts are async — or the turn is wedged), then
        // they type `/`. The popup must open: the interrupt must NOT have
        // filled the composer behind their back while the turn is still live.
        let mut store = store_with_live_reply_text("streaming");
        let session_id = store.state.sessions[0].id.clone();
        let turn_id = store.state.sessions[0]
            .live_reply
            .as_ref()
            .expect("live turn")
            .turn_id
            .clone();
        store.state.record_submitted_user_prompt(
            session_id,
            turn_id,
            "do a full code review pls".into(),
        );
        store.state.focus = FocusPane::Composer;

        let action = handle_key(&mut store, key(KeyCode::Esc));
        assert!(
            matches!(action, KeyAction::Send(_)),
            "Esc interrupts the active turn"
        );
        assert!(
            store.state.composer.is_empty(),
            "the composer stays empty while the interrupted turn still streams"
        );

        handle_key(&mut store, key(KeyCode::Char('/')));
        assert!(
            store.state.menu_stack.is_active(),
            "`/` must open the slash popup mid-turn after an Esc interrupt"
        );
        assert_eq!(store.state.composer, "/");
    }

    #[test]
    fn up_from_empty_composer_recalls_newest_then_older() {
        let mut store = composer_store_with_history(&["older", "newest"]);
        handle_key(&mut store, key(KeyCode::Up));
        assert_eq!(store.state.composer, "newest");
        handle_key(&mut store, key(KeyCode::Up));
        assert_eq!(store.state.composer, "older");
    }

    #[test]
    fn up_from_nonempty_composer_does_not_recall() {
        let mut store = composer_store_with_history(&["entry"]);
        store.state.set_composer_text("typed draft");
        handle_key(&mut store, key(KeyCode::Up));
        // Gate: recall only starts from an empty composer; the draft is intact.
        assert_eq!(store.state.composer, "typed draft");
    }

    #[test]
    fn down_past_newest_history_returns_to_empty_draft() {
        let mut store = composer_store_with_history(&["a", "b"]);
        handle_key(&mut store, key(KeyCode::Up)); // → "b" (newest)
        assert_eq!(store.state.composer, "b");
        handle_key(&mut store, key(KeyCode::Down)); // past newest → empty draft
        assert_eq!(store.state.composer, "");
    }

    #[test]
    fn up_steps_history_through_multiline_recalled_entries() {
        let mut store = composer_store_with_history(&["older", "line1\nline2"]);
        handle_key(&mut store, key(KeyCode::Up)); // recall newest (multiline)
        assert_eq!(store.state.composer, "line1\nline2");
        // Up again steps to the OLDER entry rather than moving the cursor up a
        // line inside the recalled multiline draft.
        handle_key(&mut store, key(KeyCode::Up));
        assert_eq!(store.state.composer, "older");
    }

    #[test]
    fn clearing_composer_resets_history_navigation() {
        let mut store = composer_store_with_history(&["older", "newest"]);
        handle_key(&mut store, key(KeyCode::Up)); // recall "newest"
        assert_eq!(store.state.composer, "newest");
        assert!(store.state.composer_history.is_navigating());
        store.state.clear_current_composer_draft(); // Ctrl+U path
        assert!(!store.state.composer_history.is_navigating());
        // Up after clear recalls the newest again — not a stale 2-press no-op.
        handle_key(&mut store, key(KeyCode::Up));
        assert_eq!(store.state.composer, "newest");
    }

    #[test]
    fn accepted_plain_prompt_is_recorded() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.set_composer_text("hello there");
        let _ = store.compose_command();
        assert_eq!(store.state.composer_history.entries(), &["hello there"]);
    }

    #[test]
    fn readonly_rejected_prompt_is_not_recorded() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.readonly = true;
        store.state.set_composer_text("never sent");
        let _ = store.compose_command();
        // A prompt rejected by the readonly guard must not reach history.
        assert!(store.state.composer_history.entries().is_empty());
    }

    #[test]
    fn accepted_no_arg_slash_is_recorded() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        // `/theme` is `always()`-available and history-safe; it opens the theme
        // menu (a pure-client `Accepted(None)`), so it must be recorded even
        // though it emits no backend command.
        store.state.set_composer_text("/theme");
        let command = store.compose_command();
        assert!(
            command.is_none(),
            "/theme opens a menu and sends no backend command"
        );
        assert_eq!(store.state.composer_history.entries(), &["/theme"]);
    }

    #[test]
    fn bare_loop_in_readonly_is_not_recorded() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.readonly = true;
        // Bare `/loop` is history-safe and registry-available (it is
        // READ-gated, so readonly does not hide it), but the dispatcher rejects
        // it before it runs (here: unavailable in this mock/disconnected store;
        // in a live readonly session it is the `require_mutating_appui_method`
        // block — see `store::tests::bare_loop_in_readonly_mutating_is_not_recorded`).
        // Either way a rejected command must NOT persist (the regression fix).
        store.state.set_composer_text("/loop");
        let _ = store.compose_command();
        assert!(
            store.state.composer_history.entries().is_empty(),
            "a rejected bare /loop must not reach history"
        );
    }

    fn onboarding_capabilities_event() -> ClientEvent {
        ClientEvent::Capabilities(crate::client_event::CapabilitiesClientEvent {
            result: crate::model::ConfigCapabilitiesListResult {
                capabilities: UiProtocolCapabilities::new(
                    &[crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE],
                    &[],
                ),
            },
            message: "Octos UI capabilities refreshed: 1 method".into(),
        })
    }

    #[test]
    fn ctrl_y_stages_last_reply_for_clipboard() {
        let mut store = store_with_live_reply_text("answer to copy");

        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('y'), KeyModifiers::CONTROL),
        );

        assert!(matches!(action, KeyAction::Continue));
        assert_eq!(
            store.state.pending_clipboard.as_deref(),
            Some("answer to copy")
        );
    }

    #[test]
    fn flush_pending_clipboard_writes_osc52_and_clears_the_request() {
        // Drain into an in-memory sink (NOT real stdout) so `cargo test` can't
        // emit OSC 52 to the developer's terminal and overwrite their clipboard
        // (codex P2). This also lets us assert the exact bytes written.
        let mut store = store_with_live_reply_text("answer");
        store.state.pending_clipboard = Some("answer".into());

        let mut sink: Vec<u8> = Vec::new();
        flush_pending_clipboard_to(&mut store, &mut sink);

        // The one-shot field is drained so a copy cannot re-fire on every tick.
        assert!(store.state.pending_clipboard.is_none());
        // And the OSC 52 sequence for "answer" was written to the sink.
        assert_eq!(
            String::from_utf8(sink).unwrap(),
            crate::clipboard::osc52_copy_sequence("answer")
        );
    }

    #[test]
    fn flush_pending_clipboard_writes_nothing_when_unset() {
        let mut store = store_with_live_reply_text("answer");
        store.state.pending_clipboard = None;

        let mut sink: Vec<u8> = Vec::new();
        flush_pending_clipboard_to(&mut store, &mut sink);

        assert!(
            sink.is_empty(),
            "no OSC 52 should be emitted with nothing staged"
        );
    }

    #[test]
    fn decision_arrival_arms_the_terminal_bell() {
        // Spec task-approval-ux-salience: an approval materialized after 5
        // silent minutes with zero salience. Arrival must arm exactly one
        // bell; unrelated events must not re-arm after the drain.
        let (mut store, _approval_id) = store_with_visible_approval();
        assert!(
            store.state.pending_decision_bell,
            "approval arrival must arm the bell"
        );
        store.state.pending_decision_bell = false;
        store.state.status = "tick".into();
        assert!(
            !store.state.pending_decision_bell,
            "unrelated state changes must not re-arm"
        );

        let (question_store, _question_id) = store_with_visible_user_question();
        assert!(
            question_store.state.pending_decision_bell,
            "question arrival must arm the bell too"
        );
    }

    fn store_with_visible_approval() -> (Store, ApprovalId) {
        let mut store = store_with_sessions(1);
        let approval_id = ApprovalId::new();

        store.apply_event(AppUiEvent::Protocol(UiNotification::ApprovalRequested(
            ApprovalRequestedEvent::generic(
                store.state.sessions[0].id.clone(),
                approval_id.clone(),
                TurnId::new(),
                "shell",
                "Run command",
                "cargo test",
            ),
        )));

        (store, approval_id)
    }

    fn store_with_visible_user_question() -> (Store, QuestionId) {
        let mut store = store_with_sessions(1);
        let question_id = QuestionId::new();

        store.apply_event(AppUiEvent::Protocol(UiNotification::UserQuestionRequested(
            UserQuestionRequestedEvent::new(
                store.state.sessions[0].id.clone(),
                question_id.clone(),
                TurnId::new(),
                "Pick a framework",
                "The agent needs a framework choice to proceed.",
                vec![UserQuestion {
                    header: "Framework".into(),
                    question: "Which web framework?".into(),
                    options: vec![
                        UserQuestionOption {
                            label: "axum".into(),
                            description: "tokio-native".into(),
                        },
                        UserQuestionOption {
                            label: "actix".into(),
                            description: "actor-based".into(),
                        },
                    ],
                    multi_select: false,
                    allow_free_text: true,
                }],
            ),
        )));

        (store, question_id)
    }

    #[test]
    fn esc_hidden_user_question_can_be_reopened_via_recovery_key() {
        // DO-NOT-SHIP #1: an accidental Esc hides the picker; the recovery key
        // (Ctrl+R/Alt+a) must re-open it just like a hidden approval, route keys back
        // to the picker, and let the user submit a valid response.
        let (mut store, question_id) = store_with_visible_user_question();

        // Esc hides the picker without answering it.
        store.close_modal();
        assert!(
            !store
                .state
                .user_question
                .as_ref()
                .expect("question still pending")
                .visible
        );
        assert!(!store.state.user_question_auto_open);

        // The recovery key re-opens the hidden question.
        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('a'), KeyModifiers::ALT)
            ),
            KeyAction::Continue
        ));
        assert!(
            store
                .state
                .user_question
                .as_ref()
                .expect("question still pending")
                .visible
        );
        assert!(store.state.user_question_auto_open);
        assert_eq!(store.state.focus, FocusPane::Composer);

        // Keys route to the picker again: select an option, then Enter submits a
        // valid response.
        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char(' '))),
            KeyAction::Continue
        ));
        let action = handle_key(&mut store, key(KeyCode::Enter));
        let AppUiCommand::RespondUserQuestion(params) = sent_command(action) else {
            panic!("expected RespondUserQuestion command");
        };
        assert_eq!(params.question_id, question_id);
        assert_eq!(params.answers.len(), 1);
        assert_eq!(params.answers[0].selected_labels, vec!["axum".to_string()]);
        assert!(store.state.user_question.is_none());
    }

    #[test]
    fn esc_on_a_parked_approval_interrupts_the_turn_in_one_press() {
        // Fix 2: a turn parked on an approval can be waiting BEFORE any reply
        // streams, so `active_turn()` (which needs a `live_reply`) is None and the
        // plain `interrupt_command()` no-ops. Esc must STILL interrupt the parked
        // turn — not merely hide the card (the old two-step trap) — by building
        // the interrupt from the decision's own turn id.
        let (mut store, _approval_id) = store_with_visible_approval();
        let expected_session = store.state.sessions[0].id.clone();
        let expected_turn = store
            .state
            .approval
            .as_ref()
            .expect("approval pending")
            .turn_id
            .clone();
        assert!(
            store.state.active_turn().is_none(),
            "no live_reply: the interrupt must come from the decision's turn id"
        );

        let action = handle_key(&mut store, key(KeyCode::Esc));

        let AppUiCommand::InterruptTurn(params) = sent_command(action) else {
            panic!("Esc on a parked approval must issue an interrupt, not hide the card");
        };
        assert_eq!(params.session_id, expected_session);
        assert_eq!(params.turn_id, expected_turn);
        // The card is NOT silently hidden into the pending-but-invisible limbo: it
        // stays until the server-side cancel lands, exactly like Ctrl+C.
        assert!(
            store.state.approval.as_ref().is_some_and(|a| a.visible),
            "interrupt must not hide the card the way the old Esc did"
        );
    }

    #[test]
    fn esc_on_a_parked_question_interrupts_the_turn_in_one_press() {
        // Same one-press interrupt for a parked AskUserQuestion picker.
        let (mut store, _question_id) = store_with_visible_user_question();
        let expected_turn = store
            .state
            .user_question
            .as_ref()
            .expect("question pending")
            .turn_id
            .clone();

        let action = handle_key(&mut store, key(KeyCode::Esc));

        let AppUiCommand::InterruptTurn(params) = sent_command(action) else {
            panic!("Esc on a parked question must issue an interrupt, not hide the picker");
        };
        assert_eq!(params.turn_id, expected_turn);
        assert!(
            store
                .state
                .user_question
                .as_ref()
                .is_some_and(|q| q.visible),
            "interrupt must not hide the picker the way the old Esc did"
        );
    }

    #[test]
    fn ctrl_c_interrupts_a_parked_decision_even_without_a_live_reply() {
        // The old Ctrl+C path called `interrupt_command()`, which no-ops when a
        // decision parks a turn before any reply streams. Route it through the
        // decision-aware interrupt so Ctrl+C reliably cancels a parked turn.
        let (mut store, _approval_id) = store_with_visible_approval();
        assert!(store.state.active_turn().is_none());

        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );

        assert!(
            matches!(sent_command(action), AppUiCommand::InterruptTurn(_)),
            "Ctrl+C on a parked decision must interrupt, not no-op"
        );
    }

    // ---- task-esc-reconciles-phantom-turn: the REAL key entry must reach the
    // phantom recovery (the store method alone was a false green).

    fn phantom_store() -> (Store, SessionKey) {
        let mut store = store_with_sessions(1);
        let session_id = store.state.sessions[0].id.clone();
        store.state.set_run_state_in_progress();
        store.state.run_state_started_at = Some(
            std::time::Instant::now()
                - std::time::Duration::from_secs(crate::store::PHANTOM_RUN_STATE_PROBE_SECS + 1),
        );
        assert!(store.phantom_in_progress(&session_id));
        (store, session_id)
    }

    fn hydrate_caps() -> crate::menu::CapabilitySet {
        crate::menu::CapabilitySet::from_methods_and_features(
            [crate::model::APPUI_METHOD_SESSION_HYDRATE],
            [crate::model::APPUI_FEATURE_SESSION_HYDRATE_V1],
        )
    }

    #[test]
    fn esc_key_in_phantom_state_probes_then_second_esc_resets() {
        let (mut store, _session_id) = phantom_store();
        store.state.capabilities = Some(hydrate_caps());

        let first = handle_key(&mut store, key(KeyCode::Esc));
        assert!(
            matches!(first, KeyAction::Send(ref command) if matches!(**command, AppUiCommand::HydrateSession(_))),
            "first Esc must probe"
        );
        assert_eq!(store.state.status, t!("status.phantom_turn_probing"));

        let second = handle_key(&mut store, key(KeyCode::Esc));
        assert!(matches!(second, KeyAction::Continue));
        assert_eq!(store.state.run_state, crate::model::SessionRunState::Idle);
        assert_eq!(store.state.status, t!("status.phantom_turn_reset_by_user"));
    }

    #[test]
    fn esc_key_in_phantom_state_with_evidence_sends_drained_submit() {
        let (mut store, session_id) = phantom_store();
        // Turn-scoped evidence: the last started turn reached its terminal.
        let turn_id = TurnId::new();
        store.apply_event(AppUiEvent::Protocol(UiNotification::TurnStarted(
            octos_ui_protocol::ui_protocol::TurnStartedEvent {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                timestamp: chrono::Utc::now(),
                topic: None,
            },
        )));
        store.apply_event(AppUiEvent::Protocol(UiNotification::TurnError(
            octos_ui_protocol::ui_protocol::TurnErrorEvent {
                token_usage: None,
                partial_result: None,
                session_id: session_id.clone(),
                topic: None,
                turn_id,
                code: "interrupted".into(),
                message: "turn interrupted by client".into(),
            },
        )));
        // The incident's late frame re-armed InProgress with nothing behind it.
        store.state.sessions[0].live_reply = None;
        store.state.pre_token_turns.clear();
        store.state.run_state = crate::model::SessionRunState::InProgress;
        store.state.run_state_started_at = Some(
            std::time::Instant::now()
                - std::time::Duration::from_secs(crate::store::PHANTOM_RUN_STATE_PROBE_SECS + 1),
        );
        store
            .state
            .pending_messages
            .push("queued behind phantom".into());
        assert!(store.phantom_in_progress(&session_id));

        let action = handle_key(&mut store, key(KeyCode::Esc));

        match action {
            KeyAction::Send(command) => match *command {
                AppUiCommand::SubmitPrompt(params) => {
                    let text = params.input.iter().find_map(|item| match item {
                        octos_ui_protocol::ui_protocol::InputItem::Text { text } => {
                            Some(text.clone())
                        }
                        _ => None,
                    });
                    assert_eq!(text.as_deref(), Some("queued behind phantom"));
                }
                other => panic!("expected SubmitPrompt, got {other:?}"),
            },
            _ => panic!("expected Send"),
        }
        assert!(store.state.pending_messages.is_empty());
    }

    #[test]
    fn ctrl_c_key_in_phantom_state_reaches_recovery() {
        let (mut store, _session_id) = phantom_store();
        store.state.capabilities = None;

        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );

        assert!(matches!(action, KeyAction::Continue));
        assert_eq!(store.state.run_state, crate::model::SessionRunState::Idle);
        assert_eq!(store.state.status, t!("status.phantom_turn_reset_by_user"));
    }

    #[test]
    fn esc_key_when_idle_refocuses_composer_without_command() {
        let mut store = store_with_sessions(1);
        assert_eq!(store.state.run_state, crate::model::SessionRunState::Idle);

        let action = handle_key(&mut store, key(KeyCode::Esc));

        assert!(matches!(action, KeyAction::Continue));
        assert_eq!(store.state.run_state, crate::model::SessionRunState::Idle);
        assert_eq!(store.state.focus, FocusPane::Composer);
    }

    #[test]
    fn ctrl_c_with_nothing_to_interrupt_shows_quit_hint_not_silent_noop() {
        // Trap seen live: gateway down → onboarding wizard up → no active turn,
        // no pending decision. Ctrl+C used to return Continue with NO feedback,
        // and with plain keys eaten by the wizard filter the only way out was
        // the undocumented Ctrl+Q (or kill -9). First press must say how to quit.
        let mut store = store_with_sessions(1);
        assert!(store.state.active_turn().is_none());

        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );

        assert!(matches!(action, KeyAction::Continue));
        assert_ne!(
            store.state.status, "ready",
            "first idle Ctrl+C must surface a quit hint in the status line"
        );
    }

    #[test]
    fn ctrl_c_double_press_quits_when_nothing_to_interrupt() {
        let mut store = store_with_sessions(1);

        handle_key(
            &mut store,
            modified_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );
        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );

        assert!(
            matches!(action, KeyAction::Quit),
            "second consecutive idle Ctrl+C must quit the TUI"
        );
    }

    #[test]
    fn any_other_key_disarms_the_pending_ctrl_c_quit() {
        let mut store = store_with_sessions(1);

        handle_key(
            &mut store,
            modified_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );
        handle_key(&mut store, key(KeyCode::Char('x')));
        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );

        assert!(
            matches!(action, KeyAction::Continue),
            "a key between the two Ctrl+C presses must re-arm instead of quitting"
        );
    }

    #[test]
    fn ctrl_c_interrupt_of_a_live_turn_never_arms_the_quit() {
        let turn_id = TurnId::new();
        let mut store = store_with_sessions(1);
        store.state.sessions[0].live_reply = Some(LiveReply {
            turn_id: turn_id.clone(),
            text: "streaming".into(),
        });

        let first = handle_key(
            &mut store,
            modified_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );
        assert!(matches!(
            sent_command(first),
            AppUiCommand::InterruptTurn(_)
        ));

        // Turn still live (server hasn't confirmed the interrupt): a second
        // Ctrl+C must interrupt again, not fall through to Quit.
        let second = handle_key(
            &mut store,
            modified_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );
        assert!(
            matches!(sent_command(second), AppUiCommand::InterruptTurn(_)),
            "Ctrl+C while a turn is live must keep interrupting, never quit"
        );
    }

    #[test]
    fn enter_selects_the_highlighted_option_without_space() {
        // mini5 "llm questions can not get user inputs": navigating to an option
        // and pressing Enter (the natural confirm) previously submitted an EMPTY
        // answer `[{}]` because only Space toggled a selection. A bare Enter must
        // now CHOOSE the highlighted option. Cursor starts on "axum"; move to
        // "actix" and press Enter with no Space.
        let (mut store, question_id) = store_with_visible_user_question();

        handle_key(&mut store, key(KeyCode::Down)); // highlight "actix"
        let action = handle_key(&mut store, key(KeyCode::Enter));
        let AppUiCommand::RespondUserQuestion(params) = sent_command(action) else {
            panic!("expected RespondUserQuestion command");
        };
        assert_eq!(params.question_id, question_id);
        assert_eq!(params.answers.len(), 1);
        assert_eq!(
            params.answers[0].selected_labels,
            vec!["actix".to_string()],
            "bare Enter must select the highlighted option, not send an empty answer"
        );
        assert!(store.state.user_question.is_none());
    }

    #[test]
    fn enter_on_empty_free_text_row_refuses_to_submit_an_empty_answer() {
        // The other half of the fix: a stray Enter on the empty "Other" free-text
        // row must NOT submit an empty answer — the picker stays open with a hint
        // so the model never receives `answers:[{}]`.
        let (mut store, _question_id) = store_with_visible_user_question();

        // Move to the free-text "Other" row (index == options.len()).
        handle_key(&mut store, key(KeyCode::Down)); // actix
        handle_key(&mut store, key(KeyCode::Down)); // Other (free-text row)

        let action = handle_key(&mut store, key(KeyCode::Enter));
        assert!(
            matches!(action, KeyAction::Continue),
            "Enter with no answer must not send a command"
        );
        assert!(
            store.state.user_question.is_some(),
            "the picker must stay open until an answer is given"
        );
    }

    /// Store side of a prompt submitted while the stdio child is being
    /// replaced: the transport cancels the deferred `turn/start` explicitly
    /// (child death or a failed scoped-open barrier). The prompt must be
    /// re-staged — never lost, never duplicated in the transcript — and the
    /// relaunch reconcile after the replacement child's scoped open must
    /// resubmit it exactly once.
    #[test]
    fn cancelled_scoped_submit_is_restaged_and_resubmitted_exactly_once_after_relaunch() {
        let mut backend = FakeBackend::new(vec![]);
        let mut store = store_with_sessions(1);
        let session_id = store.state.sessions[0].id.clone();
        store.state.composer = "prompt typed during the daemon restart".into();
        let command = sent_command(handle_key(&mut store, key(KeyCode::Enter)));
        assert!(matches!(command, AppUiCommand::SubmitPrompt(_)));
        send_command(&mut backend, &mut store, command);
        assert_eq!(backend.sent.len(), 1);

        // The transport lost the child before the scoped session opened.
        store.apply_event(AppUiEvent::error(
            "request_cancelled",
            "turn/start request cancelled because the connection was lost before the scoped session opened: child exited",
        ));
        assert_eq!(
            store.state.pending_messages,
            vec!["prompt typed during the daemon restart".to_string()],
            "a cancelled submit must be re-staged, not dropped"
        );
        let user_rows = |store: &Store| {
            store.state.sessions[0]
                .messages
                .iter()
                .filter(|message| {
                    message.role.as_str() == "user"
                        && message.content == "prompt typed during the daemon restart"
                })
                .count()
        };
        assert_eq!(
            user_rows(&store),
            0,
            "the optimistic bubble of a cancelled submit is withdrawn until it is resent"
        );

        // Replacement child: epoch marker, scoped open, relaunch reconcile.
        let opened: octos_ui_protocol::ui_protocol::SessionOpened =
            serde_json::from_value(serde_json::json!({
                "session_id": session_id,
                "active_profile_id": "coding",
                "workspace_root": "/workspace"
            }))
            .expect("session/opened shape");
        backend
            .events
            .push_back(ClientEvent::BackendConnectionEpoch);
        backend
            .events
            .push_back(AppUiEvent::Protocol(UiNotification::SessionOpened(opened)).into());
        backend.events.push_back(ClientEvent::BackendRelaunched);
        drain_backend_events(&mut backend, &mut store).expect("drain succeeds");

        let resubmits = backend
            .sent
            .iter()
            .filter(|command| {
                matches!(
                    command,
                    AppUiCommand::SubmitPrompt(params)
                        if params.input.iter().any(|item| matches!(
                            item,
                            octos_ui_protocol::ui_protocol::InputItem::Text { text }
                                if text == "prompt typed during the daemon restart"
                        ))
                )
            })
            .count();
        assert_eq!(
            resubmits,
            2,
            "the original submit plus exactly one resubmission after the scoped reopen; sent={:?}",
            backend
                .sent
                .iter()
                .map(|command| command.method())
                .collect::<Vec<_>>()
        );
        assert!(store.state.pending_messages.is_empty());
        assert_eq!(user_rows(&store), 1, "the prompt shows exactly once");
    }

    /// End-to-end against a real stdio child whose bootstrap outlasts BOTH
    /// steady-state barriers (hello 3 s + open 10 s), the `octos serve --stdio`
    /// cold-start shape observed in the 2026-09-04 soak. Before the startup
    /// grace the client recycled the child mid-boot and the prompt submitted
    /// during the restart never reached any daemon. The prompt must land on
    /// the child exactly once and stay in the transcript exactly once.
    #[cfg(unix)]
    #[test]
    fn prompt_submitted_during_slow_child_bootstrap_reaches_the_child_exactly_once() {
        let temp = tempfile::tempdir().expect("tempdir");
        let marker = temp.path().join("sequence.log");
        let fixture = temp.path().join("stdio-slow-boot.sh");
        std::fs::write(
            &fixture,
            r#"#!/bin/sh
marker="$1"
sleep 14
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"method":"client_hello"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"type":"server_hello","capabilities":{"version":{"protocol":"octos-ui/v1alpha1","schema_version":1,"jsonrpc":"2.0"},"capabilities_schema_version":2,"supported_methods":["session/open","turn/start"],"supported_notifications":[],"supported_features":[]}}}\n' "$id"
      ;;
    *'"method":"session/open"'*)
      printf 'OPEN\n' >> "$marker"
      printf '{"jsonrpc":"2.0","id":"%s","result":{"opened":{"session_id":"local:test-0","active_profile_id":"coding","workspace_root":"/confirmed/workspace"}}}\n' "$id"
      ;;
    *'"method":"turn/start"'*)
      printf 'TURN:%s\n' "$line" >> "$marker"
      printf '{"jsonrpc":"2.0","id":"%s","result":{}}\n' "$id"
      ;;
  esac
done
"#,
        )
        .expect("write fixture");

        let mut store = store_with_sessions(1);
        let session_id = store.state.sessions[0].id.clone();
        let mut backend =
            crate::transport::ProtocolAppUiBackend::new(crate::transport::AppUiLaunch {
                endpoint: Some(crate::transport::AppUiEndpoint::stdio(format!(
                    "sh {} {}",
                    fixture.display(),
                    marker.display()
                ))),
                session_id: Some(session_id.clone()),
                profile_id: Some("coding".into()),
                cwd: Some("/tmp/workspace".into()),
                ..crate::transport::AppUiLaunch::default()
            });
        // Scope the session first (arms the barrier behind the hello), then
        // submit the prompt exactly as the composer would.
        send_command(
            &mut backend,
            &mut store,
            AppUiCommand::OpenSession(octos_ui_protocol::ui_protocol::SessionOpenParams {
                client_commands: None,
                session_id: session_id.clone(),
                topic: None,
                profile_id: Some("coding".into()),
                cwd: Some("/tmp/workspace".into()),
                sandbox: None,
                after: None,
                session_ref: None,
                work_mode: None,
            }),
        );
        store.state.composer = "prompt typed during the daemon restart".into();
        let command = sent_command(handle_key(&mut store, key(KeyCode::Enter)));
        send_command(&mut backend, &mut store, command);

        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            drain_backend_events(&mut backend, &mut store).expect("drain succeeds");
            if store.drain_staged_backstop() {
                drain_pending_autonomy_hydration(&mut backend, &mut store);
            }
            let log = std::fs::read_to_string(&marker).unwrap_or_default();
            if log.contains("TURN:") {
                // Let a duplicate (if any) land before asserting.
                std::thread::sleep(Duration::from_millis(300));
                drain_backend_events(&mut backend, &mut store).expect("drain succeeds");
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let log = std::fs::read_to_string(&marker).unwrap_or_default();
        assert_eq!(
            log.matches("TURN:").count(),
            1,
            "the prompt must reach the slow-booting child exactly once; log={log}; status={}",
            store.state.status
        );
        assert!(log.contains("prompt typed during the daemon restart"));
        let user_rows = store.state.sessions[0]
            .messages
            .iter()
            .filter(|message| {
                message.role.as_str() == "user"
                    && message.content == "prompt typed during the daemon restart"
            })
            .count();
        assert_eq!(user_rows, 1, "the transcript shows the prompt exactly once");
        assert!(store.state.pending_messages.is_empty());
    }

    #[test]
    fn drain_backend_events_applies_bursts_in_one_tick() {
        let mut backend = FakeBackend::new(vec![
            AppUiEvent::status("one").into(),
            AppUiEvent::status("two").into(),
            AppUiEvent::status("three").into(),
        ]);
        let mut store = store_with_sessions(1);

        drain_backend_events(&mut backend, &mut store).expect("drain succeeds");

        assert!(backend.events.is_empty());
        assert_eq!(store.state.status, "three");
    }

    #[test]
    fn startup_capabilities_render_onboarding_before_first_frame() {
        let mut backend = FakeBackend::new(vec![onboarding_capabilities_event()]);
        let mut store = Store {
            state: AppState::new(
                vec![],
                0,
                "starting".into(),
                Some("stdio:octos serve --stdio --solo".into()),
                false,
            ),
        };

        let applied =
            drain_initial_startup_events(&mut backend, &mut store).expect("startup drain");

        assert!(applied);
        assert!(app::wants_fullscreen_overlay(&store.state));

        let mut terminal =
            InlineTerminal::new(RecordingBackend::new(80, 24)).expect("recording terminal");
        let mut guard = TerminalGuard {
            mode: RenderMode::Inline,
            saved_inline_viewport: None,
            saved_visible_history_extent: None,
            saved_inline_screen_size: None,
            mouse_captured: false,
            live_inline_viewport: None,
        };
        let mut scrollback = ScrollbackTracker::new();
        draw(
            &mut terminal,
            &mut guard,
            &mut store,
            &mut scrollback,
            false,
        )
        .expect("draw onboarding overlay");

        let written = String::from_utf8_lossy(&terminal.backend().buf);
        assert!(
            written.contains("Welcome to Octos"),
            "onboarding should render before the first frame; wrote {written:?}"
        );
    }

    /// Routine launch (local profiles already on disk): the capabilities
    /// handshake must NOT block the first frame. The startup drain returns
    /// immediately with nothing applied, and the probe event stays queued for
    /// the main loop to apply asynchronously after the first draw. Guards the
    /// startup fast path: previously this blocked up to
    /// `INITIAL_CAPABILITIES_HANDSHAKE_TIMEOUT` (1.5 s) — 80%+ of launch time.
    #[test]
    fn startup_drain_skips_handshake_wait_when_profiles_exist() {
        let mut backend = FakeBackend::new(vec![onboarding_capabilities_event()]);
        let mut store = Store {
            state: AppState::new(
                vec![],
                0,
                "starting".into(),
                Some("stdio:octos serve --stdio --solo".into()),
                false,
            ),
        };
        store.state.onboarding.available_profiles = vec!["glm".into()];

        let started = Instant::now();
        let applied =
            drain_initial_startup_events(&mut backend, &mut store).expect("startup drain");

        assert!(
            !applied,
            "routine launch applies nothing before the first frame"
        );
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "routine launch must not wait on the handshake: {:?}",
            started.elapsed()
        );
        assert!(
            !app::wants_fullscreen_overlay(&store.state),
            "onboarding must not open before the first frame on a routine launch"
        );
        assert_eq!(
            backend.events.len(),
            1,
            "the handshake lands asynchronously in the main loop"
        );
    }

    /// First launch (no locally-spawned profiles discovered): the startup
    /// drain KEEPS the bounded handshake wait so the capability-gated
    /// onboarding wizard renders before the first frame, instead of flashing
    /// or sticking on an empty inline composer.
    #[test]
    fn startup_drain_waits_for_handshake_on_first_launch() {
        let mut backend = FakeBackend::new(vec![onboarding_capabilities_event()]);
        let mut store = Store {
            state: AppState::new(
                vec![],
                0,
                "starting".into(),
                Some("stdio:octos serve --stdio --solo".into()),
                false,
            ),
        };

        let applied =
            drain_initial_startup_events(&mut backend, &mut store).expect("startup drain");

        assert!(applied);
        assert!(
            app::wants_fullscreen_overlay(&store.state),
            "first-launch onboarding must be open before the first frame"
        );
    }

    #[test]
    fn active_turn_completed_activity_is_history_only_in_raw_draw_bytes() {
        let turn_id = TurnId::new();
        let mut store = Store {
            state: AppState::new(
                vec![SessionView {
                    id: SessionKey("local:test".into()),
                    title: "test".into(),
                    profile_id: Some("coding".into()),
                    messages: vec![Message::user("run the checks")],
                    tasks: vec![],
                    live_reply: Some(LiveReply {
                        turn_id: turn_id.clone(),
                        text: "Still working".into(),
                    }),
                }],
                0,
                "Thinking".into(),
                None,
                false,
            ),
        };
        store.state.set_run_state_in_progress();
        store.state.push_activity(
            crate::model::ActivityItem::new(ActivityKind::Tool, "shell", "running")
                .with_turn(turn_id.clone())
                .with_tool_call("call-running")
                .with_detail("cargo clippy --all-targets"),
        );
        store.state.push_activity(
            crate::model::ActivityItem::new(ActivityKind::Tool, "shell", "complete")
                .with_turn(turn_id)
                .with_tool_call("call-complete")
                .with_detail("cargo test")
                .with_success(true),
        );

        let mut terminal =
            InlineTerminal::new(RecordingBackend::new(100, 30)).expect("recording terminal");
        let mut guard = TerminalGuard {
            mode: RenderMode::Inline,
            saved_inline_viewport: None,
            saved_visible_history_extent: None,
            saved_inline_screen_size: None,
            mouse_captured: false,
            live_inline_viewport: None,
        };
        let mut scrollback = ScrollbackTracker::new();

        draw(
            &mut terminal,
            &mut guard,
            &mut store,
            &mut scrollback,
            false,
        )
        .expect("draw active inline frame");

        let written = String::from_utf8_lossy(&terminal.backend().buf);
        assert_eq!(
            written.matches("cargo test").count(),
            1,
            "completed activity should be emitted once via history insertion, not repainted in the live viewport: {written:?}"
        );
        assert!(
            written.contains("cargo clippy --all-targets"),
            "running activity should remain in the live viewport bytes: {written:?}"
        );
    }

    #[test]
    fn menu_close_frame_clears_only_viewport_and_preserves_committed_transcript() {
        // Menu chrome needs a full repaint, but already-flushed history is
        // immutable. A whole-screen clear cannot erase native scrollback, so
        // re-flushing it appends duplicate answers instead of repairing layout.
        let mut store = Store {
            state: AppState::new(
                vec![SessionView {
                    id: SessionKey("local:test".into()),
                    title: "test".into(),
                    profile_id: Some("coding".into()),
                    messages: vec![
                        Message::user("please answer"),
                        Message::assistant("reply zztranscriptmarker done"),
                    ],
                    tasks: vec![],
                    live_reply: None,
                }],
                0,
                "Idle".into(),
                None,
                false,
            ),
        };

        let mut terminal =
            InlineTerminal::new(RecordingBackend::new(100, 30)).expect("recording terminal");
        let mut guard = TerminalGuard {
            mode: RenderMode::Inline,
            saved_inline_viewport: None,
            saved_visible_history_extent: None,
            saved_inline_screen_size: None,
            mouse_captured: false,
            live_inline_viewport: None,
        };
        let mut scrollback = ScrollbackTracker::new();

        // First draw flushes the committed transcript into scrollback.
        draw(
            &mut terminal,
            &mut guard,
            &mut store,
            &mut scrollback,
            false,
        )
        .expect("first draw");
        assert!(
            String::from_utf8_lossy(&terminal.backend().buf).contains("zztranscriptmarker"),
            "first draw flushes the committed transcript to scrollback"
        );

        // A steady-state redraw does NOT re-emit already-flushed committed
        // history (it lives in scrollback, not the live viewport).
        let mark = terminal.backend().buf.len();
        draw(
            &mut terminal,
            &mut guard,
            &mut store,
            &mut scrollback,
            false,
        )
        .expect("steady redraw");
        let steady = String::from_utf8_lossy(&terminal.backend().buf[mark..]).into_owned();
        assert!(
            !steady.contains("zztranscriptmarker"),
            "a steady redraw must not re-flush committed history: {steady:?}"
        );

        // The menu-close frame repaints only the owned viewport region.
        let mark = terminal.backend().buf.len();
        let clears_before = terminal.backend().clears.len();
        draw(&mut terminal, &mut guard, &mut store, &mut scrollback, true)
            .expect("menu-close draw");
        let close = String::from_utf8_lossy(&terminal.backend().buf[mark..]).into_owned();
        assert!(
            !close.contains("zztranscriptmarker"),
            "the menu-close frame must preserve immutable committed history: {close:?}"
        );
        assert!(
            terminal.backend().clears[clears_before..].contains(&ClearType::AfterCursor),
            "the menu-close frame must clear its owned viewport for a full repaint"
        );
        assert!(!terminal.backend().clears[clears_before..].contains(&ClearType::All));
    }

    #[test]
    fn menu_open_close_with_long_native_history_never_reemits_old_turns() {
        let mut store = store_with_sessions(1);
        store.state.capabilities = Some(crate::menu::CapabilitySet::from_methods([
            crate::model::APPUI_METHOD_SESSION_COMPACT,
        ]));
        store.state.sessions[0].messages = (0..40)
            .flat_map(|i| {
                [
                    Message::user(format!("NATIVEUSER{i:02}")),
                    Message::assistant(format!("NATIVEANSWER{i:02}")),
                ]
            })
            .collect();
        let mut terminal = InlineTerminal::new(RecordingBackend::new(100, 30)).unwrap();
        let mut guard = TerminalGuard {
            mode: RenderMode::Inline,
            saved_inline_viewport: None,
            saved_visible_history_extent: None,
            saved_inline_screen_size: None,
            mouse_captured: false,
            live_inline_viewport: None,
        };
        let mut scrollback = ScrollbackTracker::new();
        draw(
            &mut terminal,
            &mut guard,
            &mut store,
            &mut scrollback,
            false,
        )
        .unwrap();
        let initial_height = terminal.viewport_area.height;
        let mut gap = None;
        for _ in 0..3 {
            store.open_menu(crate::menu::MenuId::from(
                crate::menu::registry::MENU_CONTEXT,
            ));
            draw(&mut terminal, &mut guard, &mut store, &mut scrollback, true).unwrap();
            assert!(
                terminal.viewport_area.height > initial_height,
                "menu reserves visible rows"
            );
            assert!(
                terminal.visible_history_rows() > 0,
                "menu must retain tracked history"
            );
            store.open_menu(crate::menu::MenuId::from(
                crate::menu::registry::MENU_COMPACT_CONFIRM,
            ));
            draw(
                &mut terminal,
                &mut guard,
                &mut store,
                &mut scrollback,
                false,
            )
            .unwrap();
            assert!(store.state.menu_stack.is_active());
            store.close_menu();
            draw(
                &mut terminal,
                &mut guard,
                &mut store,
                &mut scrollback,
                false,
            )
            .unwrap();
            store.close_menu();
            draw(&mut terminal, &mut guard, &mut store, &mut scrollback, true).unwrap();
            assert_eq!(terminal.viewport_area.height, initial_height);
            let current_gap = terminal
                .viewport_area
                .top()
                .saturating_sub(terminal.visible_history_bottom());
            if let Some(previous_gap) = gap {
                assert_eq!(
                    current_gap, previous_gap,
                    "menu cycles must not accumulate blank gaps"
                );
            }
            gap = Some(current_gap);
        }
        store.state.sessions[0]
            .messages
            .push(Message::assistant("NATIVENEWANSWER"));
        draw(
            &mut terminal,
            &mut guard,
            &mut store,
            &mut scrollback,
            false,
        )
        .unwrap();
        assert!(
            terminal
                .viewport_area
                .top()
                .saturating_sub(terminal.visible_history_bottom())
                < gap.unwrap_or(0),
            "new output must fill the bounded vacated menu gap"
        );
        let written = String::from_utf8_lossy(&terminal.backend().buf);
        assert_eq!(written.matches("NATIVENEWANSWER").count(), 1);
        for i in 0..40 {
            assert_eq!(
                written.matches(&format!("NATIVEUSER{i:02}")).count(),
                1,
                "user {i} repeated"
            );
            assert_eq!(
                written.matches(&format!("NATIVEANSWER{i:02}")).count(),
                1,
                "answer {i} repeated"
            );
        }
    }

    #[test]
    fn menu_close_frame_does_not_duplicate_orchestrating_chip_during_live_turn() {
        // Guard for the "two Orchestrating chips on menu-close" report. The
        // hypothesis was that `mark_flushed_stale()` on the menu-close edge wipes
        // the live-turn watermark and makes `finalized_live_turn_lines_between`
        // RE-EMIT the "Orchestrating…" chip into scrollback (a frozen second
        // copy). This test pins that this does NOT happen: the scrollback flush
        // never emits the chip, because
        //   1. `next_live_turn_finalization` only flushes NON-running activity
        //      (app.rs: `!is_running_activity(item)`), so a running spawn tool
        //      call is never in the flushed set, and
        //   2. `push_finalized_activity_items_section` forces `is_active_group =
        //      false` + empty `subagent_titles`, so `agent_task_group_title`
        //      resolves to "completed"/"finished with errors", never
        //      "Orchestrating" (app.rs `push_agent_task_group`).
        // The live viewport renders exactly one chip; the menu-close frame's
        // emitted bytes therefore contain "Orchestrating" exactly once.
        //
        // NOTE: the ACTUAL reported duplicate (two chips one spinner-frame apart,
        // the upper one missing its child row) is a TERMINAL-RETAINED / stranded
        // row, not a re-emitted one — different spinner frames prove the frozen
        // copy was painted on an earlier frame and kept by the emulator, not
        // written twice this frame. The `RecordingBackend` here records only the
        // bytes we EMIT (it models neither a screen grid nor real scrollback —
        // see insert_history.rs "no vt100 dep"), so it cannot reproduce a
        // stranded-row artifact; this test only rules the scrollback-flush path
        // in/out as the cause.
        let turn_id = TurnId::new();
        let mut store = Store {
            state: AppState::new(
                vec![SessionView {
                    id: SessionKey("local:test".into()),
                    title: "test".into(),
                    profile_id: Some("coding".into()),
                    messages: vec![Message::user("run a review")],
                    tasks: vec![],
                    live_reply: Some(LiveReply {
                        turn_id: turn_id.clone(),
                        text: String::new(),
                    }),
                }],
                0,
                "Thinking".into(),
                None,
                false,
            ),
        };
        store.state.set_run_state_in_progress();
        // A running spawn tool call under the active turn → the live render emits
        // an "Orchestrating… (1 action(s) · 1 active · turn …)" chip with a
        // running Spawn child.
        store.state.push_activity(
            crate::model::ActivityItem::new(ActivityKind::Tool, "spawn", "running")
                .with_turn(turn_id.clone())
                .with_tool_call("call-spawn-running")
                .with_detail("Do a SECURITY + CORRECTNESS review of the module"),
        );

        let mut terminal =
            InlineTerminal::new(RecordingBackend::new(100, 30)).expect("recording terminal");
        let mut guard = TerminalGuard {
            mode: RenderMode::Inline,
            saved_inline_viewport: None,
            saved_visible_history_extent: None,
            saved_inline_screen_size: None,
            mouse_captured: false,
            live_inline_viewport: None,
        };
        let mut scrollback = ScrollbackTracker::new();

        // Steady draw: establishes the live-turn watermark and paints the single
        // live "Orchestrating…" chip in the viewport.
        draw(
            &mut terminal,
            &mut guard,
            &mut store,
            &mut scrollback,
            false,
        )
        .expect("steady draw");

        // The menu-close frame clears/repaints the owned viewport, preserving
        // flushed turn coverage. Inspect ONLY the bytes this frame wrote.
        let mark = terminal.backend().buf.len();
        draw(&mut terminal, &mut guard, &mut store, &mut scrollback, true)
            .expect("menu-close draw");
        let close = String::from_utf8_lossy(&terminal.backend().buf[mark..]).into_owned();

        assert_eq!(
            close.matches("Orchestrating").count(),
            1,
            "the menu-close frame must render the Orchestrating chip exactly once \
             (a second copy is the frozen/duplicated chip): {close:?}"
        );

        // Directly assert the flush-level invariant the hypothesis was about:
        // after `mark_flushed_stale`, the reflushed scrollback lines must NOT
        // contain the "Orchestrating…" chip (it belongs to the live viewport
        // only). This is independent of the byte-emit quirks above.
        let palette = crate::theme::Palette::for_theme(store.state.theme);
        let mut probe = crate::viewport::ScrollbackTracker::new();
        let _ = probe.sync(&store.state, palette, 100);
        probe.mark_flushed_stale();
        let reflushed = probe.sync(&store.state, palette, 100);
        let flushed_text = reflushed
            .lines_to_insert
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect::<Vec<_>>()
            .join("");
        assert_eq!(
            flushed_text.matches("Orchestrating").count(),
            0,
            "the menu-close scrollback flush must not re-emit the Orchestrating \
             chip (running activity is never finalized into scrollback): \
             {flushed_text:?}"
        );
    }

    #[test]
    fn overlay_transition_restores_inline_viewport_for_resize_clear() {
        let mut terminal =
            InlineTerminal::new(RecordingBackend::new(80, 24)).expect("recording terminal");
        terminal.set_viewport_area(Rect::new(0, 20, 80, 4));
        terminal.set_visible_history_extent(3, 20);
        terminal.last_known_screen_size = Size::new(80, 24);
        let mut guard = TerminalGuard {
            mode: RenderMode::Inline,
            saved_inline_viewport: None,
            saved_visible_history_extent: None,
            saved_inline_screen_size: None,
            mouse_captured: false,
            live_inline_viewport: None,
        };

        guard
            .enter_alt_screen(&mut terminal)
            .expect("enter alt screen");
        assert_eq!(guard.mode, RenderMode::AltScreen);
        assert_eq!(terminal.viewport_area, Rect::new(0, 0, 80, 24));
        assert_eq!(terminal.backend().clears, vec![ClearType::All]);

        terminal.backend_mut().size = Size::new(60, 20);
        guard
            .leave_alt_screen(&mut terminal)
            .expect("leave alt screen");
        assert_eq!(guard.mode, RenderMode::Inline);
        assert_eq!(terminal.viewport_area, Rect::new(0, 20, 80, 4));
        assert_eq!(terminal.visible_history_rows(), 3);
        assert_eq!(terminal.visible_history_bottom(), 20);

        terminal
            .resize_viewport_to(4)
            .expect("resize restored inline viewport");
        assert_eq!(terminal.viewport_area, Rect::new(0, 16, 60, 4));
        // The screen was resized (80x24 -> 60x20) while the overlay was up,
        // so the restore takes the width-change full-reset path: whole-screen
        // clear from the origin and a dropped visible-history extent (the
        // emulator rewrapped the inline screen behind the alt screen).
        assert_eq!(terminal.backend().cursor, Position { x: 0, y: 0 });
        assert_eq!(
            terminal.backend().clears,
            vec![ClearType::All, ClearType::All]
        );
        assert_eq!(terminal.visible_history_rows(), 0);
        assert_eq!(terminal.visible_history_bottom(), 0);

        let written = String::from_utf8_lossy(&terminal.backend().buf);
        assert!(written.contains("\u{1b}[?1049h"));
        assert!(written.contains("\u{1b}[?1049l"));
    }

    #[test]
    fn onboarding_alt_screen_exit_clears_the_saved_inline_viewport() {
        // First-launch Model A paints a short inline frame while launch/resolve
        // is in flight, then opens onboarding on the alternate screen. Exiting
        // directly from that overlay must erase the hidden composer after the
        // normal screen is restored, or the shell prompt lands inside it.
        let guard = TerminalGuard {
            mode: RenderMode::AltScreen,
            saved_inline_viewport: Some(Rect::new(0, 19, 80, 5)),
            saved_visible_history_extent: Some((0, 19)),
            saved_inline_screen_size: Some(Size::new(80, 24)),
            mouse_captured: false,
            live_inline_viewport: None,
        };
        let mut written = Vec::new();

        guard.restore_render_surface_on_exit(&mut written);

        let written = String::from_utf8(written).expect("ANSI output");
        let leave_alt = written
            .find("\u{1b}[?1049l")
            .expect("exit leaves the onboarding alternate screen");
        let move_to_saved_top = written
            .find("\u{1b}[20;1H")
            .expect("cursor moves to the saved inline viewport top");
        let clear_down = written
            .find("\u{1b}[J")
            .expect("saved inline viewport is cleared");
        assert!(
            leave_alt < move_to_saved_top && move_to_saved_top < clear_down,
            "normal screen must be restored before its stale inline viewport is cleared: {written:?}"
        );
    }

    #[test]
    fn inline_exit_still_clears_the_live_inline_viewport() {
        // Keep the original #547 behavior pinned while sharing the teardown
        // helper with the alternate-screen exit path.
        let guard = TerminalGuard {
            mode: RenderMode::Inline,
            saved_inline_viewport: None,
            saved_visible_history_extent: None,
            saved_inline_screen_size: None,
            mouse_captured: false,
            live_inline_viewport: Some(Rect::new(0, 20, 80, 4)),
        };
        let mut written = Vec::new();

        guard.restore_render_surface_on_exit(&mut written);

        let written = String::from_utf8(written).expect("ANSI output");
        assert!(!written.contains("\u{1b}[?1049l"));
        assert!(written.contains("\u{1b}[21;1H"));
        assert!(written.contains("\u{1b}[J"));
    }

    #[test]
    fn onboarding_alt_screen_exit_preserves_normal_screen_without_an_inline_frame() {
        // When onboarding is the very first frame, the saved viewport is empty:
        // there is no hidden TUI surface to erase, and clearing from its cursor
        // anchor could instead delete first-install output owned by the shell.
        let guard = TerminalGuard {
            mode: RenderMode::AltScreen,
            saved_inline_viewport: Some(Rect::new(0, 6, 0, 0)),
            saved_visible_history_extent: Some((0, 0)),
            saved_inline_screen_size: Some(Size::new(80, 24)),
            mouse_captured: false,
            live_inline_viewport: None,
        };
        let mut written = Vec::new();

        guard.restore_render_surface_on_exit(&mut written);

        let written = String::from_utf8(written).expect("ANSI output");
        assert!(written.contains("\u{1b}[?1049l"));
        assert!(
            !written.contains("\u{1b}[J"),
            "an empty saved viewport owns no normal-screen rows: {written:?}"
        );
    }

    #[test]
    fn overlay_resize_consumed_by_alt_screen_still_full_resets_inline() {
        // codex finding on the resize-ghost fix: a resize handled WHILE the
        // overlay was up updates `last_known_screen_size` on the alt screen
        // (the `draw()` overlay path), so the inline restore no longer sees a
        // size delta — yet the emulator rewrapped the hidden NORMAL screen.
        // `leave_alt_screen` must restore the screen size the INLINE layout
        // was last laid out for, so the next inline draw still takes the
        // width-change full-reset path.
        let mut terminal =
            InlineTerminal::new(RecordingBackend::new(80, 24)).expect("recording terminal");
        terminal.set_viewport_area(Rect::new(0, 20, 80, 4));
        terminal.set_visible_history_extent(3, 20);
        terminal.last_known_screen_size = Size::new(80, 24);
        let mut guard = TerminalGuard {
            mode: RenderMode::Inline,
            saved_inline_viewport: None,
            saved_visible_history_extent: None,
            saved_inline_screen_size: None,
            mouse_captured: false,
            live_inline_viewport: None,
        };

        guard
            .enter_alt_screen(&mut terminal)
            .expect("enter alt screen");
        // Simulate the overlay draw's resize handling (event_loop::draw):
        // the screen narrows while the overlay is up and the overlay path
        // consumes the delta by updating last_known_screen_size itself.
        terminal.backend_mut().size = Size::new(60, 24);
        terminal.set_viewport_area(Rect::new(0, 0, 60, 24));
        terminal
            .clear_visible_screen()
            .expect("overlay resize clear");
        terminal.invalidate_viewport();
        terminal.last_known_screen_size = Size::new(60, 24);

        guard
            .leave_alt_screen(&mut terminal)
            .expect("leave alt screen");
        terminal
            .resize_viewport_to(4)
            .expect("resize restored inline viewport");

        // Width changed 80 -> 60 relative to the inline layout: full reset.
        assert_eq!(terminal.viewport_area, Rect::new(0, 20, 60, 4));
        assert_eq!(
            terminal.backend().clears.last(),
            Some(&ClearType::All),
            "inline restore after an overlay-consumed resize must full-clear; clears: {:?}",
            terminal.backend().clears
        );
        assert_eq!(terminal.backend().cursor, Position { x: 0, y: 0 });
        assert_eq!(terminal.visible_history_rows(), 0);
        assert_eq!(terminal.visible_history_bottom(), 0);
    }

    #[test]
    fn diff_overlay_resize_updates_the_scroll_geometry_height() {
        let mut store = store_with_expanded_diff_overlay();
        let mut terminal =
            InlineTerminal::new(RecordingBackend::new(100, 30)).expect("recording terminal");
        let mut guard = TerminalGuard {
            mode: RenderMode::Inline,
            saved_inline_viewport: None,
            saved_visible_history_extent: None,
            saved_inline_screen_size: None,
            mouse_captured: false,
            live_inline_viewport: None,
        };
        let mut scrollback = ScrollbackTracker::new();

        draw(
            &mut terminal,
            &mut guard,
            &mut store,
            &mut scrollback,
            false,
        )
        .expect("initial overlay draw");
        let tall_max = app::diff_preview_overlay_max_scroll(
            &store.state,
            Palette::for_theme(store.state.theme),
        );
        assert_eq!(store.state.last_terminal_height, 30);

        terminal.backend_mut().size = Size::new(100, 18);
        draw(
            &mut terminal,
            &mut guard,
            &mut store,
            &mut scrollback,
            false,
        )
        .expect("resized overlay draw");
        let short_max = app::diff_preview_overlay_max_scroll(
            &store.state,
            Palette::for_theme(store.state.theme),
        );

        assert_eq!(
            store.state.last_terminal_height, 18,
            "the overlay draw must cache the same live height it renders"
        );
        assert!(
            short_max > tall_max,
            "shrinking the overlay must increase its scroll ceiling"
        );
    }

    #[test]
    fn composer_accepts_reserved_text_keys() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('q'))),
            KeyAction::Continue
        ));
        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('j'))),
            KeyAction::Continue
        ));
        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('k'))),
            KeyAction::Continue
        ));

        assert_eq!(store.state.composer, "qjk");
    }

    #[test]
    fn composer_supports_readline_control_shortcuts() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.set_composer_text("alpha beta gamma");

        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('w'), KeyModifiers::CONTROL)
            ),
            KeyAction::Continue
        ));
        assert_eq!(store.state.composer, "alpha beta ");

        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('a'), KeyModifiers::CONTROL)
            ),
            KeyAction::Continue
        ));
        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('f'), KeyModifiers::CONTROL)
            ),
            KeyAction::Continue
        ));
        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('X'))),
            KeyAction::Continue
        ));
        assert_eq!(store.state.composer, "aXlpha beta ");

        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('e'), KeyModifiers::CONTROL)
            ),
            KeyAction::Continue
        ));
        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('k'), KeyModifiers::CONTROL)
            ),
            KeyAction::Continue
        ));
        assert_eq!(store.state.composer, "aXlpha beta ");
    }

    #[test]
    fn composer_supports_alt_word_shortcuts() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.set_composer_text("alpha beta gamma");

        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('b'), KeyModifiers::ALT)
            ),
            KeyAction::Continue
        ));
        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('d'), KeyModifiers::ALT)
            ),
            KeyAction::Continue
        ));

        assert_eq!(store.state.composer, "alpha beta ");
    }

    #[test]
    fn onboarding_menu_prefilled_composer_accepts_text_and_enter() {
        let mut store = Store {
            state: AppState::new(
                vec![],
                0,
                "ready".into(),
                Some("stdio:octos serve --stdio".into()),
                false,
            ),
        };
        store.state.set_capabilities(UiProtocolCapabilities::new(
            &[crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE],
            &[],
        ));
        store.open_menu(crate::menu::MenuId::from(
            crate::menu::registry::MENU_ONBOARD,
        ));
        store.state.composer = "/onboard name ".into();
        store.state.focus = FocusPane::Composer;

        for ch in ['A', 'd', 'a'] {
            assert!(matches!(
                handle_key(&mut store, key(KeyCode::Char(ch))),
                KeyAction::Continue
            ));
        }
        assert_eq!(store.state.composer, "/onboard name Ada");
        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Enter)),
            KeyAction::Continue
        ));

        assert_eq!(store.state.onboarding.name, "Ada");
        assert!(store.state.menu_stack.is_active());
        assert!(store.state.composer.is_empty());
    }

    #[test]
    fn terminal_paste_while_approval_modal_visible_is_dropped_with_status() {
        // Fix #2 (c): while the approval modal owns the keyboard, a paste used
        // to land invisibly in the force-focused composer. It must be dropped
        // with a visible status — and must never dispatch approval shortcuts
        // ('y'/'n') either.
        let (mut store, _) = store_with_visible_approval();

        assert!(matches!(
            handle_terminal_event(&mut store, Event::Paste("y\n/safe".into())),
            KeyAction::Continue
        ));

        assert!(
            store.state.composer.is_empty(),
            "paste must not mutate the composer hidden under the modal: {:?}",
            store.state.composer
        );
        assert!(
            store
                .state
                .approval
                .as_ref()
                .is_some_and(|modal| modal.visible),
            "the pasted 'y' must not answer the approval"
        );
        assert!(
            store.state.status.contains("dialog"),
            "dropping a paste needs a visible status, got: {:?}",
            store.state.status
        );
    }

    #[test]
    fn terminal_paste_lands_in_question_free_text_when_editing() {
        // Fix #2 (a): with the AskUserQuestion free-text "Other" box active,
        // a paste belongs there (mirroring the plain-char capture path), not
        // in the composer hidden underneath.
        let (mut store, _) = store_with_visible_user_question();
        handle_key(&mut store, key(KeyCode::Char('m')));
        assert!(store.user_question_editing_free_text());

        handle_terminal_event(&mut store, Event::Paste("y paste\ntail".into()));

        let entry = &store
            .state
            .user_question
            .as_ref()
            .expect("picker")
            .questions[0];
        assert_eq!(
            entry.free_text, "my paste tail",
            "paste appends to the free-text box (newlines flattened)"
        );
        assert!(
            store.state.composer.is_empty(),
            "composer must not receive the paste"
        );
    }

    #[test]
    fn terminal_paste_while_question_modal_visible_without_free_text_is_dropped() {
        let (mut store, _) = store_with_visible_user_question();
        assert!(!store.user_question_editing_free_text());

        handle_terminal_event(&mut store, Event::Paste("stray".into()));

        assert!(store.state.composer.is_empty());
        let entry = &store
            .state
            .user_question
            .as_ref()
            .expect("picker")
            .questions[0];
        assert!(entry.free_text.is_empty());
        assert!(store.state.status.contains("dialog"));
    }

    #[test]
    fn terminal_paste_appends_to_open_searchable_menu_filter() {
        // Fix #2 (b): with a searchable menu open, a paste extends the menu's
        // search query (the same target the plain-char path feeds), not the
        // composer hidden behind the menu.
        let mut store = store_with_sessions(1);
        store.open_menu(crate::menu::MenuId::from(crate::menu::registry::MENU_THEME));

        handle_terminal_event(&mut store, Event::Paste("sol".into()));

        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .expect("menu open")
                .search_query,
            "sol"
        );
        assert!(store.state.composer.is_empty());
    }

    #[test]
    fn terminal_paste_starting_with_slash_does_not_open_slash_menu() {
        // A paste is literal text: pasting "/permissions" inserts it verbatim and
        // must NOT open the slash-command menu (only a TYPED leading '/' does).
        let mut store = store_with_sessions(1);

        assert!(matches!(
            handle_terminal_event(&mut store, Event::Paste("/permissions".into())),
            KeyAction::Continue
        ));

        assert_eq!(store.state.composer, "/permissions");
        assert!(!store.state.menu_stack.is_active());
    }

    #[test]
    fn terminal_paste_multiline_path_is_literal_not_slash_command() {
        // Regression: pasting a file path / multi-line snippet beginning with '/'
        // (e.g. shell output) must be inserted verbatim and must NOT open or run a
        // slash command.
        let mut store = store_with_sessions(1);
        let pasted = "/Users/cloud/enable_screenshare.sh\nPassword: secret";

        assert!(matches!(
            handle_terminal_event(&mut store, Event::Paste(pasted.into())),
            KeyAction::Continue
        ));

        assert_eq!(store.state.composer, pasted);
        assert!(!store.state.menu_stack.is_active());
    }

    #[test]
    fn terminal_paste_sanitizes_styled_web_text_to_plain() {
        // Web copies carry ANSI escapes, zero-width/format chars, CR, tabs. The
        // composer is plain-text: a paste must be reduced to renderable plain text
        // so the byte-cursor stays aligned with the render (no residue on delete).
        let mut store = store_with_sessions(1);
        let styled = "AAA\u{1b}[31mRED\u{1b}[0m\u{200b}XYZ\r\n\tEND";
        handle_terminal_event(&mut store, Event::Paste(styled.into()));
        assert_eq!(store.state.composer, "AAAREDXYZ\n END");
    }

    #[test]
    fn terminal_paste_strips_html_invisible_format_chars_keeping_cjk() {
        // Real-world repro: copying CJK from a styled web page interleaves the
        // visible text with invisible format codepoints (LRM, ZWSP, soft hyphen,
        // variation selector, bidi embedding, word-joiner, BOM, isolate-pop). The
        // old 5-char strip-set missed most of these, so they stayed in the buffer
        // and desynced the byte-cursor from the width render — the text rendered
        // mostly blank with only the tail surviving. All must reduce to plain CJK.
        let mut store = store_with_sessions(1);
        let styled =
            "\u{200e}五\u{200b}大\u{00ad}拉\u{fe0f}格\u{202a}朗\u{2060}日\u{feff}点\u{2069}";
        handle_terminal_event(&mut store, Event::Paste(styled.into()));
        assert_eq!(store.state.composer, "五大拉格朗日点");
    }

    #[test]
    fn terminal_paste_maps_unicode_line_and_paragraph_separators_to_newline() {
        // U+2028 / U+2029 are not ASCII control chars; left raw they render oddly
        // in the plain-text composer. They mean "line break" — map them to '\n'.
        let mut store = store_with_sessions(1);
        handle_terminal_event(&mut store, Event::Paste("a\u{2028}b\u{2029}c".into()));
        assert_eq!(store.state.composer, "a\nb\nc");
    }

    #[test]
    fn terminal_paste_strips_8bit_c1_csi_and_osc_sequences() {
        // Some sources emit the 8-bit C1 forms of CSI (U+009B) / OSC (U+009D)
        // instead of ESC[ / ESC]. The whole sequence must drop, not just the
        // introducer (else the params/text like "31m…" leak into the composer).
        let mut store = store_with_sessions(1);
        handle_terminal_event(
            &mut store,
            Event::Paste("\u{9b}31mred\u{9d}0;t\u{7}END".into()),
        );
        assert_eq!(store.state.composer, "redEND");
    }

    #[test]
    fn ctrl_u_while_approval_modal_visible_keeps_staged_messages_and_draft() {
        // Fix #3: the global Ctrl+U ran before overlay dispatch, so it cleared
        // staged messages / the composer draft invisibly while a modal owned
        // the keyboard (the approval modal force-focuses the composer).
        let (mut store, _) = store_with_visible_approval();
        store.state.pending_messages.push("staged".into());
        store.state.set_composer_text("draft");

        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('u'), KeyModifiers::CONTROL),
        );

        assert!(matches!(action, KeyAction::Continue));
        assert_eq!(store.state.pending_messages, vec!["staged".to_string()]);
        assert_eq!(store.state.composer, "draft");
    }

    #[test]
    fn composer_modified_keys_do_not_edit_hidden_composer_while_modal_visible() {
        // Fix #3: Ctrl+W (delete word) and friends must not mutate the hidden
        // composer while the approval modal owns the keyboard.
        let (mut store, _) = store_with_visible_approval();
        store.state.set_composer_text("two words");
        store.state.focus = FocusPane::Composer;

        handle_key(
            &mut store,
            modified_key(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );

        assert_eq!(store.state.composer, "two words");
    }

    #[test]
    fn ctrl_u_without_modal_still_clears_staged_messages() {
        let mut store = store_with_sessions(1);
        store.state.pending_messages.push("staged".into());

        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('u'), KeyModifiers::CONTROL),
        );

        assert!(matches!(action, KeyAction::Continue));
        assert!(store.state.pending_messages.is_empty());
    }

    #[test]
    fn menu_digit_shortcut_dispatches_matching_item() {
        // Fix #4: menus render "1".."9" numeric shortcuts but had no dispatch
        // arm. The digit must select + accept the advertised item exactly like
        // Enter ('5' -> the theme menu's 5th item, "solarized").
        let mut store = store_with_sessions(1);
        store.open_menu(crate::menu::MenuId::from(crate::menu::registry::MENU_THEME));

        let action = handle_key(&mut store, key(KeyCode::Char('5')));

        assert!(matches!(action, KeyAction::Continue));
        assert_eq!(store.state.theme, crate::cli::ThemeName::Solarized);
    }

    #[test]
    fn menu_digit_without_matching_shortcut_still_types_into_search() {
        // The theme menu advertises only "1".."5"; '9' matches no item, so it
        // must keep the existing searchable-menu capture behavior.
        let mut store = store_with_sessions(1);
        store.open_menu(crate::menu::MenuId::from(crate::menu::registry::MENU_THEME));

        let action = handle_key(&mut store, key(KeyCode::Char('9')));

        assert!(matches!(action, KeyAction::Continue));
        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .expect("menu open")
                .search_query,
            "9"
        );
        assert_eq!(store.state.theme, crate::cli::ThemeName::default());
    }

    #[test]
    fn slash_popup_digit_stays_in_composer_draft() {
        // In the slash popup the composer is a command line where digits are
        // legitimate filter/argument text; the help menu's advertised numeric
        // shortcuts must NOT hijack them.
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        handle_key(&mut store, key(KeyCode::Char('/')));
        assert!(store.state.menu_stack.is_active());

        handle_key(&mut store, key(KeyCode::Char('1')));

        assert_eq!(store.state.composer, "/1");
    }

    #[test]
    fn typing_slash_then_a_letter_filters_help_menu_without_dead_keystroke() {
        // Regression: opening the slash popup with `/` and typing the FIRST
        // letter must filter the menu immediately (single keystroke), matching
        // codex's inline slash behaviour. Previously the first letter after `/`
        // landed in the composer-edit branch without syncing the search query,
        // so the menu only began filtering on the SECOND keystroke.
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('/'))),
            KeyAction::Continue
        ));
        assert!(store.state.menu_stack.is_active(), "slash popup opened");

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('t'))),
            KeyAction::Continue
        ));
        assert_eq!(store.state.composer, "/t");
        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .expect("slash menu")
                .search_query,
            "t",
            "first letter after / must filter the menu immediately"
        );
    }

    #[test]
    fn backspace_on_bare_slash_deletes_it_and_closes_popup() {
        // Regression (codex review of the single-keystroke slash fix): with only
        // `/` in the composer and the popup open, Backspace must still delete the
        // accidental slash — and close the popup — rather than no-op. The fix
        // moved the bare `/` out of the composer-edit branch, so the slash
        // Backspace handler has to cover it.
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;

        handle_key(&mut store, key(KeyCode::Char('/')));
        handle_key(&mut store, key(KeyCode::Char('t')));
        assert_eq!(store.state.composer, "/t");
        assert!(store.state.menu_stack.is_active());

        // `/t` -> `/`: popup stays open over the bare slash.
        handle_key(&mut store, key(KeyCode::Backspace));
        assert_eq!(store.state.composer, "/");
        assert!(
            store.state.menu_stack.is_active(),
            "popup stays open on `/`"
        );

        // `/` -> empty: the slash draft is gone, so the popup closes.
        handle_key(&mut store, key(KeyCode::Backspace));
        assert_eq!(store.state.composer, "");
        assert!(
            !store.state.menu_stack.is_active(),
            "deleting the bare / closes the slash popup"
        );
    }

    #[test]
    fn unbracketed_paste_burst_keeps_enter_as_newline() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let mut input_state = TerminalInputState::default();
        let now = Instant::now();

        for ch in ['a', 'l', 'p', 'h', 'a'] {
            assert!(matches!(
                handle_terminal_event_with_input_state(
                    &mut store,
                    Event::Key(key(KeyCode::Char(ch))),
                    &mut input_state,
                    true,
                    now,
                ),
                KeyAction::Continue
            ));
        }
        assert!(matches!(
            handle_terminal_event_with_input_state(
                &mut store,
                Event::Key(key(KeyCode::Enter)),
                &mut input_state,
                true,
                now,
            ),
            KeyAction::Continue
        ));
        for ch in ['b', 'e', 't', 'a'] {
            assert!(matches!(
                handle_terminal_event_with_input_state(
                    &mut store,
                    Event::Key(key(KeyCode::Char(ch))),
                    &mut input_state,
                    false,
                    now,
                ),
                KeyAction::Continue
            ));
        }

        assert_eq!(store.state.composer, "alpha\nbeta");
    }

    #[test]
    fn normal_enter_still_sends_when_not_in_paste_burst() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.composer = "send this".into();
        let mut input_state = TerminalInputState::default();

        assert!(matches!(
            handle_terminal_event_with_input_state(
                &mut store,
                Event::Key(key(KeyCode::Enter)),
                &mut input_state,
                false,
                Instant::now(),
            ),
            KeyAction::Send(_)
        ));
    }

    /// Regression: on Windows, a manual Enter press often arrives with
    /// `next_event_waiting=true` (a key-release event is queued right after
    /// the press). The unbracketed-paste newline heuristic used to fire on
    /// that signal even while a menu (e.g. the onboarding wizard) was open,
    /// inserting a newline into the composer behind the overlay instead of
    /// letting the menu's Enter handler select the highlighted item. The
    /// heuristic must be skipped whenever any menu owns the keyboard.
    #[test]
    fn enter_during_paste_burst_reaches_menu_when_menu_active() {
        let mut store = Store {
            state: AppState::new(
                vec![],
                0,
                "ready".into(),
                Some("stdio:octos serve --stdio".into()),
                false,
            ),
        };
        store.state.set_capabilities(UiProtocolCapabilities::new(
            &[crate::model::APPUI_METHOD_PROFILE_LOCAL_CREATE],
            &[],
        ));
        store.open_menu(crate::menu::MenuId::from(
            crate::menu::registry::MENU_ONBOARD,
        ));
        // Menus are overlays: they do not move focus off the composer, and
        // the composer may carry prior draft text — exactly the state that
        // made the heuristic misfire on Windows.
        store.state.focus = FocusPane::Composer;
        store.state.composer = "draft".into();

        let mut input_state = TerminalInputState::default();
        let now = Instant::now();

        // next_event_waiting=true is the Windows manual-Enter signature: a
        // key-release event sits in the queue right after the press.
        let action = handle_terminal_event_with_input_state(
            &mut store,
            Event::Key(key(KeyCode::Enter)),
            &mut input_state,
            true, // next_event_waiting
            now,
        );

        // The heuristic must NOT have inserted a newline into the composer.
        assert!(
            !store.state.composer.contains('\n'),
            "Enter must not insert a composer newline while a menu is active; got {:?}",
            store.state.composer
        );
        // The key must have reached the menu layer (not been swallowed by the
        // paste heuristic). Accepting an onboarding item returns Continue
        // (it advances the wizard / closes the menu) rather than Send.
        assert!(
            matches!(action, KeyAction::Continue),
            "Enter should be handled by the menu and return Continue"
        );
    }

    /// OUTER_LOOP_REVIEW #10.2 contract: a paste burst whose END sequence is
    /// lost (suspend, terminal reset) must NOT keep Enter swallowed as a paste
    /// newline forever. Past the hard timeout window from the FIRST pasted
    /// byte, Enter recovers its submit semantics even though paste bytes were
    /// arriving continuously.
    #[test]
    fn paste_timeout_restores_enter_submit_semantics() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let mut input_state = TerminalInputState::default();
        let start = Instant::now();

        // Simulate an unbracketed paste stream: text keys + an Enter that the
        // heuristic correctly turns into a newline while the burst is young.
        for ch in ['h', 'e', 'l', 'l', 'o'] {
            handle_terminal_event_with_input_state(
                &mut store,
                Event::Key(key(KeyCode::Char(ch))),
                &mut input_state,
                true,
                start,
            );
        }
        handle_terminal_event_with_input_state(
            &mut store,
            Event::Key(key(KeyCode::Enter)),
            &mut input_state,
            true,
            start,
        );
        assert_eq!(store.state.composer, "hello\n");

        // The END sequence never arrives; the "stream" keeps delivering bytes
        // past the max window (e.g. user keeps typing after a lost-END paste,
        // each keystroke extending the 80ms deadline). At start+250ms — past
        // UNBRACKETED_PASTE_MAX_WINDOW — Enter must submit, not newline.
        let later = start + UNBRACKETED_PASTE_MAX_WINDOW + Duration::from_millis(50);
        handle_terminal_event_with_input_state(
            &mut store,
            Event::Key(key(KeyCode::Char('x'))),
            &mut input_state,
            true,
            later,
        );
        assert_eq!(store.state.composer, "hello\nx");
        assert!(
            matches!(
                handle_terminal_event_with_input_state(
                    &mut store,
                    Event::Key(key(KeyCode::Enter)),
                    &mut input_state,
                    true,
                    later,
                ),
                KeyAction::Send(_)
            ),
            "Enter must submit once the paste burst exceeded the max window"
        );
    }

    /// OUTER_LOOP_REVIEW #10.2 contract: a focus change or resize (the seams
    /// where a suspend/reset drops the bracketed-paste END) resets the paste
    /// heuristic, so the Enter right after the seam recovers its submit
    /// semantics instead of being swallowed as a paste newline.
    #[test]
    fn focus_and_resize_reset_stuck_paste_state() {
        for seam in [Event::FocusLost, Event::FocusGained, Event::Resize(100, 40)] {
            let mut store = store_with_sessions(1);
            store.state.focus = FocusPane::Composer;
            store.state.composer = "draft".into();
            let mut input_state = TerminalInputState::default();
            let now = Instant::now();

            // Enter a paste burst.
            handle_terminal_event_with_input_state(
                &mut store,
                Event::Key(key(KeyCode::Char('a'))),
                &mut input_state,
                true,
                now,
            );
            // The seam event arrives (suspend happened here): paste state resets.
            handle_terminal_event_with_input_state(
                &mut store,
                seam.clone(),
                &mut input_state,
                false,
                now,
            );
            // Enter immediately after — within the old 80ms window — must submit.
            assert!(
                matches!(
                    handle_terminal_event_with_input_state(
                        &mut store,
                        Event::Key(key(KeyCode::Enter)),
                        &mut input_state,
                        false,
                        now + Duration::from_millis(10),
                    ),
                    KeyAction::Send(_)
                ),
                "Enter must submit after {seam:?} reset the paste state"
            );
        }
    }

    #[test]
    fn terminal_focus_resize_and_mouse_events_are_stable_noops() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.composer = "draft".into();

        for event in [
            Event::FocusGained,
            Event::FocusLost,
            Event::Resize(120, 40),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 10,
                row: 5,
                modifiers: KeyModifiers::empty(),
            }),
        ] {
            assert!(matches!(
                handle_terminal_event(&mut store, event),
                KeyAction::Continue
            ));
        }

        assert_eq!(store.state.focus, FocusPane::Composer);
        assert_eq!(store.state.composer, "draft");
    }

    #[test]
    fn mouse_wheel_scrolls_current_surface() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;

        assert!(matches!(
            handle_terminal_event(
                &mut store,
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollUp,
                    column: 10,
                    row: 5,
                    modifiers: KeyModifiers::empty(),
                }),
            ),
            KeyAction::Continue
        ));
        assert_eq!(store.state.transcript_scroll, 4);

        assert!(matches!(
            handle_terminal_event(
                &mut store,
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 10,
                    row: 5,
                    modifiers: KeyModifiers::empty(),
                }),
            ),
            KeyAction::Continue
        ));
        assert_eq!(store.state.transcript_scroll, 0);

        store.state.focus = FocusPane::Workspace;
        handle_terminal_event(
            &mut store,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::empty(),
            }),
        );
        assert_eq!(store.state.workspace.scroll, 4);
    }

    #[test]
    fn mouse_wheel_over_a_peek_scrolls_the_agent_view_not_the_transcript() {
        use crate::model::ChatViewTarget;
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let sid = store.state.active_session().unwrap().id.clone();
        store
            .state
            .upsert_session_agent(&sid, sample_agent_record(&sid, "ag-1"));
        handle_key(&mut store, key(KeyCode::Tab));
        assert_eq!(store.state.chat_view, ChatViewTarget::Agent("ag-1".into()));

        // A live peek is the top of the surface precedence, so the wheel drives
        // its own from-bottom offset and leaves the hidden transcript untouched.
        let wheel = |kind| {
            Event::Mouse(MouseEvent {
                kind,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::empty(),
            })
        };
        handle_terminal_event(&mut store, wheel(MouseEventKind::ScrollUp));
        assert_eq!(store.state.agent_view_scroll, 4);
        assert_eq!(store.state.transcript_scroll, 0);
        handle_terminal_event(&mut store, wheel(MouseEventKind::ScrollDown));
        assert_eq!(store.state.agent_view_scroll, 0);
        assert_eq!(store.state.transcript_scroll, 0);
    }

    #[test]
    fn reserved_text_keys_remain_navigation_outside_composer() {
        let mut store = store_with_sessions(2);
        store.state.focus = FocusPane::Sessions;

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('j'))),
            KeyAction::Continue
        ));
        assert_eq!(store.state.selected_session, 1);

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('k'))),
            KeyAction::Continue
        ));
        assert_eq!(store.state.selected_session, 0);

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('q'))),
            KeyAction::Quit
        ));
    }

    #[test]
    fn modified_jk_scroll_transcript_while_composing() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;

        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('k'), KeyModifiers::ALT)
            ),
            KeyAction::Continue
        ));
        assert_eq!(store.state.transcript_scroll, 1);

        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('j'), KeyModifiers::ALT)
            ),
            KeyAction::Continue
        ));
        assert_eq!(store.state.transcript_scroll, 0);
        assert!(store.state.composer.is_empty());
    }

    #[test]
    fn jk_navigation_covers_m9_panes_without_stealing_composer_text() {
        let mut store = store_with_sessions(1);
        store
            .state
            .artifacts
            .items
            .push(crate::model::ArtifactItem {
                title: "extra artifact".into(),
                kind: "test".into(),
                source: "test".into(),
                status: "ready".into(),
            });

        // The side panel is no longer reachable via Tab (Tab drives the sub-agent
        // switcher now), but its panes still navigate with j/k when focused
        // directly — set focus per pane and exercise the movement.
        store.state.focus = FocusPane::Artifacts;
        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('j'))),
            KeyAction::Continue
        ));
        assert_eq!(store.state.artifacts.selected, 1);

        store.state.focus = FocusPane::Workspace;
        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('j'))),
            KeyAction::Continue
        ));
        assert_eq!(store.state.workspace.selected, 1);

        store.state.focus = FocusPane::Git;
        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('j'))),
            KeyAction::Continue
        ));
        assert_eq!(store.state.git.selected, 1);

        store.state.focus = FocusPane::Composer;
        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('g'))),
            KeyAction::Continue
        ));
        assert_eq!(store.state.composer, "g");
    }

    /// A renderable preview tall enough that the overlay has real scroll room
    /// at the 100x30 terminal the overlay tests pin.
    fn diff_result_with_long_hunk(session_id: SessionKey) -> crate::model::DiffPreviewGetResult {
        crate::model::DiffPreviewGetResult {
            status: "ready".into(),
            source: "pending_store".into(),
            preview: crate::model::DiffPreview {
                session_id,
                preview_id: PreviewId::new(),
                title: Some("Patch".into()),
                files: vec![crate::model::DiffPreviewFile {
                    path: "src/lib.rs".into(),
                    old_path: None,
                    status: "modified".into(),
                    hunks: vec![crate::model::DiffPreviewHunk {
                        header: "@@ -1,60 +1,60 @@".into(),
                        lines: (1..=60)
                            .map(|n| crate::model::DiffPreviewLine {
                                kind: "added".into(),
                                content: format!("line {n}"),
                                old_line: None,
                                new_line: Some(n),
                            })
                            .collect(),
                    }],
                }],
            },
        }
    }

    fn store_with_expanded_diff_overlay() -> Store {
        let mut store = store_with_sessions(1);
        store.state.last_terminal_width = 100;
        store.state.last_terminal_height = 30;
        let session_id = store.state.sessions[0].id.clone();
        store
            .state
            .diff_preview
            .apply_result(diff_result_with_long_hunk(session_id));
        handle_key(
            &mut store,
            modified_key(KeyCode::Char('o'), KeyModifiers::CONTROL),
        );
        assert!(
            store.state.diff_preview.overlay_active(),
            "Ctrl+O on a renderable preview expands the overlay"
        );
        store
    }

    #[test]
    fn diff_preview_overlay_scrolls_and_collapses() {
        // specs/task-diff-preview-overlay-scroll.spec R1/R2: Ctrl+O opens the
        // expanded diff as a full-screen scrollable overlay on its OWN state
        // bit; j/k/PgUp/PgDn and the wheel move `diff_preview.scroll`, clamped
        // at the top; Esc collapses back to the inline preview WITHOUT closing
        // it and WITHOUT touching the global tool-output expansion.
        let mut store = store_with_expanded_diff_overlay();
        assert!(
            !store.state.expanded_tool_outputs,
            "the overlay must not hijack the global tool-output flag"
        );

        // j / Down scroll down (from-bottom: decreases), k / Up scroll up.
        handle_key(&mut store, key(KeyCode::Char('j')));
        assert_eq!(store.state.diff_preview.scroll, 0, "j at bottom stays 0");
        handle_key(&mut store, key(KeyCode::Char('k')));
        assert_eq!(store.state.diff_preview.scroll, 1, "k scrolls up");
        handle_key(&mut store, key(KeyCode::PageUp));
        assert_eq!(store.state.diff_preview.scroll, 9, "PgUp jumps 8");
        handle_key(&mut store, key(KeyCode::PageDown));
        assert_eq!(store.state.diff_preview.scroll, 1, "PgDown jumps back");
        handle_key(&mut store, key(KeyCode::End));
        assert_eq!(store.state.diff_preview.scroll, 0, "End returns to bottom");

        // Over-scrolling past the top clamps instead of banking a dead zone:
        // the very next PgDown must move the view.
        let max_scroll = app::diff_preview_overlay_max_scroll(
            &store.state,
            Palette::for_theme(store.state.theme),
        );
        assert!(max_scroll > 8, "fixture must give the overlay scroll room");
        for _ in 0..40 {
            handle_key(&mut store, key(KeyCode::PageUp));
        }
        assert_eq!(
            store.state.diff_preview.scroll, max_scroll,
            "scroll clamps at the top of the content"
        );
        handle_key(&mut store, key(KeyCode::PageDown));
        assert_eq!(
            store.state.diff_preview.scroll,
            max_scroll - 8,
            "no dead zone after over-scrolling"
        );

        // Wheel routes to the expanded diff surface.
        handle_key(&mut store, key(KeyCode::End));
        scroll_current_surface_up(&mut store, 3);
        assert_eq!(store.state.diff_preview.scroll, 3, "wheel up scrolls up");
        scroll_current_surface_down(&mut store, 3);
        assert_eq!(
            store.state.diff_preview.scroll, 0,
            "wheel down scrolls down"
        );

        // Esc collapses to inline — the preview itself stays open.
        handle_key(&mut store, key(KeyCode::Esc));
        assert!(
            !store.state.diff_preview.expanded,
            "Esc collapses the overlay"
        );
        assert!(
            store.state.diff_preview.active,
            "Esc must not close the preview"
        );
    }

    #[test]
    fn diff_overlay_owns_keyboard_and_ctrl_o_falls_back_without_renderable_diff() {
        // specs/task-diff-preview-overlay-scroll.spec R3/R4: while the overlay is up
        // it OWNS the keyboard — Ctrl+U must not clear the hidden composer —
        // and Ctrl+O without a renderable diff keeps its global tool-output
        // meaning instead of opening a near-empty modal.
        let mut store = store_with_expanded_diff_overlay();
        store.state.composer = "draft".into();
        handle_key(
            &mut store,
            modified_key(KeyCode::Char('u'), KeyModifiers::CONTROL),
        );
        assert_eq!(
            store.state.composer, "draft",
            "Ctrl+U is swallowed while the overlay owns the keyboard"
        );

        // Ctrl+O inside the overlay collapses it (round trip)...
        handle_key(
            &mut store,
            modified_key(KeyCode::Char('o'), KeyModifiers::CONTROL),
        );
        assert!(!store.state.diff_preview.expanded);
        assert!(
            !store.state.expanded_tool_outputs,
            "collapsing the overlay must not flip the global flag"
        );

        // ...and with no renderable diff (active but empty), Ctrl+O falls
        // back to the global tool-output toggle instead of expanding.
        let mut store = store_with_sessions(1);
        store.state.diff_preview.active = true;
        handle_key(
            &mut store,
            modified_key(KeyCode::Char('o'), KeyModifiers::CONTROL),
        );
        assert!(
            !store.state.diff_preview.expanded,
            "an empty preview never expands to a full-screen modal"
        );
        assert!(store.state.expanded_tool_outputs);
    }

    #[test]
    fn diff_overlay_stage_key_collapses_so_the_composer_is_visible() {
        // specs/task-diff-preview-overlay-scroll.spec R6: `c` stages the selected hunk
        // into the composer and collapses the overlay — otherwise the staged
        // prompt sits under a modal that keeps swallowing every keystroke.
        let mut store = store_with_expanded_diff_overlay();
        handle_key(&mut store, key(KeyCode::Char('c')));
        assert!(
            !store.state.diff_preview.expanded,
            "staging collapses the overlay"
        );
        assert!(store.state.composer.contains("file: src/lib.rs"));
        assert_eq!(store.state.focus, FocusPane::Composer);
    }

    #[test]
    fn showing_a_pending_decision_collapses_the_diff_overlay() {
        // specs/task-diff-preview-overlay-scroll.spec R5: the approval/question dialogs
        // take key priority over the overlay but render beneath it — becoming
        // visible must collapse the overlay so the user never blind-types at a
        // covered dialog.
        let mut store = store_with_expanded_diff_overlay();
        store.state.approval = Some(crate::model::ApprovalModalState {
            session_id: store.state.sessions[0].id.clone(),
            approval_id: octos_ui_protocol::ui_protocol::ApprovalId::new(),
            turn_id: octos_ui_protocol::ui_protocol::TurnId::new(),
            tool_name: "shell".into(),
            title: "Run command".into(),
            body: "approve?".into(),
            approval_kind: None,
            risk: None,
            typed_details: None,
            render_hints: None,
            visible: false,
        });
        assert!(store.show_pending_approval());
        assert!(
            !store.state.diff_preview.expanded,
            "a shown approval collapses the overlay"
        );
        assert!(
            store.state.diff_preview.active,
            "the inline preview survives the collapse"
        );
    }

    #[test]
    fn session_switch_preserves_per_session_composer_drafts() {
        let mut store = store_with_sessions(2);
        store.state.composer = "draft one".into();

        // Tab now drives the sub-agent switcher rather than side-panel focus;
        // reach the Sessions pane directly to exercise draft preservation.
        store.state.focus = FocusPane::Sessions;
        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('j'))),
            KeyAction::Continue
        ));
        assert_eq!(store.state.selected_session, 1);
        assert!(store.state.composer.is_empty());

        store.state.composer = "draft two".into();
        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('k'))),
            KeyAction::Continue
        ));
        assert_eq!(store.state.selected_session, 0);
        assert_eq!(store.state.composer, "draft one");
    }

    #[test]
    fn ctrl_u_clears_staged_messages_before_composer_draft() {
        let mut store = store_with_sessions(1);
        store.state.composer = "draft".into();
        store.state.pending_messages.push("next prompt".into());

        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('u'), KeyModifiers::CONTROL)
            ),
            KeyAction::Continue
        ));
        assert!(store.state.pending_messages.is_empty());
        assert_eq!(store.state.composer, "draft");
        assert_eq!(store.state.status, "Cleared 1 staged message(s)");

        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('u'), KeyModifiers::CONTROL)
            ),
            KeyAction::Continue
        ));
        assert!(store.state.composer.is_empty());
        assert_eq!(store.state.status, "Cleared composer draft");
    }

    #[test]
    fn ctrl_o_toggles_tool_output_expansion_without_leaving_composer() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;

        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('o'), KeyModifiers::CONTROL)
            ),
            KeyAction::Continue
        ));
        assert!(store.state.expanded_tool_outputs);
        assert_eq!(store.state.focus, FocusPane::Composer);
        assert_eq!(store.state.status, "Expanded tool output + diff");

        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('o'), KeyModifiers::CONTROL)
            ),
            KeyAction::Continue
        ));
        assert!(!store.state.expanded_tool_outputs);
        assert_eq!(store.state.status, "Collapsed tool output + diff");
    }

    /// Codex-style dialog dismissal: Enter on an EMPTY composer closes the
    /// `/btw` aside pane; Enter with text still submits (and dismisses via the
    /// submit path). Mirrors codex's bottom-pane "Enter to close" convention.
    #[test]
    fn empty_composer_enter_dismisses_btw_aside() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let session_id = store.state.sessions[0].id.clone();
        store.state.set_btw_answering(&session_id, "quick q".into());
        assert!(store.state.btw_asides.contains_key(&session_id));

        assert!(matches!(
            handle_key(&mut store, modified_key(KeyCode::Enter, KeyModifiers::NONE)),
            KeyAction::Continue
        ));
        assert!(
            !store.state.btw_asides.contains_key(&session_id),
            "empty-composer Enter must close the aside pane"
        );

        // Without an aside, empty Enter stays a no-op (no send, no crash).
        assert!(matches!(
            handle_key(&mut store, modified_key(KeyCode::Enter, KeyModifiers::NONE)),
            KeyAction::Continue
        ));
    }

    /// Codex Enter semantics: Enter on a highlighted ARGUMENT-LESS command
    /// dispatches it immediately — one Enter from partial name to the
    /// command's page (here `/them` → the theme menu), never the old
    /// complete-into-composer + second-Enter round trip. Argful commands
    /// complete with a trailing space instead (args must be typed anyway;
    /// the next Enter executes the draft directly).
    #[test]
    fn slash_popup_enter_dispatches_selection_like_codex() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        for ch in "/them".chars() {
            handle_key(&mut store, key(KeyCode::Char(ch)));
        }
        handle_key(&mut store, key(KeyCode::Enter));
        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .map(|frame| frame.id.as_str()),
            Some(crate::menu::registry::MENU_THEME),
            "one Enter on a partial argless command must open its page"
        );
        assert!(
            store.state.composer.is_empty(),
            "dispatch must not leave the completed name in the composer"
        );

        // Optional-arg command: bare dispatch is valid (opens its page) —
        // one Enter must go straight there too, composer cleared.
        store.close_menu();
        store.state.set_composer_text("");
        for ch in "/lang".chars() {
            handle_key(&mut store, key(KeyCode::Char(ch)));
        }
        handle_key(&mut store, key(KeyCode::Enter));
        assert!(
            store.state.composer.is_empty(),
            "optional-arg command dispatches bare, composer cleared"
        );
        assert_ne!(
            store
                .state
                .menu_stack
                .active()
                .map(|frame| frame.id.as_str()),
            Some(crate::menu::registry::MENU_HELP),
            "dispatch must leave the help popup (command page or closed)"
        );
    }

    /// Live-terminal bug: typing `/btw <args>` filtered the registry with the
    /// WHOLE draft (args included) — "No options available" — and Enter
    /// executed the draft but left the stale popup open, burying the aside
    /// pane. The popup must (a) keep filtering by the command token only and
    /// (b) close when Enter executes the draft.
    #[test]
    fn slash_draft_with_args_keeps_match_and_enter_closes_menu() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;

        for ch in "/btw what are you doing".chars() {
            handle_key(&mut store, key(KeyCode::Char(ch)));
        }
        assert_eq!(store.state.composer, "/btw what are you doing");
        // (a) the filter uses the command token, so /btw stays matched.
        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .map(|frame| frame.search_query.as_str()),
            Some("btw"),
            "popup must filter by the command token, not the whole draft"
        );

        // (b) Enter executes the draft AND closes the popup.
        let action = handle_key(&mut store, key(KeyCode::Enter));
        assert!(
            store.state.menu_stack.active().is_none(),
            "executing the slash draft must close the popup"
        );
        assert!(
            !matches!(action, KeyAction::Quit),
            "draft execution must not quit"
        );
        assert!(
            store.state.composer.is_empty(),
            "submitting the draft must clear the composer"
        );
    }

    #[test]
    fn typing_slash_opens_registry_backed_menu() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('/'))),
            KeyAction::Continue
        ));

        assert_eq!(store.state.composer, "/");
        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .map(|frame| frame.id.as_str()),
            Some(crate::menu::registry::MENU_HELP)
        );
        let expected = crate::menu::CommandRegistry::with_core_commands()
            .visible_commands(&store.state.availability_context())
            .into_iter()
            .map(|visible| visible.command.slash_name())
            .collect::<Vec<_>>();
        let Some(crate::menu::MenuBuildResult::Ready(spec)) = store.state.active_menu.as_ref()
        else {
            panic!("expected registry help menu");
        };
        let actual = spec
            .items
            .iter()
            .map(|item| item.label.clone())
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    #[test]
    fn typing_in_searchable_menu_filters_items() {
        let mut store = store_with_sessions(1);
        store.open_menu(crate::menu::MenuId::from(crate::menu::registry::MENU_HELP));

        for ch in "theme".chars() {
            assert!(matches!(
                handle_key(&mut store, key(KeyCode::Char(ch))),
                KeyAction::Continue
            ));
        }

        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .map(|frame| frame.search_query.as_str()),
            Some("theme")
        );
        let Some(crate::menu::MenuBuildResult::Ready(spec)) = store.state.active_menu.as_ref()
        else {
            panic!("expected registry help menu");
        };
        let labels = spec
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(labels, vec!["/theme"]);
    }

    #[test]
    fn exact_slash_command_typed_through_popup_dispatches_command() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.target = Some("ws://127.0.0.1:50080/api/ui-protocol/ws".into());
        store.state.capabilities = Some(crate::menu::CapabilitySet::from_methods([
            octos_ui_protocol::ui_protocol::methods::PERMISSION_PROFILE_LIST,
            octos_ui_protocol::ui_protocol::methods::PERMISSION_PROFILE_SET,
        ]));

        for ch in "/permissions".chars() {
            assert!(matches!(
                handle_key(&mut store, key(KeyCode::Char(ch))),
                KeyAction::Continue
            ));
        }

        assert_eq!(store.state.composer, "/permissions");
        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .map(|frame| frame.search_query.as_str()),
            Some("permissions")
        );

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Enter)),
            KeyAction::Continue
        ));

        assert!(store.state.composer.is_empty());
        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .map(|frame| frame.id.as_str()),
            Some(crate::menu::registry::MENU_PERMISSIONS)
        );
    }

    #[test]
    fn slash_ps_is_handled_locally_without_prompt_submission() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.composer = "/ps".into();
        store.state.sessions[0].tasks.push(TaskView {
            id: TaskId::new(),
            title: "cargo test".into(),
            state: TaskRuntimeState::Running,
            runtime_detail: Some("running tests".into()),
            output_tail: "test output".into(),
            turn_id: None,
        });
        store.state.sessions[0].tasks.push(TaskView {
            id: TaskId::new(),
            title: "format".into(),
            state: TaskRuntimeState::Completed,
            runtime_detail: None,
            output_tail: String::new(),
            turn_id: None,
        });

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Enter)),
            KeyAction::Continue
        ));

        assert!(store.state.composer.is_empty());
        assert!(store.state.sessions[0].messages.is_empty());
        assert_eq!(store.state.focus, FocusPane::Tasks);
        assert!(store.state.status.contains("Local /ps: idle"));
        assert!(store.state.status.contains("2 total"));
        assert_eq!(
            store.state.activity.last().map(|item| item.title.as_str()),
            Some("local /ps")
        );
    }

    #[test]
    fn slash_stop_interrupts_active_turn_without_prompt_submission() {
        let turn_id = TurnId::new();
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.composer = "/stop".into();
        store.state.sessions[0].live_reply = Some(LiveReply {
            turn_id: turn_id.clone(),
            text: "streaming".into(),
        });

        let action = handle_key(&mut store, key(KeyCode::Enter));

        let AppUiCommand::InterruptTurn(params) = sent_command(action) else {
            panic!("expected InterruptTurn command");
        };
        assert_eq!(params.turn_id, turn_id);
        assert!(store.state.composer.is_empty());
        assert!(store.state.sessions[0].messages.is_empty());
        assert_eq!(store.state.status, "Interrupt requested for active turn");
    }

    #[test]
    fn slash_stop_without_active_turn_reports_local_message() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.composer = "/stop".into();

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Enter)),
            KeyAction::Continue
        ));

        assert!(store.state.composer.is_empty());
        assert!(store.state.sessions[0].messages.is_empty());
        assert_eq!(store.state.status, "No active turn to interrupt");
        let activity = store.state.activity.last().expect("local activity");
        assert_eq!(activity.kind, ActivityKind::Warning);
        assert_eq!(activity.title, "local /stop");
    }

    #[test]
    fn unknown_slash_command_reports_help_without_prompt_submission() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.composer = "/wat".into();

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Enter)),
            KeyAction::Continue
        ));

        // Draft-kept contract (2026-08-02): the typo stays in the composer for
        // in-place correction instead of being discarded with the warning.
        assert_eq!(store.state.composer, "/wat");
        assert!(store.state.sessions[0].messages.is_empty());
        assert_eq!(
            store.state.status,
            "Unknown slash command: /wat. Try /ps, /stop, or /help."
        );
        let activity = store.state.activity.last().expect("local activity");
        assert_eq!(activity.kind, ActivityKind::Warning);
        assert_eq!(activity.title, "local slash command");
    }

    #[test]
    fn slash_exit_quits_without_prompt_submission() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.composer = "/exit".into();

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Enter)),
            KeyAction::Quit
        ));

        assert!(store.state.exit_requested);
        assert!(store.state.composer.is_empty());
        assert!(store.state.sessions[0].messages.is_empty());
    }

    #[test]
    fn ctrl_c_emits_interrupt_for_active_turn() {
        let turn_id = TurnId::new();
        let mut store = store_with_sessions(1);
        store.state.sessions[0].live_reply = Some(LiveReply {
            turn_id: turn_id.clone(),
            text: "streaming".into(),
        });

        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );

        let AppUiCommand::InterruptTurn(params) = sent_command(action) else {
            panic!("expected InterruptTurn command");
        };
        assert_eq!(params.turn_id, turn_id);
        assert_eq!(store.state.status, "Interrupt requested for active turn");
    }

    #[test]
    fn ctrl_x_sends_pending_once_and_preserves_composer_draft() {
        let mut store = store_with_sessions(1);
        let session = store.state.sessions[0].id.clone();
        store
            .state
            .diff_preview
            .apply_result(diff_result_with_two_hunks(session));
        let turn_id = TurnId::new();
        store.state.sessions[0].live_reply = Some(LiveReply {
            turn_id: turn_id.clone(),
            text: "working".into(),
        });
        store.state.pending_messages.push("next task".into());
        store.state.set_composer_text("unfinished draft");
        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL),
        );
        assert!(
            matches!(sent_command(action), AppUiCommand::InterruptTurn(p) if p.turn_id == turn_id)
        );
        assert_eq!(store.state.composer, "unfinished draft");
        assert!(store.state.pending_interrupt_restores.is_empty());
        assert_eq!(store.state.pending_messages, vec!["next task"]);
        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL)
            ),
            KeyAction::Continue
        ));
    }

    #[test]
    fn tab_queues_draft_even_when_enter_steers_by_default() {
        let mut store = store_with_sessions(1);
        store.state.sessions[0].live_reply = Some(LiveReply {
            turn_id: TurnId::new(),
            text: "working".into(),
        });
        store.state.capabilities = Some(crate::menu::CapabilitySet::from_methods([
            crate::model::APPUI_METHOD_TURN_STEER,
        ]));
        assert!(store.state.steer_mid_turn);
        store.state.set_composer_text("do this later");
        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Tab)),
            KeyAction::Continue
        ));
        assert_eq!(store.state.pending_messages, vec!["do this later"]);
        assert!(store.state.composer.is_empty());
        assert!(store.state.pending_turn_steers.is_empty());
        store.state.pending_messages.clear();
        store.state.set_composer_text("correct the current work");
        assert!(matches!(
            sent_command(handle_key(&mut store, key(KeyCode::Enter))),
            AppUiCommand::TurnSteer(_)
        ));
    }

    #[test]
    fn esc_interrupts_when_staged_messages_are_waiting() {
        let turn_id = TurnId::new();
        let mut store = store_with_sessions(1);
        store.state.sessions[0].live_reply = Some(LiveReply {
            turn_id: turn_id.clone(),
            text: "streaming".into(),
        });
        store.state.pending_messages.push("send this next".into());

        let action = handle_key(&mut store, key(KeyCode::Esc));

        let AppUiCommand::InterruptTurn(params) = sent_command(action) else {
            panic!("expected InterruptTurn command");
        };
        assert_eq!(params.turn_id, turn_id);
        assert_eq!(
            store.state.status,
            "Interrupt requested; staged message will submit when the turn stops"
        );
    }

    #[test]
    fn esc_interrupts_active_turn_without_staged_messages() {
        let turn_id = TurnId::new();
        let mut store = store_with_sessions(1);
        store.state.sessions[0].live_reply = Some(LiveReply {
            turn_id: turn_id.clone(),
            text: "streaming".into(),
        });
        assert!(!store.state.has_pending_messages());

        let action = handle_key(&mut store, key(KeyCode::Esc));

        let AppUiCommand::InterruptTurn(params) = sent_command(action) else {
            panic!("expected InterruptTurn command");
        };
        assert_eq!(params.turn_id, turn_id);
        assert_eq!(store.state.status, "Interrupt requested for active turn");
    }

    #[test]
    fn esc_without_active_turn_or_cancellable_task_refocuses_composer() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Tasks;
        assert!(store.state.active_turn().is_none());
        // No tasks at all → nothing cancellable → Esc just refocuses.

        let action = handle_key(&mut store, key(KeyCode::Esc));

        assert!(matches!(action, KeyAction::Continue));
        assert_eq!(store.state.focus, FocusPane::Composer);
    }

    #[test]
    fn esc_cancels_running_background_task_even_when_selection_is_stale() {
        // Stale-selection regression (codex P2): the Tasks-pane selection sits
        // on an older COMPLETED task — `selected_task` defaults to 0 and is not
        // moved when newer tasks are appended (`apply_task_update` pushes) — but
        // a later spawn_only task is still running. Esc with no live turn must
        // cancel the RUNNING task, not no-op on the selected completed row
        // (which is the reported bug: Esc looked dead while orchestration ran).
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.set_capabilities(UiProtocolCapabilities::new(
            &[octos_ui_protocol::ui_protocol::methods::TASK_CANCEL],
            &[],
        ));
        // Index 0 (the selected row): already completed.
        store.state.sessions[0].tasks.push(TaskView {
            id: TaskId::new(),
            title: "done".into(),
            state: TaskRuntimeState::Completed,
            runtime_detail: None,
            output_tail: String::new(),
            turn_id: None,
        });
        // Index 1: the live background task the user wants to stop.
        let running_id = TaskId::new();
        store.state.sessions[0].tasks.push(TaskView {
            id: running_id.clone(),
            title: "deep_research".into(),
            state: TaskRuntimeState::Running,
            runtime_detail: None,
            output_tail: String::new(),
            turn_id: None,
        });
        assert_eq!(
            store.state.selected_task, 0,
            "selection sits on the completed task"
        );
        assert!(store.state.active_turn().is_none());

        let action = handle_key(&mut store, key(KeyCode::Esc));

        let AppUiCommand::CancelTask(params) = sent_command(action) else {
            panic!("expected CancelTask command for the running task");
        };
        assert_eq!(
            params.task_id, running_id,
            "must cancel the running task, not the selected completed one"
        );
    }

    #[test]
    fn vim_normal_esc_falls_through_to_interrupt_active_turn() {
        // Fix #1: with vim mode on and the composer in Normal mode, Esc used to
        // be swallowed unconditionally, so it could never interrupt a running
        // turn (mirror of `esc_interrupts_active_turn_without_staged_messages`).
        let turn_id = TurnId::new();
        let mut store = store_with_sessions(1);
        store.state.sessions[0].live_reply = Some(LiveReply {
            turn_id: turn_id.clone(),
            text: "streaming".into(),
        });
        store.state.vim_mode = true;
        store.state.composer_mode = crate::model::ComposerMode::Normal;
        store.state.focus = FocusPane::Composer;

        let action = handle_key(&mut store, key(KeyCode::Esc));

        let AppUiCommand::InterruptTurn(params) = sent_command(action) else {
            panic!("expected InterruptTurn command");
        };
        assert_eq!(params.turn_id, turn_id);
    }

    #[test]
    fn vim_normal_esc_with_pending_operator_clears_it_without_interrupting() {
        let mut store = store_with_sessions(1);
        store.state.sessions[0].live_reply = Some(LiveReply {
            turn_id: TurnId::new(),
            text: "streaming".into(),
        });
        store.state.vim_mode = true;
        store.state.composer_mode = crate::model::ComposerMode::Normal;
        store.state.focus = FocusPane::Composer;
        store.state.composer_vim_pending = Some('d');

        let action = handle_key(&mut store, key(KeyCode::Esc));

        assert!(matches!(action, KeyAction::Continue));
        assert_eq!(store.state.composer_vim_pending, None);
        assert!(
            store.state.active_turn().is_some(),
            "Esc with a pending operator only clears it; the turn keeps running"
        );
    }

    #[test]
    fn activity_navigator_enter_runs_the_full_session_switch_bundle() {
        // codex P1 (deep-review wave): the navigator Enter path assigned
        // `selected_session` directly, bypassing `switch_selected_session` —
        // the outgoing session's draft was never persisted (and with
        // per-session staged queues, the old session's staged prompts stayed
        // on the active queue, misdelivering into the picked session).
        let mut store = store_with_sessions(2);
        store.state.set_composer_text("draft for zero");
        // A task row is unambiguously linked to its owning session (activity
        // items without a turn also match the ACTIVE session via the
        // belongs-to fallback, which would make row 0 a self-switch).
        store.state.sessions[1].tasks.push(TaskView {
            id: TaskId::new(),
            title: "background probe".into(),
            state: TaskRuntimeState::Running,
            runtime_detail: None,
            output_tail: String::new(),
            turn_id: None,
        });
        store.state.activity_navigator.active = true;
        store.state.activity_navigator.selected = 0;

        handle_activity_navigator_key(&mut store, key(KeyCode::Enter));

        assert_eq!(
            store.state.selected_session, 1,
            "navigator pick lands on the target session"
        );
        assert!(
            store.state.composer.is_empty(),
            "outgoing draft must not bleed into the picked session"
        );
        // Switching back restores the stashed draft — proof the full bundle ran.
        store.state.switch_selected_session(0);
        assert_eq!(store.state.composer, "draft for zero");
    }

    #[test]
    fn shifted_digit_does_not_fire_menu_shortcut() {
        // codex P3: some terminals report Shift+digit as Char(digit)+SHIFT,
        // and handle_key routes SHIFT through the plain-key path — shifted
        // input in a searchable menu must go to the filter, not dispatch the
        // advertised numeric shortcut.
        let mut store = store_with_sessions(1);
        store.open_menu(crate::menu::MenuId::from(crate::menu::registry::MENU_HELP));
        assert!(store.state.active_menu.is_some(), "help menu open");
        let before = store
            .state
            .menu_stack
            .active()
            .map(|frame| frame.selected_index);

        let action = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::SHIFT),
        );

        assert!(matches!(action, KeyAction::Continue));
        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .map(|frame| frame.selected_index),
            before,
            "shifted digit must not move/dispatch the shortcut selection"
        );
        assert!(
            store.state.active_menu.is_some(),
            "menu stays open (nothing dispatched)"
        );
    }

    #[test]
    fn sessions_pane_switch_back_drains_the_staged_queue() {
        // codex round-2 P2: switch_selected_session restores the incoming
        // session's staged queue, but the Sessions-pane Up/Down path never
        // drained it — the staged prompt sat stuck until an unrelated turn
        // event. The direct-switch paths now enqueue the drained submit on
        // the follow-up queue.
        let mut store = store_with_sessions(2);
        // Switch away FIRST (the outgoing bundle stashes session 0's — empty —
        // active queue), THEN seed session 0's stash: a staged prompt left
        // behind when its terminal fired while session 1 was active.
        store.state.switch_selected_session(1);
        store.state.pending_messages_by_session.insert(
            store.state.sessions[0].id.clone(),
            vec!["staged for zero".into()],
        );
        store.state.focus = FocusPane::Sessions;

        // Down wraps 1 -> 0 (two sessions): the direct switch back must drain.
        handle_key(&mut store, key(KeyCode::Down));

        assert_eq!(store.state.selected_session, 0);
        let follow_up = store
            .state
            .pending_autonomy_hydration
            .iter()
            .find_map(|command| match command {
                AppUiCommand::SubmitPrompt(params) => {
                    params.input.iter().find_map(|item| match item {
                        octos_ui_protocol::ui_protocol::InputItem::Text { text } => {
                            Some(text.clone())
                        }
                        _ => None,
                    })
                }
                _ => None,
            });
        assert_eq!(
            follow_up.as_deref(),
            Some("staged for zero"),
            "the restored staged prompt must be submitted as a follow-up"
        );
        assert!(
            store.state.pending_messages.is_empty(),
            "the staged queue drained"
        );
    }

    #[test]
    fn vim_insert_esc_switches_to_normal_without_interrupting() {
        let mut store = store_with_sessions(1);
        store.state.sessions[0].live_reply = Some(LiveReply {
            turn_id: TurnId::new(),
            text: "streaming".into(),
        });
        store.state.vim_mode = true;
        store.state.composer_mode = crate::model::ComposerMode::Insert;
        store.state.focus = FocusPane::Composer;

        let action = handle_key(&mut store, key(KeyCode::Esc));

        assert!(matches!(action, KeyAction::Continue));
        assert_eq!(
            store.state.composer_mode,
            crate::model::ComposerMode::Normal
        );
        assert!(store.state.active_turn().is_some());
    }

    #[test]
    fn vim_normal_esc_exits_transcript_pager() {
        let mut store = store_with_sessions(1);
        store.state.vim_mode = true;
        store.state.composer_mode = crate::model::ComposerMode::Normal;
        store.state.focus = FocusPane::Composer;
        store.state.transcript_pager_active = true;

        let action = handle_key(&mut store, key(KeyCode::Esc));

        assert!(matches!(action, KeyAction::Continue));
        assert!(
            !store.state.transcript_pager_active,
            "Esc in vim Normal mode must still exit the transcript pager"
        );
    }

    // ----- `!` bang command — event-loop-level regression pins (user report:
    // ----- "`!` stopped working"). The store-level dispatch is covered in
    // ----- `store::tests`; these drive the REAL key pipeline (`handle_key`)
    // ----- so no modal / focus / steer / vim gate can silently swallow the
    // ----- draft between the keypress and `compose_command`.

    /// Type `!echo hi` key-by-key and submit with Enter on an idle session:
    /// the event loop must come back with the `LocalShellExec` send. The `!`
    /// is delivered as Shift+Char (how Shift+1 layouts report it) to pin that
    /// the SHIFT modifier routes through the plain-key path, not a modified-
    /// key edit.
    #[test]
    fn bang_draft_enter_dispatches_local_shell_exec_when_idle() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;

        handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('!'), KeyModifiers::SHIFT),
        );
        assert!(
            store.shell_escape_mode_active(),
            "`!` on an empty composer enters shell-escape mode"
        );
        for ch in "echo hi".chars() {
            handle_key(&mut store, key(KeyCode::Char(ch)));
        }

        let action = handle_key(&mut store, key(KeyCode::Enter));

        let command = sent_command(action);
        let AppUiCommand::LocalShellExec { cmd, .. } = command else {
            panic!("expected LocalShellExec, got {command:?}");
        };
        assert_eq!(cmd, "echo hi");
        assert!(store.state.composer.is_empty(), "draft cleared on dispatch");
    }

    #[test]
    fn every_bang_command_is_run_through_the_terminal_handoff() {
        let mut store = store_with_sessions(1);
        store.state.set_composer_text("!exit 0");
        let command = store.compose_command().expect("bang dispatches");
        let mut backend = FakeBackend::new(Vec::new());
        let mut terminal = InlineTerminal::new(RecordingBackend::new(80, 24)).unwrap();
        terminal.set_viewport_area(Rect::new(0, 16, 80, 8));
        let mut guard = TerminalGuard {
            mode: RenderMode::Inline,
            saved_inline_viewport: None,
            saved_visible_history_extent: None,
            saved_inline_screen_size: None,
            mouse_captured: false,
            live_inline_viewport: Some(terminal.viewport_area),
        };

        let handed_off =
            dispatch_input_command(&mut backend, &mut terminal, &mut guard, &mut store, command)
                .unwrap();

        assert!(handed_off);
        assert!(
            backend.sent.is_empty(),
            "local shell never reaches the RPC backend"
        );
        assert_eq!(guard.mode, RenderMode::Inline, "normal screen is restored");
        assert_eq!(
            terminal.backend().buf,
            b"\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n",
            "reserve exactly the old live viewport beneath child output"
        );
        let report = store.state.activity.last().expect("settled bang report");
        assert_eq!(report.success, Some(true));
        assert_eq!(report.status, "complete");
        assert!(
            report
                .output_preview
                .as_deref()
                .is_some_and(|output| !output.is_empty()),
            "the restored TUI explains that output was shown in the terminal"
        );
    }

    #[test]
    fn terminal_handoff_restores_prior_alt_screen_and_mouse_capture() {
        let mut terminal = InlineTerminal::new(RecordingBackend::new(80, 24)).unwrap();
        terminal.set_viewport_area(Rect::new(0, 16, 80, 8));
        let mut guard = TerminalGuard {
            mode: RenderMode::Inline,
            saved_inline_viewport: None,
            saved_visible_history_extent: None,
            saved_inline_screen_size: None,
            mouse_captured: false,
            live_inline_viewport: Some(terminal.viewport_area),
        };
        guard.enter_alt_screen(&mut terminal).unwrap();
        guard.sync_mouse_capture(&mut terminal, true).unwrap();

        let outcome = run_local_shell_with_terminal(
            &mut terminal,
            &mut guard,
            "exit 0".into(),
            "local-shell:restore-state".into(),
        )
        .unwrap();

        assert!(outcome.restore_error.is_none());
        assert_eq!(guard.mode, RenderMode::AltScreen);
        assert!(guard.mouse_captured);
    }

    /// Enter with a `!` draft DURING a live steer-capable turn must still
    /// dispatch the local exec — never a `TurnSteer`, never a staged message
    /// (#406 interaction; the steer chokepoint sits after the bang intercept).
    #[test]
    fn bang_draft_enter_mid_turn_executes_locally_never_steers_or_stages() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.steer_mid_turn = true;
        store.state.capabilities = Some(crate::menu::CapabilitySet::from_methods([
            crate::model::APPUI_METHOD_TURN_STEER,
        ]));
        store.state.sessions[0].live_reply = Some(LiveReply {
            turn_id: TurnId::new(),
            text: "streaming".into(),
        });
        assert!(
            store.state.active_turn().is_some(),
            "precondition: the turn is live, so a plain prompt WOULD steer"
        );
        store.state.set_composer_text("!git status");

        let action = handle_key(&mut store, key(KeyCode::Enter));

        let command = sent_command(action);
        let AppUiCommand::LocalShellExec { cmd, .. } = command else {
            panic!("expected LocalShellExec, got {command:?}");
        };
        assert_eq!(cmd, "git status");
        assert!(
            store.state.pending_turn_steers.is_empty(),
            "bang must not be steered into the live turn"
        );
        assert!(
            store.state.pending_messages.is_empty(),
            "bang must not be staged behind the live turn"
        );
    }

    /// `dispatch_bang_command` parks focus on the Tasks dock so the running
    /// chip is visible. The NEXT `!` must still reach the composer (the
    /// catch-all char arm refocuses it) — a bang after a bang keeps working.
    #[test]
    fn bang_after_bang_refocuses_composer_and_executes_again() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.set_composer_text("!pwd");
        let first = sent_command(handle_key(&mut store, key(KeyCode::Enter)));
        assert!(matches!(first, AppUiCommand::LocalShellExec { .. }));
        assert_eq!(
            store.state.focus,
            FocusPane::Composer,
            "a bang keeps the composer focused (the Tasks dock cannot show its result)"
        );

        handle_key(&mut store, key(KeyCode::Char('!')));
        assert_eq!(store.state.focus, FocusPane::Composer);
        assert!(store.shell_escape_mode_active());
        for ch in "pwd".chars() {
            handle_key(&mut store, key(KeyCode::Char(ch)));
        }
        let action = handle_key(&mut store, key(KeyCode::Enter));
        let command = sent_command(action);
        let AppUiCommand::LocalShellExec { cmd, .. } = command else {
            panic!("expected LocalShellExec, got {command:?}");
        };
        assert_eq!(cmd, "pwd");
    }

    // ----- `!` bang × Vim mode -----

    /// Vim Insert mode behaves like the plain composer: `!` on an empty
    /// composer enters shell-escape mode and Enter runs the command locally.
    #[test]
    fn vim_insert_mode_bang_flow_executes_end_to_end() {
        let mut store = store_with_sessions(1);
        store.state.vim_mode = true;
        store.state.composer_mode = crate::model::ComposerMode::Insert;
        store.state.focus = FocusPane::Composer;

        handle_key(&mut store, key(KeyCode::Char('!')));
        assert!(store.shell_escape_mode_active());
        for ch in "ls".chars() {
            handle_key(&mut store, key(KeyCode::Char(ch)));
        }

        let action = handle_key(&mut store, key(KeyCode::Enter));

        let command = sent_command(action);
        let AppUiCommand::LocalShellExec { cmd, .. } = command else {
            panic!("expected LocalShellExec, got {command:?}");
        };
        assert_eq!(cmd, "ls");
    }

    /// THE regression (vim users): Normal mode swallowed EVERY unmapped char,
    /// so after any reflexive Esc the `!` shell-escape trigger was silently
    /// dead — "`!` stopped working". `!` on an EMPTY composer is the
    /// shell-escape trigger, not text entry: it must fall through to the
    /// prefix-trigger arm (insert + cwd hint) and flip to Insert mode so the
    /// command text can be typed, exactly like the plain-composer flow.
    #[test]
    fn vim_normal_mode_bang_on_empty_composer_enters_shell_escape_and_insert() {
        let mut store = store_with_sessions(1);
        store.state.vim_mode = true;
        store.state.composer_mode = crate::model::ComposerMode::Normal;
        store.state.focus = FocusPane::Composer;

        handle_key(&mut store, key(KeyCode::Char('!')));

        assert_eq!(store.state.composer, "!");
        assert!(store.shell_escape_mode_active());
        assert_eq!(
            store.state.composer_mode,
            crate::model::ComposerMode::Insert,
            "shell-escape entry must flip to Insert so the command can be typed"
        );

        // And the whole flow works: type the command, Enter dispatches it.
        for ch in "ls".chars() {
            handle_key(&mut store, key(KeyCode::Char(ch)));
        }
        let action = handle_key(&mut store, key(KeyCode::Enter));
        let command = sent_command(action);
        let AppUiCommand::LocalShellExec { cmd, .. } = command else {
            panic!("expected LocalShellExec, got {command:?}");
        };
        assert_eq!(cmd, "ls");
    }

    /// Vim semantics preserved: `!` is only the shell-escape trigger on an
    /// EMPTY composer. With draft text present, Normal mode still swallows it
    /// (text entry requires Insert) and stays in Normal.
    #[test]
    fn vim_normal_mode_bang_mid_draft_stays_swallowed() {
        let mut store = store_with_sessions(1);
        store.state.vim_mode = true;
        store.state.composer_mode = crate::model::ComposerMode::Normal;
        store.state.focus = FocusPane::Composer;
        store.state.set_composer_text("draft");

        let action = handle_key(&mut store, key(KeyCode::Char('!')));

        assert!(matches!(action, KeyAction::Continue));
        assert_eq!(store.state.composer, "draft", "no stray `!` inserted");
        assert_eq!(
            store.state.composer_mode,
            crate::model::ComposerMode::Normal
        );
        assert!(!store.shell_escape_mode_active());
    }

    /// A pending operator (`d` / `g` / `c`) owns the next key: `d!` resolves
    /// (and discards) the unknown sequence instead of entering shell-escape
    /// mode, even on an empty composer.
    #[test]
    fn vim_normal_pending_operator_consumes_bang_without_entering_shell_escape() {
        let mut store = store_with_sessions(1);
        store.state.vim_mode = true;
        store.state.composer_mode = crate::model::ComposerMode::Normal;
        store.state.focus = FocusPane::Composer;
        store.state.composer_vim_pending = Some('d');

        let action = handle_key(&mut store, key(KeyCode::Char('!')));

        assert!(matches!(action, KeyAction::Continue));
        assert!(store.state.composer.is_empty());
        assert!(!store.shell_escape_mode_active());
        assert_eq!(store.state.composer_vim_pending, None, "sequence resolved");
        assert_eq!(
            store.state.composer_mode,
            crate::model::ComposerMode::Normal
        );
    }

    /// Enter in vim Normal mode still submits: an existing `!` draft (typed in
    /// Insert, then Esc'd to Normal) dispatches the local exec.
    #[test]
    fn vim_normal_mode_enter_submits_bang_draft() {
        let mut store = store_with_sessions(1);
        store.state.vim_mode = true;
        store.state.composer_mode = crate::model::ComposerMode::Normal;
        store.state.focus = FocusPane::Composer;
        store.state.set_composer_text("!pwd");

        let action = handle_key(&mut store, key(KeyCode::Enter));

        let command = sent_command(action);
        let AppUiCommand::LocalShellExec { cmd, .. } = command else {
            panic!("expected LocalShellExec, got {command:?}");
        };
        assert_eq!(cmd, "pwd");
    }

    #[test]
    fn d_requests_diff_preview_when_selected_task_exposes_preview_id() {
        let preview_id = PreviewId::new();
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Tasks;
        store.state.sessions[0].tasks.push(TaskView {
            id: TaskId::new(),
            title: "diff".into(),
            state: TaskRuntimeState::Running,
            runtime_detail: Some(format!("preview_id={}", preview_id.0)),
            output_tail: String::new(),
            turn_id: None,
        });

        let action = handle_key(&mut store, key(KeyCode::Char('d')));

        let AppUiCommand::GetDiffPreview(params) = sent_command(action) else {
            panic!("expected GetDiffPreview command");
        };
        assert_eq!(params.preview_id, preview_id);
        assert!(store.state.diff_preview.active);
        assert_eq!(store.state.status, "Requested diff preview");
    }

    /// The `d` arm must require non-composer focus on BOTH of its paths.
    /// Gating only the open path — and letting a bare `diff_preview.active`
    /// reach the reload path — makes the letter `d` untypeable while a
    /// preview is open. That state is ordinary, not exotic: `c` (stage
    /// hunk) returns focus to the composer without closing the preview, as
    /// do approval arrival and file-mutation progress events. Typing "done"
    /// would then yield "one" and yank focus to the transcript.
    #[test]
    fn d_stays_literal_text_in_the_composer_while_a_diff_preview_is_open() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.diff_preview.open_loading(PreviewId::new());
        assert!(
            store.state.diff_preview.active,
            "precondition: the preview is open"
        );

        for ch in "done".chars() {
            handle_key(&mut store, key(KeyCode::Char(ch)));
        }

        assert_eq!(
            store.state.composer, "done",
            "every typed letter must reach the composer, `d` included"
        );
        assert_eq!(
            store.state.focus,
            FocusPane::Composer,
            "typing must not yank focus out of the composer"
        );
    }

    /// Esc must CLOSE an open diff preview, not merely refocus. The only
    /// `diff_preview.close()` lives in `close_modal`, whose ladder returns
    /// early on any visible approval/question/detail pane — so when the diff
    /// is the sole active surface the keyboard can never reach it, and the
    /// `active` bit would stick for the rest of the session.
    #[test]
    fn esc_closes_an_open_diff_preview_and_returns_focus_to_the_composer() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Transcript;
        store.state.diff_preview.open_loading(PreviewId::new());
        assert!(store.state.diff_preview.active);

        handle_key(&mut store, key(KeyCode::Esc));

        assert!(
            !store.state.diff_preview.active,
            "Esc closes the diff surface, not just the focus"
        );
        assert_eq!(store.state.focus, FocusPane::Composer);
    }

    /// The Alt family is the counterpart to #485: because the plain keys must
    /// stay literal text in the composer, the composer would otherwise have no
    /// way to reach the diff surface at all. Alt+V toggles view mode with the
    /// preview open, from composer focus.
    #[test]
    fn alt_v_toggles_view_mode_from_composer_focus() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let session_id = store.state.sessions[0].id.clone();
        store
            .state
            .diff_preview
            .apply_result(diff_result_with_two_hunks(session_id));
        assert!(store.state.diff_preview.active);
        assert!(!store.state.diff_preview.side_by_side);

        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('v'), KeyModifiers::ALT),
        );

        assert!(matches!(action, KeyAction::Continue));
        assert!(
            store.state.diff_preview.side_by_side,
            "Alt+V must toggle side-by-side even with the composer focused"
        );
        assert_eq!(
            store.state.composer, "",
            "Alt+V must not leak a literal 'v' into the composer"
        );
    }

    /// Opening via the plain `d` path deliberately moves focus to Transcript so
    /// the plain keys become reachable. Alt+V must NOT do that — its whole
    /// purpose is working without leaving the composer, and yanking focus
    /// mid-typing would strand the draft.
    #[test]
    fn alt_v_opens_the_preview_without_stealing_composer_focus() {
        let preview_id = PreviewId::new();
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.sessions[0].tasks.push(TaskView {
            id: TaskId::new(),
            title: "diff".into(),
            state: TaskRuntimeState::Running,
            runtime_detail: Some(format!("preview_id={}", preview_id.0)),
            output_tail: String::new(),
            turn_id: None,
        });
        assert!(!store.state.diff_preview.active);

        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('v'), KeyModifiers::ALT),
        );

        let AppUiCommand::GetDiffPreview(params) = sent_command(action) else {
            panic!("Alt+V must fire the same GetDiffPreview RPC as the `d` path");
        };
        assert_eq!(params.preview_id, preview_id);
        assert!(store.state.diff_preview.active);
        assert_eq!(
            store.state.focus,
            FocusPane::Composer,
            "Alt+V must leave focus where it found it"
        );
    }

    #[test]
    fn alt_c_stages_the_selected_hunk_from_composer_focus() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let session_id = store.state.sessions[0].id.clone();
        store
            .state
            .diff_preview
            .apply_result(diff_result_with_two_hunks(session_id));

        handle_key(
            &mut store,
            modified_key(KeyCode::Char('c'), KeyModifiers::ALT),
        );

        assert!(
            store.state.composer.contains("src/lib.rs"),
            "Alt+C must stage the hunk into the composer, got: {:?}",
            store.state.composer
        );
    }

    #[test]
    fn alt_h_cycles_hunks_and_wraps_from_composer_focus() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let session_id = store.state.sessions[0].id.clone();
        store
            .state
            .diff_preview
            .apply_result(diff_result_with_two_hunks(session_id));
        assert_eq!(store.state.diff_preview.selected_hunk, 0);

        let alt_h = || modified_key(KeyCode::Char('h'), KeyModifiers::ALT);
        let mut walk = vec![store.state.diff_preview.selected_hunk];
        for _ in 0..4 {
            handle_key(&mut store, alt_h());
            walk.push(store.state.diff_preview.selected_hunk);
        }

        // Wrapping is what makes ONE key sufficient: with no "previous" bind,
        // every hunk must still be reachable by continuing forward.
        assert_eq!(
            walk,
            vec![0, 1, 0, 1, 0],
            "Alt+H must cycle, not stop at the last hunk"
        );
    }

    /// Alt+N is the peer-approval DENY bind. The diff-preview arms run BEFORE
    /// it, so binding hunk navigation to Alt+N would swallow "no" exactly when
    /// a preview is open — which is precisely when a reviewer is deciding.
    /// This pins that Alt+N is not claimed by the diff surface.
    #[test]
    fn alt_n_is_not_stolen_by_an_open_diff_preview() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let session_id = store.state.sessions[0].id.clone();
        store
            .state
            .diff_preview
            .apply_result(diff_result_with_two_hunks(session_id));
        assert!(store.state.diff_preview.active);
        let before = store.state.diff_preview.selected_hunk;

        handle_key(
            &mut store,
            modified_key(KeyCode::Char('n'), KeyModifiers::ALT),
        );

        assert_eq!(
            store.state.diff_preview.selected_hunk, before,
            "Alt+N must stay free for the peer-approval deny path"
        );
    }

    /// macOS Terminal.app only sends ALT when "Use Option as Meta key" is on;
    /// without it Option+V emits a bare `√` and the Alt binds are unreachable.
    /// Ctrl+V/X/N are the layout-independent twins (see `is_ctrl_char`) — the
    /// alternative, remapping the Option-produced chars, would steal `å`/`ç`
    /// from Nordic and French layouts, where they are ordinary letter keys.
    #[test]
    fn ctrl_v_toggles_view_mode_from_composer_focus() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let session_id = store.state.sessions[0].id.clone();
        store
            .state
            .diff_preview
            .apply_result(diff_result_with_two_hunks(session_id));
        assert!(!store.state.diff_preview.side_by_side);

        let action = handle_key(
            &mut store,
            modified_key(KeyCode::Char('v'), KeyModifiers::CONTROL),
        );

        assert!(matches!(action, KeyAction::Continue));
        assert!(
            store.state.diff_preview.side_by_side,
            "Ctrl+V must be the Alt+V twin"
        );
        assert_eq!(
            store.state.composer, "",
            "Ctrl+V must not leak a literal 'v' into the composer"
        );
    }

    #[test]
    fn ctrl_x_never_quotes_diff_from_composer_focus() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let session_id = store.state.sessions[0].id.clone();
        store
            .state
            .diff_preview
            .apply_result(diff_result_with_two_hunks(session_id));

        handle_key(
            &mut store,
            modified_key(KeyCode::Char('x'), KeyModifiers::CONTROL),
        );

        assert!(
            store.state.composer.is_empty(),
            "Ctrl+X must remain Send now, got: {:?}",
            store.state.composer
        );
    }

    #[test]
    fn changes_browser_lists_opens_quotes_and_returns_to_files() {
        let mut store = store_with_sessions(1);
        store.state.target = Some("ws://127.0.0.1:1".into());
        store.state.capabilities = Some(crate::menu::CapabilitySet::from_methods([
            "diff/workspace/get",
        ]));
        let session = store.state.sessions[0].id.clone();
        store.state.set_composer_text("/diff");
        let action = handle_key(&mut store, key(KeyCode::Enter));
        assert!(
            matches!(action, KeyAction::Send(_)),
            "{}",
            store.state.status
        );
        let command = sent_command(action);
        let AppUiCommand::GetWorkspaceDiff { request_id, .. } = command else {
            panic!("workspace read")
        };
        let mut result = diff_result_with_two_hunks(session);
        let mut second = result.preview.files[0].clone();
        second.path = "second.rs".into();
        result.preview.files.push(second);
        store.apply_client_event(ClientEvent::WorkspaceDiff { request_id, result });
        assert!(store.state.diff_preview.overlay_active());
        assert!(store.state.diff_preview.files_open);
        handle_key(&mut store, key(KeyCode::Down));
        assert_eq!(store.state.diff_preview.selected_file, 1);
        handle_key(&mut store, key(KeyCode::Enter));
        assert!(!store.state.diff_preview.files_open);
        handle_key(&mut store, key(KeyCode::Esc));
        assert!(store.state.diff_preview.files_open);
        handle_key(&mut store, key(KeyCode::Enter));
        handle_key(&mut store, key(KeyCode::Char('c')));
        assert!(store.state.composer.contains("second.rs"));
        assert!(store.state.pending_messages.is_empty());
        assert!(!store.state.diff_preview.overlay_active());
        assert_eq!(store.state.focus, FocusPane::Composer);
    }

    #[test]
    fn ctrl_n_cycles_hunks_and_wraps_from_composer_focus() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        let session_id = store.state.sessions[0].id.clone();
        store
            .state
            .diff_preview
            .apply_result(diff_result_with_two_hunks(session_id));

        let ctrl_n = || modified_key(KeyCode::Char('n'), KeyModifiers::CONTROL);
        let mut walk = vec![store.state.diff_preview.selected_hunk];
        for _ in 0..4 {
            handle_key(&mut store, ctrl_n());
            walk.push(store.state.diff_preview.selected_hunk);
        }

        assert_eq!(
            walk,
            vec![0, 1, 0, 1, 0],
            "Ctrl+N must cycle like Alt+H, not stop at the last hunk"
        );
    }

    /// The Ctrl twins are gated on the preview exactly like their Alt originals,
    /// so Ctrl+X/Ctrl+N stay free for the terminal otherwise.
    #[test]
    fn ctrl_hunk_keys_are_inert_when_no_preview_is_open() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        assert!(!store.state.diff_preview.active);

        for ch in ['x', 'n'] {
            handle_key(
                &mut store,
                modified_key(KeyCode::Char(ch), KeyModifiers::CONTROL),
            );
        }

        assert!(!store.state.diff_preview.active);
        assert_eq!(store.state.diff_preview.selected_hunk, 0);
    }

    /// Regression: a bare Option-produced char must reach the composer as
    /// literal text. `å` is a dedicated letter key on Nordic layouts and `ç` on
    /// French/Portuguese ones — remapping them to Alt binds made those letters
    /// untypable, on every platform and regardless of what produced them.
    #[test]
    fn option_produced_chars_stay_literal_composer_text() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;

        for ch in ['©', 'å', '∆', '˚', '√', 'ç'] {
            handle_key(&mut store, KeyEvent::from(KeyCode::Char(ch)));
        }

        assert_eq!(
            store.state.composer, "©å∆˚√ç",
            "unmodified chars must be composer text, never remapped to Alt binds"
        );
    }

    /// With no preview open, Alt+C/H must stay free rather than silently
    /// swallowing the keystroke.
    #[test]
    fn alt_hunk_keys_are_inert_when_no_preview_is_open() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        assert!(!store.state.diff_preview.active);

        for ch in ['c', 'h'] {
            handle_key(
                &mut store,
                modified_key(KeyCode::Char(ch), KeyModifiers::ALT),
            );
        }

        assert!(!store.state.diff_preview.active);
        assert_eq!(store.state.diff_preview.selected_hunk, 0);
    }

    #[test]
    fn diff_hunk_keys_select_and_stage_context() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Transcript;
        store
            .state
            .diff_preview
            .apply_result(crate::model::DiffPreviewGetResult {
                status: "ready".into(),
                source: "cache".into(),
                preview: crate::model::DiffPreview {
                    session_id: store.state.sessions[0].id.clone(),
                    preview_id: PreviewId::new(),
                    title: Some("Patch".into()),
                    files: vec![crate::model::DiffPreviewFile {
                        path: "src/lib.rs".into(),
                        old_path: None,
                        status: "modified".into(),
                        hunks: vec![
                            crate::model::DiffPreviewHunk {
                                header: "@@ -1 +1 @@".into(),
                                lines: vec![crate::model::DiffPreviewLine {
                                    kind: "removed".into(),
                                    content: "old".into(),
                                    old_line: Some(1),
                                    new_line: None,
                                }],
                            },
                            crate::model::DiffPreviewHunk {
                                header: "@@ -9 +9 @@".into(),
                                lines: vec![crate::model::DiffPreviewLine {
                                    kind: "added".into(),
                                    content: "new".into(),
                                    old_line: None,
                                    new_line: Some(9),
                                }],
                            },
                        ],
                    }],
                },
            });

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char(']'))),
            KeyAction::Continue
        ));
        assert_eq!(store.state.diff_preview.selected_hunk, 1);

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('c'))),
            KeyAction::Continue
        ));
        assert!(store.state.composer.contains("file: src/lib.rs"));
        assert!(store.state.composer.contains("@@ -9 +9 @@"));
        assert_eq!(store.state.focus, FocusPane::Composer);
    }

    fn diff_result_with_two_hunks(session_id: SessionKey) -> crate::model::DiffPreviewGetResult {
        crate::model::DiffPreviewGetResult {
            status: "ready".into(),
            source: "pending_store".into(),
            preview: crate::model::DiffPreview {
                session_id,
                preview_id: PreviewId::new(),
                title: Some("Patch".into()),
                files: vec![crate::model::DiffPreviewFile {
                    path: "src/lib.rs".into(),
                    old_path: None,
                    status: "modified".into(),
                    hunks: vec![
                        crate::model::DiffPreviewHunk {
                            header: "@@ -1 +1 @@".into(),
                            lines: vec![crate::model::DiffPreviewLine {
                                kind: "removed".into(),
                                content: "old".into(),
                                old_line: Some(1),
                                new_line: None,
                            }],
                        },
                        crate::model::DiffPreviewHunk {
                            header: "@@ -9 +9 @@".into(),
                            lines: vec![crate::model::DiffPreviewLine {
                                kind: "added".into(),
                                content: "new".into(),
                                old_line: None,
                                new_line: Some(9),
                            }],
                        },
                    ],
                }],
            },
        }
    }

    #[test]
    fn v_toggles_diff_view_round_trip_and_clamps_scroll_to_each_layout() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Transcript;
        let session_id = store.state.sessions[0].id.clone();
        store
            .state
            .diff_preview
            .apply_result(diff_result_with_two_hunks(session_id));
        store.state.diff_preview.scroll = 7;
        store.state.diff_preview.selected_hunk = 1;

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('v'))),
            KeyAction::Continue
        ));
        assert!(store.state.diff_preview.side_by_side);
        let side_by_side_max = app::diff_preview_overlay_max_scroll(
            &store.state,
            Palette::for_theme(store.state.theme),
        );
        assert_eq!(
            store.state.diff_preview.scroll,
            7.min(side_by_side_max),
            "toggle preserves a reachable position and clamps stale overscroll"
        );
        assert_eq!(
            store.state.diff_preview.selected_hunk, 1,
            "toggle must preserve hunk selection"
        );

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('v'))),
            KeyAction::Continue
        ));
        assert!(
            !store.state.diff_preview.side_by_side,
            "second press round-trips back to unified"
        );
        let unified_max = app::diff_preview_overlay_max_scroll(
            &store.state,
            Palette::for_theme(store.state.theme),
        );
        assert_eq!(
            store.state.diff_preview.scroll,
            7.min(side_by_side_max).min(unified_max)
        );
        assert_eq!(store.state.diff_preview.selected_hunk, 1);
    }

    #[test]
    fn v_toggle_disabled_when_terminal_too_narrow() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Transcript;
        let session_id = store.state.sessions[0].id.clone();
        store
            .state
            .diff_preview
            .apply_result(diff_result_with_two_hunks(session_id));
        store.state.last_terminal_width = 80;

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('v'))),
            KeyAction::Continue
        ));
        assert!(
            !store.state.diff_preview.side_by_side,
            "toggle is disabled below the side-by-side minimum width"
        );
    }

    #[test]
    fn v_types_into_composer_when_composer_focused() {
        let mut store = store_with_sessions(1);
        store.state.focus = FocusPane::Composer;
        store.state.diff_preview.open_loading(PreviewId::new());

        assert!(matches!(
            handle_key(&mut store, key(KeyCode::Char('v'))),
            KeyAction::Continue
        ));
        assert!(!store.state.diff_preview.side_by_side);
        assert_eq!(store.state.composer, "v");
    }

    #[test]
    fn inline_diff_preview_does_not_steal_pending_approval_keys() {
        let preview_id = PreviewId::new();
        let (mut store, approval_id) = store_with_visible_approval();
        store.state.diff_preview.open_loading(preview_id);

        let action = handle_key(&mut store, key(KeyCode::Char('y')));

        let AppUiCommand::RespondApproval(params) = sent_command(action) else {
            panic!("expected RespondApproval command");
        };
        assert_eq!(params.approval_id, approval_id);
        assert!(store.state.diff_preview.active);
    }

    #[test]
    fn hidden_approval_can_be_reopened_with_alt_a() {
        let (mut store, _) = store_with_visible_approval();
        store.close_modal();
        assert!(
            !store
                .state
                .approval
                .as_ref()
                .expect("approval pending")
                .visible
        );
        assert!(!store.state.approval_auto_open);

        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('a'), KeyModifiers::ALT)
            ),
            KeyAction::Continue
        ));

        assert!(
            store
                .state
                .approval
                .as_ref()
                .expect("approval pending")
                .visible
        );
        assert!(store.state.approval_auto_open);
        assert_eq!(store.state.focus, FocusPane::Composer);
    }

    /// Ctrl aliases for the Alt surface binds (macOS Option is not Alt unless
    /// the terminal is configured for it): Ctrl+R recovers like Alt+A.
    #[test]
    fn hidden_approval_can_be_reopened_with_ctrl_r() {
        let (mut store, _) = store_with_visible_approval();
        store.close_modal();
        assert!(
            !store
                .state
                .approval
                .as_ref()
                .expect("approval pending")
                .visible
        );

        assert!(matches!(
            handle_key(
                &mut store,
                modified_key(KeyCode::Char('r'), KeyModifiers::CONTROL)
            ),
            KeyAction::Continue
        ));

        assert!(
            store
                .state
                .approval
                .as_ref()
                .expect("approval pending")
                .visible
        );
    }

    #[test]
    fn approval_modal_keys_emit_request_session_and_denial_scopes() {
        let (mut store, approval_id) = store_with_visible_approval();

        let action = handle_key(&mut store, key(KeyCode::Char('y')));

        let AppUiCommand::RespondApproval(params) = sent_command(action) else {
            panic!("expected RespondApproval command");
        };
        assert_eq!(params.approval_id, approval_id);
        assert_eq!(params.decision, ApprovalDecision::Approve);
        assert_eq!(
            params.approval_scope.as_deref(),
            Some(approval_scopes::REQUEST)
        );

        let (mut store, approval_id) = store_with_visible_approval();
        let action = handle_key(&mut store, key(KeyCode::Char('s')));

        let AppUiCommand::RespondApproval(params) = sent_command(action) else {
            panic!("expected RespondApproval command");
        };
        assert_eq!(params.approval_id, approval_id);
        assert_eq!(params.decision, ApprovalDecision::Approve);
        assert_eq!(
            params.approval_scope.as_deref(),
            Some(approval_scopes::SESSION)
        );

        let (mut store, approval_id) = store_with_visible_approval();
        let action = handle_key(&mut store, key(KeyCode::Char('n')));

        let AppUiCommand::RespondApproval(params) = sent_command(action) else {
            panic!("expected RespondApproval command");
        };
        assert_eq!(params.approval_id, approval_id);
        assert_eq!(params.decision, ApprovalDecision::Deny);
        assert_eq!(
            params.approval_scope.as_deref(),
            Some(approval_scopes::REQUEST)
        );
    }

    #[test]
    fn mouse_move_and_key_release_do_not_trigger_redraws() {
        use crossterm::event::{KeyEventKind, KeyEventState, MouseEvent};
        let moved = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        assert!(!terminal_event_needs_redraw(&moved));

        let release = Event::Key(KeyEvent {
            code: KeyCode::Char('a'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        });
        assert!(!terminal_event_needs_redraw(&release));

        let repeat = Event::Key(KeyEvent {
            code: KeyCode::Down,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Repeat,
            state: KeyEventState::NONE,
        });
        assert!(terminal_event_needs_redraw(&repeat));

        let wheel = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        assert!(terminal_event_needs_redraw(&wheel));
    }

    #[test]
    fn m3_grapheme_cursor_sticky_col_undo_redo_and_kill_ring() {
        let mut store = Store::from_snapshot(
            crate::transport::MockAppUiBackend::default()
                .bootstrap()
                .unwrap(),
        );
        store.state.insert_composer_text("a👨‍👩‍👧‍👦b\nxy\n12345");
        // Move cursor left across a multi-codepoint ZWJ emoji grapheme
        store.state.composer_cursor = Some("a👨‍👩‍👧‍👦b".len());
        store.state.move_composer_cursor_left(); // before 'b'
        assert_eq!(store.state.composer_cursor_index(), "a👨‍👩‍👧‍👦".len());
        store.state.move_composer_cursor_left(); // before whole ZWJ emoji grapheme!
        assert_eq!(store.state.composer_cursor_index(), 1);
        store.state.delete_composer_next_char(); // deletes whole ZWJ emoji in 1 stroke
        assert!(store.state.composer.starts_with("ab\n"));
        assert!(store.state.undo_composer());
        assert!(store.state.composer.starts_with("a👨‍👩‍👧‍👦b\n"));
        assert!(store.state.redo_composer());
        assert!(store.state.composer.starts_with("ab\n"));

        // Kill to line end + yank kill ring
        store.state.set_composer_text("hello world");
        store.state.composer_cursor = Some(5);
        store.state.kill_composer_to_line_end();
        assert_eq!(store.state.composer, "hello");
        assert!(store.state.yank_composer_kill_ring());
        assert_eq!(store.state.composer, "hello world");
    }

    #[test]
    fn m3_leader_chord_palette_search_history_and_diff_pan() {
        let mut store = Store::from_snapshot(
            crate::transport::MockAppUiBackend::default()
                .bootstrap()
                .unwrap(),
        );
        store
            .state
            .composer_history
            .record("cargo test --workspace");
        store.state.composer_history.record("git status -sb");

        // Ctrl+X with empty queue arms leader chord; then `p` opens Command Palette
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        );
        assert!(store.state.leader_pending_since.is_some());
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
        );
        assert!(store.state.leader_pending_since.is_none());
        assert_eq!(
            store
                .state
                .menu_stack
                .active()
                .map(|frame| frame.id.as_str()),
            Some(crate::menu::registry::MENU_COMMAND_PALETTE)
        );
        store.close_all_menus();

        // Ctrl+R with no hidden modal opens reverse history search
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        );
        assert!(store.state.history_search.active);
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
        );
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE),
        );
        assert!(!store.state.history_search.matches.is_empty());
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(!store.state.history_search.active);
        assert_eq!(store.state.composer, "cargo test --workspace");

        // FocusGained / FocusLost tracks terminal_focused
        let _ = handle_terminal_event(&mut store, Event::FocusLost);
        assert!(!store.state.terminal_focused);
        let _ = handle_terminal_event(&mut store, Event::FocusGained);
        assert!(store.state.terminal_focused);

        // Diff horizontal scroll
        store.state.diff_preview.scroll_right(16);
        assert_eq!(store.state.diff_preview.scroll_x, 16);
        store.state.diff_preview.scroll_left(8);
        assert_eq!(store.state.diff_preview.scroll_x, 8);
    }

    #[test]
    fn m3_codex_remediation_palette_search_paste_keymap_and_undo() {
        // 1. [P1] Command palette with nonempty draft preserves draft & filters palette.
        let mut store = Store::from_snapshot(
            crate::transport::MockAppUiBackend::default()
                .bootstrap()
                .unwrap(),
        );
        store.state.set_composer_text("keep my draft");
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        );
        assert!(command_palette_menu_active(&store));
        assert!(!menu_composer_edit_active(&store));
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE),
        );
        assert_eq!(store.state.composer, "keep my draft");
        let _ = handle_key(&mut store, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(store.state.composer, "keep my draft");

        // 2. [P1] Idle viewport reserves rows for active history/transcript search + [P2] scrolled selection window.
        for i in 0..8 {
            store
                .state
                .composer_history
                .record(&format!("cmd-entry-{i}"));
        }
        store.open_history_search();
        assert!(crate::app::live_ui_height(&store.state, 80, 24) >= 8);
        assert_eq!(store.state.history_search.matches.len(), 8);
        for _ in 0..7 {
            store.state.history_search.select_next();
        }
        assert_eq!(store.state.history_search.selected, 7);
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        let palette = Palette::for_theme(crate::cli::ThemeName::Codex);
        term.draw(|f| crate::app::render_viewport(f, &store.state, palette))
            .unwrap();
        let rendered: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        let expected_selected = store.state.history_search.selected_entry().unwrap();
        assert!(
            rendered.contains(expected_selected),
            "expected selected 8th history entry `{expected_selected}` to scroll into view"
        );

        // 3. [P2] Paste routes to active history search, not the composer.
        let _ = handle_paste(&mut store, "entry-3");
        assert_eq!(store.state.history_search.query, "entry-3");
        assert_eq!(store.state.composer, "keep my draft");

        // 4. [P2] Visible modal takes keyboard priority over active search.
        store.state.task_output.active = true;
        let q_before = store.state.history_search.query.clone();
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
        );
        assert_eq!(
            store.state.history_search.query, q_before,
            "visible modal must intercept keys ahead of hidden search"
        );
        store.state.task_output.active = false;
        store.cancel_history_search();

        // 5. [P2] Direct custom keymap.toml override works in handle_key.
        store.state.keymap = crate::keymap_config::KeymapConfig::from_toml_str(
            "[bindings]\ncommand_palette = \"ctrl+k\"\n",
        );
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        );
        assert!(command_palette_menu_active(&store));
        store.close_all_menus();

        // 6. [P2] `@file#L10-20` preserves `#` delimiter in inserted text.
        store.state.file_picker = Some(crate::file_picker::FilePickerState {
            root: ".".into(),
            files: vec!["src/main.rs".into()],
            truncated: false,
        });
        store.open_menu(crate::menu::MenuId::from(
            crate::menu::registry::MENU_FILE_PICKER,
        ));
        for ch in "main#L10-20".chars() {
            let _ = handle_key(
                &mut store,
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            );
        }
        let Some(crate::menu::MenuBuildResult::Ready(spec)) = store.state.active_menu.as_ref()
        else {
            panic!("expected ready file picker menu");
        };
        assert_eq!(spec.items.len(), 1);
        assert!(
            matches!(
                &spec.items[0].action,
                crate::menu::MenuAction::Local(crate::menu::LocalAction::InsertComposerText(text))
                    if text == "src/main.rs#L10-20 "
            ),
            "unexpected action: {:?}",
            spec.items[0].action
        );
        store.close_all_menus();
        store.state.file_picker = None;

        // 7. [P2] Collapsed paste deletion records undo snapshot & session switch isolates undo.
        store.state.set_composer_text("");
        store.state.composer_undo.clear();
        let big_paste = "line1\nline2\nline3\nline4\nline5\n";
        store.state.insert_pasted_text(big_paste);
        store.state.delete_composer_prev_char();
        assert!(store.state.composer.is_empty());
        assert!(store.state.undo_composer());
        assert_eq!(store.state.composer, big_paste);

        let mut second_session = store.state.sessions[0].clone();
        second_session.id = SessionKey::new("tui", "s-second");
        second_session.title = "second".into();
        second_session.messages.clear();
        store.state.sessions.push(second_session);
        store.state.set_composer_text("session-a-draft");
        store.state.insert_composer_text("-edit");
        store.switch_selected_session_locally(1);
        assert!(
            !store.state.undo_composer(),
            "session B must not undo session A edits"
        );

        // 8. [P2] Side-by-side diff pans cell content BEFORE truncation.
        let long_old = format!("{}OLD_TAIL_MARKER", "a".repeat(80));
        let long_new = format!("{}NEW_TAIL_MARKER", "b".repeat(80));
        let hunk_lines = vec![
            crate::model::DiffPreviewLine {
                kind: "removed".into(),
                old_line: Some(1),
                new_line: None,
                content: long_old,
            },
            crate::model::DiffPreviewLine {
                kind: "added".into(),
                old_line: None,
                new_line: Some(1),
                content: long_new,
            },
        ];
        let mut panned_lines = Vec::new();
        crate::app::push_diff_hunk_body_scrolled(
            &mut panned_lines,
            palette,
            &hunk_lines,
            true,
            100,
            None,
            crate::app::DiffRowFit::Clip,
            70,
        );
        let row_text: String = panned_lines[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(row_text.contains("OLD_TAIL_MARKER"), "row={row_text}");
        assert!(row_text.contains("NEW_TAIL_MARKER"), "row={row_text}");
    }

    #[test]
    fn m4_coding_mode_redo_fork_and_custom_commands() {
        let mut store = Store::from_snapshot(
            crate::transport::MockAppUiBackend::default()
                .bootstrap()
                .unwrap(),
        );
        assert_eq!(store.state.coding_mode, crate::model::CodingMode::Build);

        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        );
        assert_eq!(store.state.coding_mode, crate::model::CodingMode::Plan);
        store.state.set_composer_text("Design caching layer");
        let cmd = store.compose_command().expect("expected SubmitPrompt");
        match cmd {
            AppUiCommand::SubmitPrompt(params) => {
                let first = match &params.input[0] {
                    octos_ui_protocol::ui_protocol::InputItem::Text { text } => text.as_str(),
                    _ => "",
                };
                assert!(first.contains("PLAN MODE"));
                assert!(first.contains("Design caching layer"));
            }
            other => panic!("expected SubmitPrompt, got {other:?}"),
        }

        store.state.set_composer_text("/mode review");
        let _ = store.compose_command();
        assert_eq!(store.state.coding_mode, crate::model::CodingMode::Review);

        store.state.workspace_diagnostics = Some(crate::lsp_diag::WorkspaceDiagnostics {
            tool: "cargo check".into(),
            errors: 2,
            warnings: 1,
            items: vec![],
            scan_error: None,
            scanned_at: Instant::now(),
        });
        let backend = ratatui::backend::TestBackend::new(140, 24);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        let palette = Palette::for_theme(crate::cli::ThemeName::Codex);
        term.draw(|f| crate::app::render_viewport(f, &store.state, palette))
            .unwrap();
        let rendered: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            rendered.contains("[REVIEW]"),
            "missing [REVIEW] in status bar"
        );
        assert!(
            rendered.contains("[diag: 2E/1W]"),
            "missing [diag: 2E/1W] in status bar"
        );

        // Enable connected protocol runtime for protocol-mutating commands (/fork, /redo)
        store.state.target = Some("ws://127.0.0.1:8765/ui".into());
        store.state.set_composer_text("/fork my-branch");
        let fork_cmd = store.compose_command();
        assert!(
            matches!(
                fork_cmd,
                Some(AppUiCommand::SessionFork(ref p)) if p.new_chat_id == "my-branch"
            ),
            "expected SessionFork, got {fork_cmd:?}"
        );

        let active_sid = store.active_session().unwrap().id.clone();
        store
            .state
            .snapshot_redo_by_session
            .entry(active_sid)
            .or_default()
            .push("snap-42".into());
        store.state.set_composer_text("/redo");
        let redo_cmd = store.compose_command();
        assert!(
            matches!(
                redo_cmd,
                Some(AppUiCommand::SnapshotRestore(ref p)) if p.snapshot_id == "snap-42"
            ),
            "expected SnapshotRestore for snap-42, got {redo_cmd:?}"
        );

        store.state.set_composer_text("/diagnostics");
        let _ = store.compose_command();
        assert!(store.state.pending_diagnostics_scan);
    }

    #[test]
    fn m4_codex_remediation_redo_pre_restore_per_session_failure_preservation_and_fork_decode() {
        let mut backend = crate::transport::MockAppUiBackend::default();
        let snapshot = backend.bootstrap().unwrap();
        let mut store = Store::from_snapshot(snapshot);
        store.state.target = Some("ws://127.0.0.1:8765/ui".into());
        let session_a = store.active_session().unwrap().id.clone();
        let session_b = store.state.sessions[1].id.clone();
        assert_ne!(session_a, session_b);

        // Simulate initial snapshot list on session A.
        store.state.snapshots_state = Some(crate::model::SnapshotListResult {
            session_id: Some(session_a.clone()),
            enabled: true,
            available: true,
            snapshots: vec![crate::model::SnapshotInfoView {
                id: "snap-old".into(),
                label: "pre-turn".into(),
                timestamp_unix: 100,
            }],
            restored: None,
        });

        // User triggers undo via menu action -> pending restore recorded, redo stack still empty!
        let _ = store.dispatch_menu_action(crate::menu::MenuAction::SendAppUi(Box::new(
            AppUiCommand::SnapshotRestore(crate::model::SnapshotRestoreParams {
                session_id: session_a.clone(),
                snapshot_id: "snap-old".into(),
            }),
        )));
        assert!(
            store
                .state
                .snapshot_redo_by_session
                .get(&session_a)
                .is_none_or(|v| v.is_empty()),
            "redo entry must NOT be recorded before server confirms restore with pre-restore snapshot"
        );

        // Server responds with restored="snap-old" and new "pre-restore" snapshot -> captured as redo target!
        let _ = store.apply_client_event(crate::client_event::ClientEvent::SnapshotList(
            crate::client_event::SnapshotListClientEvent {
                message: "Restored snap-old".into(),
                result: crate::model::SnapshotListResult {
                    session_id: Some(session_a.clone()),
                    enabled: true,
                    available: true,
                    snapshots: vec![
                        crate::model::SnapshotInfoView {
                            id: "snap-pre-restore-1".into(),
                            label: "pre-restore".into(),
                            timestamp_unix: 200,
                        },
                        crate::model::SnapshotInfoView {
                            id: "snap-old".into(),
                            label: "pre-turn".into(),
                            timestamp_unix: 100,
                        },
                    ],
                    restored: Some("snap-old".into()),
                },
            },
        ));
        assert_eq!(
            store.state.snapshot_redo_by_session.get(&session_a),
            Some(&vec!["snap-pre-restore-1".to_string()])
        );

        // Switching to session B must NOT expose session A's redo entry!
        store.switch_selected_session_locally(1);
        store.state.set_composer_text("/redo");
        assert!(
            store.compose_command().is_none(),
            "session B must not redo session A's snapshot"
        );

        // Switch back to session A -> /redo dispatches restore WITHOUT popping prematurely!
        store.switch_selected_session_locally(0);
        store.state.set_composer_text("/redo");
        let redo_cmd = store.compose_command();
        assert!(matches!(
            redo_cmd,
            Some(AppUiCommand::SnapshotRestore(ref p))
                if p.session_id == session_a && p.snapshot_id == "snap-pre-restore-1"
        ));
        assert_eq!(
            store.state.snapshot_redo_by_session.get(&session_a),
            Some(&vec!["snap-pre-restore-1".to_string()]),
            "redo entry must stay intact while restore is in flight"
        );

        // Server rejects restore (e.g. turn running / files edited) -> redo entry preserved!
        let _ = store.apply_client_event(crate::client_event::ClientEvent::RpcError(
            crate::client_event::RpcErrorClientEvent {
                code: "invalid_params".into(),
                message: "cannot restore while turn is running".into(),
                method: crate::model::APPUI_METHOD_SNAPSHOT_RESTORE.into(),
                request_id: Some("req-1".into()),
                session_id: None,
            },
        ));
        assert_eq!(
            store.state.snapshot_redo_by_session.get(&session_a),
            Some(&vec!["snap-pre-restore-1".to_string()]),
            "failed redo must preserve redo entry for retry"
        );

        // Retry /redo and confirm restore succeeds -> NOW redo entry is popped!
        store.state.set_composer_text("/redo");
        let _ = store.compose_command();
        let _ = store.apply_client_event(crate::client_event::ClientEvent::SnapshotList(
            crate::client_event::SnapshotListClientEvent {
                message: "Restored snap-pre-restore-1".into(),
                result: crate::model::SnapshotListResult {
                    session_id: Some(session_a.clone()),
                    enabled: true,
                    available: true,
                    snapshots: vec![],
                    restored: Some("snap-pre-restore-1".into()),
                },
            },
        ));
        assert!(
            store
                .state
                .snapshot_redo_by_session
                .get(&session_a)
                .is_none_or(|v| v.is_empty()),
            "confirmed redo restore must pop redo entry"
        );

        // ClientEvent::SessionFork must emit OpenSession for the newly forked branch.
        let forked_id = octos_core::SessionKey::new("local", "forked-branch");
        let open_cmd = store.apply_client_event(crate::client_event::ClientEvent::SessionFork(
            octos_ui_protocol::ui_protocol::SessionForkResult {
                new_session_id: forked_id.clone(),
                parent_session_id: session_a.clone(),
                copied_messages: 3,
            },
        ));
        assert!(matches!(
            open_cmd,
            Some(AppUiCommand::OpenSession(ref p)) if p.session_id == forked_id
        ));

        // CodingMode prefix MUST apply before queue_only (Tab) staging while a turn is active.
        store.state.coding_mode = crate::model::CodingMode::Plan;
        store.state.set_run_state_in_progress();
        store.state.set_composer_text("refactor parser");
        assert!(store.queue_composer_command().is_none());
        assert!(
            store
                .state
                .pending_messages
                .last()
                .is_some_and(|m| m.contains("[PLAN MODE") && m.contains("refactor parser")),
            "Tab-staged prompt in Plan mode must preserve read-only Plan prefix"
        );

        // `--cwd` (`launch_cwd`) must be used by /init and custom command resolution.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
        let cmd_dir = dir.path().join(".octos/commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();
        std::fs::write(cmd_dir.join("ping.md"), "Run ping on $ARGUMENTS").unwrap();
        store.state.workspace.root.clear();
        store.state.launch_cwd = Some(dir.path().to_path_buf());
        store.state.coding_mode = crate::model::CodingMode::Build;
        store.state.run_state = crate::model::SessionRunState::Idle;

        store.state.set_composer_text("/init");
        let _ = store.compose_command();
        assert!(
            dir.path().join("AGENTS.md").is_file(),
            "/init must write AGENTS.md into launch_cwd, not process cwd"
        );

        store.state.set_composer_text("/ping target-module");
        let custom_cmd = store.compose_command();
        assert!(
            matches!(custom_cmd, Some(AppUiCommand::SubmitPrompt(_))),
            "custom command in launch_cwd/.octos/commands must resolve and submit"
        );
    }

    #[test]
    fn m5_swarm_cockpit_artifacts_workflows_schedule_and_oasp_telemetry_end_to_end() {
        let mut backend = crate::transport::MockAppUiBackend::default();
        let snapshot = backend.bootstrap().unwrap();
        let mut store = Store::from_snapshot(snapshot);
        store.state.target = Some("ws://127.0.0.1:8765/ui".into());
        let active_sid = store.active_session().unwrap().id.clone();

        store
            .state
            .oasp_telemetry
            .entry(active_sid.clone())
            .or_default()
            .record_envelope_usage(&octos_ui_protocol::ui_protocol::EnvelopeTokenUsage {
                input_tokens: 1_000,
                output_tokens: 300,
                reasoning_tokens: 500,
                cache_read_tokens: 8_000,
                cache_write_tokens: 1_000,
            });
        store
            .state
            .oasp_telemetry
            .get_mut(&active_sid)
            .unwrap()
            .discovered_context_window = Some(1_048_576);

        store.state.set_session_plan(
            &active_sid,
            Some(octos_ui_protocol::ui_protocol::UiPlanRecord {
                items: vec![
                    octos_ui_protocol::ui_protocol::UiPlanItem {
                        id: "1".into(),
                        title: "Audit architecture".into(),
                        status: octos_ui_protocol::ui_protocol::PlanItemStatus::Completed,
                        priority: None,
                    },
                    octos_ui_protocol::ui_protocol::UiPlanItem {
                        id: "2".into(),
                        title: "Ship Swarm Cockpit".into(),
                        status: octos_ui_protocol::ui_protocol::PlanItemStatus::InProgress,
                        priority: None,
                    },
                ],
                title: Some("M5 Delivery".into()),
                updated_at_ms: chrono::Utc::now().timestamp_millis(),
            }),
            None,
        );

        let tb = ratatui::backend::TestBackend::new(160, 28);
        let mut term = ratatui::Terminal::new(tb).unwrap();
        let palette = Palette::for_theme(crate::cli::ThemeName::Codex);
        term.draw(|f| crate::app::render_viewport(f, &store.state, palette))
            .unwrap();
        let status_buf: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            status_buf.contains("[KV: 80% L1]"),
            "missing OASP KV cache badge in status bar"
        );
        assert!(
            status_buf.contains("[plan 1/2"),
            "missing plan HUD badge in status bar"
        );

        store.state.set_composer_text("/plan hud");
        let _ = store.compose_command();
        assert!(store.state.plan_hud_collapsed);

        store.state.set_composer_text("/plan migrate auth layer");
        let plan_cmd = store.compose_command();
        assert_eq!(store.state.coding_mode, crate::model::CodingMode::Plan);
        assert!(matches!(plan_cmd, Some(AppUiCommand::SubmitPrompt(_))));

        store.state.coding_mode = crate::model::CodingMode::Build;
        store.state.run_state = crate::model::SessionRunState::Idle;
        store.state.set_composer_text("/grill-me new cache");
        assert!(matches!(
            store.compose_command(),
            Some(AppUiCommand::SubmitPrompt(_))
        ));

        store.state.run_state = crate::model::SessionRunState::Idle;
        store.state.set_composer_text("/boost fix race condition");
        assert!(matches!(
            store.compose_command(),
            Some(AppUiCommand::SubmitPrompt(_))
        ));

        store
            .state
            .set_composer_text("/schedule cron \"*/5 * * * *\" verify build");
        assert!(matches!(
            store.compose_command(),
            Some(AppUiCommand::CronCreate(_))
        ));

        store
            .state
            .set_composer_text("/schedule watch tests --every 30 -- cargo test");
        assert!(matches!(
            store.compose_command(),
            Some(AppUiCommand::MonitorCreate(_))
        ));

        store.state.capabilities = Some(crate::menu::CapabilitySet::from_methods_and_features(
            [
                octos_ui_protocol::ui_protocol::methods::SESSION_GOAL_GET,
                octos_ui_protocol::ui_protocol::methods::SESSION_GOAL_OPERATOR_TRANSITION,
            ],
            [crate::model::APPUI_FEATURE_CODING_AUTONOMY_V1],
        ));
        store
            .state
            .set_composer_text("/goal operator reopen operator re-opened");
        assert!(matches!(
            store.compose_command(),
            Some(AppUiCommand::GoalOperatorTransition(_))
        ));

        store.state.set_composer_text("/swarm");
        let _ = store.compose_command();
        assert!(store.state.swarm_cockpit.active);
        assert!(modal_owns_keyboard(&store));
        assert!(crate::app::wants_fullscreen_overlay(&store.state));

        term.draw(|f| crate::app::render(f, &store.state, palette))
            .unwrap();
        let cockpit_buf: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(cockpit_buf.contains("SWARM COCKPIT"));

        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
        );
        assert_eq!(
            store.state.swarm_cockpit.tab,
            crate::swarm_cockpit::SwarmCockpitTab::Board
        );
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE),
        );
        assert_eq!(
            store.state.swarm_cockpit.tab,
            crate::swarm_cockpit::SwarmCockpitTab::Worktrees
        );
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
        );
        let _ = handle_key(&mut store, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!store.state.swarm_cockpit.active);

        let dir = tempfile::tempdir().unwrap();
        let art_dir = dir.path().join(".octos/artifacts");
        std::fs::create_dir_all(&art_dir).unwrap();
        std::fs::write(
            art_dir.join("walkthrough.md"),
            "# Walkthrough\n\n```mermaid\nflowchart LR\nClient --> Server\n```\n",
        )
        .unwrap();
        store.state.workspace.root.clear();
        store.state.launch_cwd = Some(dir.path().to_path_buf());

        store.state.set_composer_text("/artifact");
        let _ = store.compose_command();
        assert!(store.state.artifact_picker.active);
        assert!(modal_owns_keyboard(&store));

        // Navigate down to `walkthrough.md` (marking it [REVIEWED] along the way).
        let max_steps = store.state.artifact_picker.entries.len();
        for _ in 0..max_steps {
            if store
                .state
                .artifact_picker
                .selected_entry()
                .is_some_and(|e| e.title == "walkthrough.md")
            {
                break;
            }
            let _ = handle_key(&mut store, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        assert_eq!(
            store
                .state
                .artifact_picker
                .selected_entry()
                .map(|e| e.title.as_str()),
            Some("walkthrough.md")
        );

        term.draw(|f| crate::app::render(f, &store.state, palette))
            .unwrap();
        let art_buf: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(art_buf.contains("walkthrough.md"));
        assert!(art_buf.contains("[Client]"));

        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
        );
        assert!(store.state.artifact_picker.pending_open_in_editor.is_some());
        let _ = handle_key(&mut store, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!store.state.artifact_picker.active);
    }

    #[test]
    fn m5_codex_remediation_swarm_prepare_steer_bg_approval_precedence_schedule_and_reload() {
        let mut backend = crate::transport::MockAppUiBackend::default();
        let snapshot = backend.bootstrap().unwrap();
        let mut store = Store::from_snapshot(snapshot);
        store.state.target = Some("ws://127.0.0.1:8765/ui".into());
        store.state.capabilities = Some(crate::menu::CapabilitySet::from_methods_and_features(
            [
                crate::model::APPUI_METHOD_PEER_PREPARE,
                octos_ui_protocol::ui_protocol::methods::SESSION_GOAL_GET,
                octos_ui_protocol::ui_protocol::methods::SESSION_GOAL_OPERATOR_TRANSITION,
            ],
            [crate::model::APPUI_FEATURE_CODING_AUTONOMY_V1],
        ));

        // 1. `/swarm shard1 | shard2` MUST populate `pending_peer_prepare` so workers start!
        store
            .state
            .set_composer_text("/swarm audit auth | fix tests");
        let prep_cmd = store.compose_command();
        assert!(matches!(prep_cmd, Some(AppUiCommand::PeerPrepare(_))));
        assert!(
            store.state.pending_peer_prepare.is_some(),
            "/swarm must register pending_peer_prepare"
        );

        // 2. `/goal operator pause` is rejected (only reopen | archive accepted by pinned backend).
        store.state.set_composer_text("/goal operator pause nope");
        assert!(store.compose_command().is_none());
        assert!(store.state.status.contains("reopen"));

        // 3. CronList and MonitorList populate readable `artifact_detail` view!
        let _ = store.apply_client_event(crate::client_event::ClientEvent::CronList(
            octos_ui_protocol::ui_protocol::CronListResult {
                folder_trigger_supported: false,
                jobs: serde_json::json!([
                    { "id": "job-42", "enabled": true, "schedule": "*/5 * * * *", "message": "check ci" }
                ]),
                count: 1,
                gateway_running: true,
                truncated: false,
            },
        ));
        assert!(store.state.artifact_detail.active);
        assert!(store.state.artifact_detail.content.contains("job-42"));
        store.state.artifact_detail.close();

        // 4. Background worker stashed approval shows in cockpit and answers via `y`!
        let bg_sid = store.state.sessions[1].id.clone();
        store.state.pending_session_approvals.insert(
            bg_sid.clone(),
            crate::model::ApprovalModalState {
                session_id: bg_sid.clone(),
                approval_id: octos_ui_protocol::ui_protocol::ApprovalId::new(),
                turn_id: octos_ui_protocol::ui_protocol::TurnId::new(),
                tool_name: "shell".into(),
                title: "Run cargo test".into(),
                body: "Background worker requests shell exec".into(),
                approval_kind: None,
                risk: None,
                typed_details: None,
                render_hints: None,
                visible: true,
            },
        );
        // Mark background worker as live-running to also test TurnSteer!
        store.state.sessions[1].live_reply = Some(octos_ui_protocol::app_ui::AppUiLiveReply {
            turn_id: octos_ui_protocol::ui_protocol::TurnId::new(),
            text: "working...".into(),
        });

        store.open_swarm_cockpit();
        let workers = crate::swarm_cockpit::collect_swarm_workers(&store.state);
        assert!(
            workers
                .iter()
                .any(|w| w.session_id == bg_sid && w.has_pending_decision),
            "background stashed approval must appear on Swarm Cockpit worker row"
        );
        // Select background worker (index 1) and press `y` -> emits RespondApproval for bg_sid!
        store.state.swarm_cockpit.selected_worker = 1;
        let appr_act = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        );
        assert!(
            matches!(appr_act, KeyAction::Send(ref cmd) if matches!(cmd.as_ref(), AppUiCommand::RespondApproval(p) if p.session_id == bg_sid)),
            "pressing y in cockpit must answer background worker's stashed approval"
        );

        // Press `s` on live-running worker -> must emit TurnSteer (not SubmitPrompt)!
        let _ = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
        );
        for ch in "focus on auth".chars() {
            let _ = handle_key(
                &mut store,
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            );
        }
        let steer_act = handle_key(
            &mut store,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(
            matches!(steer_act, KeyAction::Send(ref cmd) if matches!(cmd.as_ref(), AppUiCommand::TurnSteer(p) if p.session_id == bg_sid)),
            "steering a live-running worker must dispatch TurnSteer, not SubmitPrompt"
        );

        // 5. Incoming foreground decision takes precedence over open Swarm Cockpit!
        store.state.approval = Some(crate::model::ApprovalModalState {
            session_id: store.active_session().unwrap().id.clone(),
            approval_id: octos_ui_protocol::ui_protocol::ApprovalId::new(),
            turn_id: octos_ui_protocol::ui_protocol::TurnId::new(),
            tool_name: "shell".into(),
            title: "Foreground approval".into(),
            body: "Urgent decision".into(),
            approval_kind: None,
            risk: None,
            typed_details: None,
            render_hints: None,
            visible: true,
        });
        assert!(store.show_pending_approval());
        assert!(
            !store.state.swarm_cockpit.active,
            "reveal_pending_decision must close Swarm Cockpit so decision is visible"
        );

        // 6. Artifact reload after external editor edit updates cached body in place!
        let dir = tempfile::tempdir().unwrap();
        let art_dir = dir.path().join(".octos/artifacts");
        std::fs::create_dir_all(&art_dir).unwrap();
        let file = art_dir.join("notes.md");
        std::fs::write(&file, "before edit").unwrap();
        store.state.workspace.root.clear();
        store.state.launch_cwd = Some(dir.path().to_path_buf());
        store.open_artifact_picker();
        std::fs::write(&file, "after edit from $EDITOR").unwrap();
        assert!(store.state.artifact_picker.reload_edited_path(&file));
        assert!(
            store
                .state
                .artifact_picker
                .entries
                .iter()
                .any(|e| e.file_path.as_deref() == Some(file.as_path())
                    && e.body == "after edit from $EDITOR")
        );
    }
}
