# AGENTS.md

Working contract for agents in this repository. For the product rationale and
milestone history, read `BUILD_PLAN.md`; this file records how to build, test,
change, and report work here.

**Keep this file current.** Update it in the same change whenever a command, an
architecture invariant, a bug, or a planned feature changes.

## What this is

HexForge: a fast Linux GUI hex editor. Rust workspace with a GTK4 front end and a
GUI-independent core. v1 edits regular files in place (overwrite only, no
insert/delete) and targets files up to 512 MiB on Ubuntu 22.04+, Debian 12+,
RHEL 9+, and current Fedora, x86_64 only.

## Repository layout

- `crates/hexcore/` — no GTK/glib imports allowed.
  - `src/buffer.rs` — `ByteSource`, `MmapSource`, bounded 64 KiB `pread` page cache.
  - `src/document.rs` — `EditableDocument`, dirty-page overlay, `ByteEdit` undo/redo,
    atomic save and external-change detection.
  - `src/search.rs` — `memchr`/`memmem` scanning, prescan + chunked parallel scan,
    chunk-boundary carry, cooperative cancellation.
  - `src/format.rs` — row formatter (hex + ASCII + byte classification).
  - `src/bin/bench.rs` — headless microbenchmarks.
- `crates/hexgtk/` — the GTK4 application.
  - `src/main.rs` — entry point, positional file arg (if it is a file), `HEXFORGE_TEST_FILE` fallback, `--self-test-m3 FILE`.
  - `src/ui.rs` — `AppState`, window/actions/dialogs, search UI and worker,
    `HexGrid` custom widget (`WidgetImpl::snapshot`), key handling.
  - `src/plugin.rs` — out-of-process plugin host: manifest discovery (TOML subset),
    JSON line protocol over stdin/stdout, async worker calls, capability dispatch.
- `plugins/` — example plugins discovered from the repo working directory.
  - `comments/` — comment-column/annotation plugin (`;` to set a comment).
  - `xor/` — XOR transform example (transform/command/inspect).
- `qa/` — screenshots and other evidence. Untracked by convention; do not commit
  it unless the user explicitly asks.
- `commit-message.md` — gitignored scratch file holding the message for the next
  commit. It is not history.
- `BUILD_PLAN.md` — support contract, milestones, performance targets.

## Build, test, run

```sh
cargo build --workspace
cargo test --workspace                 # core tests; the GTK test skips without a display
xvfb-run -a cargo test -p hexgtk       # runs display-dependent GTK tests
cargo clippy --workspace --all-targets -- -D warnings

cargo run -p hexgtk --bin hexforge
cargo run -p hexgtk --bin hexforge -- /path/to/file   # opens argv1 directly if it is a file
HEXFORGE_TEST_FILE=/path/to/file cargo run -p hexgtk --bin hexforge
cargo run -p hexgtk --bin hexforge -- --self-test-m3 /tmp/fixture.bin

cargo run --release -p hexcore --bin bench -- 64 --random --workers=1,2,4
HEXBENCH_FILE=/path/to/file cargo run --release -p hexcore --bin bench
```

Headless GUI smoke test: `timeout 10s xvfb-run -a cargo run -p hexgtk --bin
hexforge -- <file>`; exit code 124 means the window stayed alive for the timeout.
A live process with no panic does **not** prove correct rendering.

GTK can be initialized only once per process. Keep display-dependent assertions
in one test (`ui_regressions::keys_and_selection_band`); it skips cleanly when
`gtk::init()` fails, so headless `cargo test` must not hang or abort on it.

## Commit workflow (required after every change or new feature)

1. Write the commit message to `commit-message.md`.
2. Stage only the files belonging to this change. Do not stage `qa/` evidence or
   `commit-message.md` (the latter is gitignored anyway).
3. Commit with `git commit -F commit-message.md`.
4. One logical change per commit. A bug fix and an unrelated refactor do not
   share a commit.

Message format (match the existing history):

```markdown
# <imperative one-line summary>

**Root cause:** <the line, formula, or reentrancy that caused the defect>   # bug fixes
**Fix:** <what changed and why that is the root-cause boundary>
**Validation:**
- <exact commands run and their result>
- <negative control: re-injecting the defect makes the new test fail>
```

