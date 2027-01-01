# AGENTS.md

vert is a terminal UI that shows a live, labelled feed of a git repository's changes — commits, uncommitted work, diffs, search, hotspots, branches, worktrees and pull requests, and explanations of a change by the user's own coding agent — written in Rust with ratatui. Read [`README.md`](README.md) for features, CLI options, install, and the module map. This file tells agents how to work in the repo.

## Boot sequence

1. Read this file.
2. Read [`README.md`](README.md) — especially the Development and Architecture sections.
3. Before changing interaction logic, read `src/app.rs` (`Msg`, `Effect`, `App::update`) and `src/jobs.rs`. They define the boundary all features cross.
4. Read the nearest module (and its tests) before changing it.

## Architecture rules

- All interaction logic lives in `App::update(msg) -> Vec<Effect>`, a pure state machine. Keys, loads, and file changes arrive as `Msg`s; side effects go out as `Effect`s. No I/O inside app logic.
- `main.rs` is terminal setup and the event loop only, plus one line handing `vert check`/`vert arch` to `arch::cli::run` and `vert prs`/`vert pr --json` to `pulls::run`. Don't grow it. Besides quitting and the editor, it handles one effect itself: `Effect::SetAgent` (the `M` picker) swaps the explainer and fixer that `jobs::Context` hands to workers, built by `Config::explainer_for`/`fixer_for`, and reports back with `App::agents_changed`.
- In the TUI, I/O happens only in `jobs::run` on worker threads (git, search, watching). The headless `vert check` and `vert arch` (`src/arch`) walk and read the repository and write the model and its cache themselves, outside any `Effect`. The headless `vert prs` and `vert pr --json` (`src/pulls.rs`) print what `jobs` reads; their explanation goes through `jobs::run` like the TUI's. A new side effect becomes a new `Effect` variant plus an arm in `jobs::run`, never a direct call from `update`. The exceptions are the effects `main.rs` handles itself (quit, the editor, `SetAgent`, see above): they need the terminal or change what workers are handed, and `jobs::is_background` lists them.
- `src/ui` renders app state read-only. Keep rendering decisions out of `App`.
- Coding agents run only from `jobs::run` (which `vert pr --json --explain` calls too, and, headless, from the agent pass of `vert arch init` in `arch::bootstrap::refine`), through `explain::agent::run`, with an explicit `agent::Access`: read-only tools to explain and to answer follow-up questions (a `--explain-cmd` runs unconfined), and to fix an agent that confines its own edits to the line of work's checkout (`Agent::confines_edits`: Claude Code with `--restricted`, Codex in its workspace-write sandbox), or pi when the user names it or no confining agent is installed (it isn't confined; its label and the fix prompt warn); never a `--explain-cmd`, and never committing: vert itself commits a fix's edits afterwards (`git::commit`), only what changed while the agent worked, never pushing. Running agents are tracked in `agent::Groups` and stopped when vert exits. Every run has a timeout, its process group is killed afterwards, and its output is capped. Agent output is untrusted: sanitize it (`highlight::sanitize`) before it reaches the terminal, and check every hunk pointer against the real diff. The answer cache stays owner-only (0700 directory, 0600 files).
- Thresholds (size labels, wide modules, debounce, caps) are CLI options. Don't hardcode what is already configurable, and don't add constants that should be options.
- `.vert/arch.toml` writes these rules down for `vert check`. Keep `cargo run -- check --strict` clean: a new module goes into a component there. Only components that set `allow_components` have their dependencies checked; for those, a new dependency is either allowed there or a sign the change is in the wrong place. Run `vert arch status` to see every dependency, including those of components without the gate.
- The TUI's architecture work goes through effects like everything else: `LoadModel` (the model alone, at start and outside the tab), `LoadArch` (the whole repository, for the Arch tab), `BootstrapArch`, `ExportArch`, `AskArch`, `CheckChange` and `CheckEntries` in `jobs::run`. In `src/app/arch.rs`, `ArchState` is the Arch tab and `GuardState` the model, badges and change checks. Each check carries the model it runs against and that model's generation, and its answer is dropped once the model has changed; an explanation's guardrails are grounded from `GuardState` alone; `src/ui/arch.rs` draws the tab, and `src/ui/pane.rs` holds the detail-pane pieces it shares with the explanation. The agent passes it adds (describing the model, answering questions about it) run read-only through `explain::agent::run`; grounding an explanation in the model (`jobs::ground`) is deterministic and starts no agent.
- Structural facts (`src/ast`) come only from the compiled-in tree-sitter grammars and small reads of `Cargo.toml`, `tsconfig.json` and `go.mod`. Never shell out to a compiler, `go list`, `tsc` or a language server. The headless commands live in `src/arch/cli.rs` (`vert check`, `vert arch`) and `src/pulls.rs` (`vert prs`, `vert pr --json`); `main.rs` only hands them the parsed `Config`.

## Code rules

- Rust 2024. `unsafe_code` stays forbidden.
- Zero clippy warnings: `all` is denied and `pedantic` enabled in `Cargo.toml`. Keep new code clean under `cargo clippy --all-targets -- -D warnings`.
- `missing_docs` is on: document public items.
- No `unwrap()`/`expect()` outside tests and doc examples. Propagate errors; the binary edge converts them with anyhow.
- The UI uses only the terminal's 16 ANSI colours (`src/theme.rs`) so it inherits the user's theme. Never hardcode RGB values or introduce new named colours.
- When there is a bug, first write the failing test in the reproduction, then fix it.

## Verification

Done means `cargo test --locked`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo fmt` and `cargo run --locked -- check --strict` are clean. Installer changes also run `tests/install_test.sh`; use `cargo llvm-cov --summary-only` when coverage matters. Run the narrowest meaningful check while iterating, the full set before yielding.

## Commits and PRs

Conventional commits, lowercase imperative subject, no trailing period: `feat:`, `fix:`, `perf:`, `refactor:`, `test:`, `docs:`, `ci:`, `build:`. Every PR follows the delivery loop below.

## Delivery loop

Every change lands through this loop, agent-authored changes included:

1. One branch per change. Implement with tests, commit, and run `nibble check` until it passes before pushing. It runs the `[check]` steps in [`.nibble/sdlc.toml`](.nibble/sdlc.toml) and nibble-review on your machine, which needs `OPENCODE_API_KEY` and a signed-in `gh`. When CI gets a new check, add a `[[check.step]]` for it to that file.
2. Open the PR ready for review — drafts skip the review entirely.
3. Iterate with the nibble-review action until it LGTMs the **current head** and the `review` check is green. On a ⚠️ or ⛔ verdict, read every finding and resolve each one by fixing it or replying with evidence why it does not apply; never silently ignore one. Re-reviews trigger only on a push or an explicit `@nibble-review` comment — a reply alone never re-runs the reviewer. After a reply-only resolution, post `@nibble-review` to request the re-review, and wait for it before concluding.
4. Hand off with `nibble land pr <number>` and do what it says. It merges what `.nibble/sdlc.toml` allows and otherwise tells you what is left or to call the user. Do not merge any other way, enable auto-merge, or push to `main`.

## Before yielding

- State only verified facts.
- Prefer the smallest correct change; when unsure, read the surrounding code and follow existing patterns.
- If the user asks a question, answer it first; don't refactor unprompted.
