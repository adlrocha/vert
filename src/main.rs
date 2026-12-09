//! vert: a terminal UI to understand what your agents are building.
//!
//! This binary is thin glue: terminal setup, the input thread, the event
//! loop and the external editor, plus handing `vert check` and `vert arch`
//! to [`vert::arch::cli::run`] before any of that. State lives in
//! [`vert::app`] and I/O in [`vert::jobs`].

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use clap::Parser;
use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use ratatui::DefaultTerminal;
use vert::app::{App, Effect, Msg, WatchStatus};
use vert::config::Config;
use vert::{age, editor, git, jobs, ui, watch};

/// Input poll interval; also drives spinners and relative times.
const TICK: Duration = Duration::from_millis(120);
/// How long to wait for the input thread to park before launching an editor.
const PARK_TIMEOUT: Duration = Duration::from_millis(500);

fn main() -> ExitCode {
    let config = Config::parse();
    if let Some(code) = vert::arch::cli::run(&config) {
        return code;
    }
    match run(&config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vert: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Pauses the input thread so a child process can own the terminal.
#[derive(Default)]
struct InputGate {
    paused: AtomicBool,
    parked: AtomicBool,
}

struct Runtime {
    jobs: jobs::Context,
    tx: Sender<Msg>,
    gate: Arc<InputGate>,
}

impl Runtime {
    /// Runs a background effect on a worker thread, sending its message back.
    fn spawn(&self, effect: Effect) {
        jobs::begin(&effect, &self.jobs);
        let (ctx, tx) = (self.jobs.clone(), self.tx.clone());
        thread::spawn(move || {
            if let Some(msg) = jobs::run(effect, &ctx) {
                // The receiver only disappears when vert is exiting.
                let _ = tx.send(msg);
            }
        });
    }
}

fn run(config: &Config) -> Result<()> {
    let labeler = config.labeler().context("invalid label thresholds")?;
    let start = config.start().map_err(anyhow::Error::msg)?;
    let repo = git::open(config.repo_path())?;
    let workdir = git::workdir(&repo)?;
    let info = git::info(&repo);
    let layout = watch::Layout::of(&repo)?;
    drop(repo);

    let (tx, rx) = mpsc::channel();
    let (mut app, mut effects) = App::new(
        info,
        usize::from(config.module_depth),
        config.max_highlight_lines,
        age::now(),
        config.update_check(),
    );
    app.set_refresh(config.refresh());
    app.guardrails.max_checks = config.arch_max_checks();
    let explainer = config.explainer(std::env::var_os("PATH").as_deref());
    app.set_explainer(&explainer);
    app.set_agents(config.setting(), config.has_command());
    effects.extend(match start {
        Some(start) => app.update(Msg::Start(start)),
        None => app.open_tab(),
    });
    let fixer = config.fixer(std::env::var_os("PATH").as_deref());
    app.set_fixer(&fixer);
    if config.no_watch {
        app.watch = WatchStatus::Disabled;
    } else {
        // Watching a large tree takes a moment: start it off the main
        // thread so the first frame doesn't wait for it.
        let (changed, started) = (tx.clone(), tx.clone());
        watch::spawn(
            layout,
            config.debounce(),
            move |changes| {
                let _ = changed.send(Msg::Changed(changes));
            },
            move |result| {
                let _ = started.send(match result {
                    // Anything that changed before watching began was missed.
                    Ok(()) => Msg::Changed([watch::Change::Refs, watch::Change::Workdir].into()),
                    Err(e) => Msg::WatchFailed(e.to_string()),
                });
            },
        );
    }

    let mut rt = Runtime {
        jobs: jobs::Context {
            workdir,
            labeler,
            commit_limit: config.commit_limit(),
            search_limit: config.search_limit(),
            max_file_bytes: config.max_file_bytes(),
            search_generation: Arc::new(AtomicU64::new(0)),
            commit_cache: Arc::default(),
            base: config.base.clone(),
            branch_limit: config.branch_limit(),
            branch_cache: Arc::default(),
            overlap_ignore: config.overlap_ignore.clone(),
            max_overlap_checks: config.max_overlap_checks(),
            overlap_cache: Arc::default(),
            github: config.github(),
            update: config.update(),
            tokens: jobs::TokenSource::default(),
            token: Arc::default(),
            explain: explainer.ok(),
            fix: fixer.ok(),
            agents: vert::explain::agent::Groups::default(),
            arch: config.arch_settings(),
        },
        tx: tx.clone(),
        gate: Arc::new(InputGate::default()),
    };
    spawn_input(tx, Arc::clone(&rt.gate));

    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, &mut app, &mut rt, config, &rx, effects);
    ratatui::restore();
    // Agents still explaining or fixing would work on unwatched.
    rt.jobs.agents.stop_all();
    result
}

fn spawn_input(tx: Sender<Msg>, gate: Arc<InputGate>) {
    thread::spawn(move || {
        loop {
            if gate.paused.load(Ordering::Acquire) {
                gate.parked.store(true, Ordering::Release);
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            gate.parked.store(false, Ordering::Release);
            let msg = match event::poll(TICK) {
                Ok(true) => match event::read() {
                    Ok(Event::Key(key)) => Msg::Key(key),
                    Ok(_) => Msg::Tick(age::now()),
                    Err(_) => break,
                },
                Ok(false) => Msg::Tick(age::now()),
                Err(_) => break,
            };
            if tx.send(msg).is_err() {
                break;
            }
        }
    });
}

fn event_loop(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    rt: &mut Runtime,
    config: &Config,
    rx: &Receiver<Msg>,
    initial: Vec<Effect>,
) -> Result<()> {
    let mut pending = initial;
    loop {
        for effect in pending.drain(..) {
            match effect {
                Effect::Quit => return Ok(()),
                Effect::Edit { path, line, root } => {
                    let dir = root.unwrap_or_else(|| rt.jobs.workdir.clone());
                    if let Err(e) = edit(terminal, rt, &dir, &path, line) {
                        app.update(Msg::Notice(format!("{e:#}")));
                    }
                }
                Effect::SetAgent(setting) => {
                    // Work already sent keeps the agent it went to.
                    let path = std::env::var_os("PATH");
                    let explainer = config.explainer_for(&setting, path.as_deref());
                    let fixer = config.fixer_for(&setting, path.as_deref());
                    app.agents_changed(setting, &explainer, &fixer);
                    rt.jobs.explain = explainer.ok();
                    rt.jobs.fix = fixer.ok();
                }
                background => rt.spawn(background),
            }
        }
        terminal
            .draw(|frame| ui::draw(frame, app))
            .context("failed to draw")?;
        let msg = rx.recv().context("event channel closed")?;
        pending.extend(app.update(msg));
        while let Ok(msg) = rx.try_recv() {
            pending.extend(app.update(msg));
        }
    }
}

/// Suspends the UI, runs the editor, and restores the UI.
fn edit(
    terminal: &mut DefaultTerminal,
    rt: &Runtime,
    dir: &Path,
    path: &str,
    line: u32,
) -> Result<()> {
    rt.gate.paused.store(true, Ordering::Release);
    let start = Instant::now();
    while !rt.gate.parked.load(Ordering::Acquire) && start.elapsed() < PARK_TIMEOUT {
        thread::sleep(Duration::from_millis(5));
    }
    ratatui::restore();
    let editor = editor::editor_from_env();
    let status = editor::command(&editor, &dir.join(path), line)
        .current_dir(dir)
        .status();
    let restored = (|| -> Result<()> {
        enable_raw_mode().context("failed to re-enter raw mode")?;
        execute!(std::io::stdout(), EnterAlternateScreen)
            .context("failed to restore the screen")?;
        terminal.clear().context("failed to clear the screen")?;
        Ok(())
    })();
    // Resume input even if restoring failed, so vert stays responsive.
    rt.gate.paused.store(false, Ordering::Release);
    restored?;
    let status = status.with_context(|| format!("couldn't launch editor `{editor}`"))?;
    anyhow::ensure!(status.success(), "editor `{editor}` exited with {status}");
    Ok(())
}