For a feature, replace `Root cause` with what the feature does and why. Record
only what was actually run; distinguish "verified" from "known uncovered". Do not
claim GUI verification from a headless build alone.

## Invariants and hard-won rules

- `hexcore` must never depend on GTK/glib. All GUI state and rendering live in
  `crates/hexgtk`.
- Never do file I/O or a search on the GTK main thread. Use a worker thread plus
  `std::sync::mpsc` and `glib::timeout_add_local`; bump `worker_generation` so a
  stale result is discarded, and cancel the previous `AtomicBool`.
- Plugin work is also off the GTK main thread. Plugin processes are spawned on
  worker threads; results are polled back via `glib::timeout_add_local`. Never
  block the GTK main thread waiting for a plugin.
- `std::sync::Mutex<EditableDocument>` is **not reentrant**. Drop the guard before
  calling `AppState::update_edit_actions`, save/undo helpers, or anything else
  that may lock the document again. Holding it across those calls deadlocks the
  main thread (this happened).
- `AppState::inner` is `Rc<RefCell<DocumentState>>`. Do not call a handler that
  synchronously re-borrows the state while a `borrow_mut()` guard is alive.
  `GtkAdjustment::set_value` fires the scroll handler, so that handler must use
  `try_borrow_mut()` and skip when the state is already borrowed (re-borrowing
  panicked and aborted the app).
- Highlight geometry: glyph layouts and both highlight bands share one coordinate
  space via `row_highlight_band(row_top)` in `crates/hexgtk/src/ui.rs`. Do not
  reintroduce ad-hoc `y - ROW_HEIGHT + ...` offsets; a Pango layout's origin is
  its top-left corner.
- Save stays atomic: same-directory `create_new` temp file, write, fsync,
  re-check device/inode/size/mtime/ctime, then rename. Never silently overwrite a
  file that changed externally; keep the dirty overlay and clean up the temp on
  failure.
- Search correctness keeps the `needle.len() - 1` carry across chunk boundaries
  and counts a straddling match exactly once (only matches that *start* inside a
  chunk belong to it). Cancellation returns an explicit interrupted/cancelled
  state, never a partial final answer.
- Plugin edits are overwrite-only and must be bounds-validated by the host before
  touching the document. Plugins are out-of-process (JSON over stdin/stdout) and
  isolated from GTK/document state; a broken plugin must not corrupt the document.
- Target GTK 4.0 APIs only (Ubuntu 22.04 ships GTK 4.6); no 4.12+ conveniences.
- Avoid new dependencies. Core uses `memchr`, `memmap2`, `rayon`, `libc`.

## Verification gates before calling work done

- `cargo test --workspace` (headless; GTK test skips).
- `xvfb-run -a cargo test -p hexgtk` for the display-dependent paths.
- `cargo clippy --workspace --all-targets -- -D warnings`.
- Xvfb GUI smoke with an external timeout and an opened fixture; no panic.
- For a bug fix, run the negative control: temporarily re-inject the buggy
  expression, confirm the new test fails for the original symptom, restore, and
  confirm it passes. Never trust a stale build artifact.
- For rendering changes, capture before/after evidence and assert both geometry
  and pixels (see `qa/selection-band-highlight/` for the pattern).

## Known bugs

Keep this list current: remove entries when fixed, add entries with enough detail
to reproduce.

## Future features

These are requested features, not implemented. Add tests and update this list
when one lands.

(none currently listed)

## Deferred / out of scope (do not add silently)

- Save As (deferred to v2; Save replaces only the file opened for editing).
- Insert/delete/resize that changes file size (overwrite only).
- Block devices, diff/compare, disassembly, carving.
- Wasm/WIT plugin runtime and OS-level plugin sandboxing (v2). The v1 plugin
  system is out-of-process JSON-over-stdio with host-validated edits; no Wasmtime.
- ARM64 or older-GTK4 distro claims without CI/hardware evidence.

## Keeping this file and the plan current

When behavior, commands, architecture, bugs, or planned features change, update
`AGENTS.md` in the same commit. For milestone-level progress, also update
`BUILD_PLAN.md` (status, gates, measured results) without overstating what was
verified. Then write `commit-message.md` and commit as described above.
