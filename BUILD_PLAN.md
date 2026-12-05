# Build Plan — Fast Linux GUI Hex Editor

**Working title:** HexForge (placeholder)  
**Status:** architecture / performance spike  
**Date:** 2026-12-05  
**M0 support contract (confirmed by the user):** Rust + GTK4 (gtk4-rs), x86_64 only; system-linked GTK4 targets Ubuntu 22.04+, Debian 12+, RHEL 9+, and current Fedora. v1 supports regular files only, with a tested target up to 512 MiB, and in-place overwrite only (no insert/delete). A v1 out-of-process plugin system (JSON-over-stdio, host-validated edits) is implemented; Wasm/WIT runtime and OS-level plugin sandboxing remain v2. The initial glibc 2.28+ aspiration is dropped for the system-linked GTK4 target; build against glibc 2.34 or older and test the resulting symbol floor.

---

## 1. Product goal and non-negotiables

Build a small, fast, approachable hex editor that opens and edits regular files up to the v1 target of 512 MiB without freezing the interface. It should switch/jump to pages quickly and search byte/hex/ASCII patterns responsively. It should install on the explicitly supported GTK4 Linux desktops; plugin safety is a v2 concern because plugin execution is deferred.

### User-facing v1

- Open a file through GTK's native file chooser; show its size, modification state, and a clear read-only/write mode.
- Hex + printable-ASCII columns; 16 bytes/row by default, configurable; 64-bit offsets.
- Scroll, page-up/down, home/end, goto-offset, select/copy bytes, and editable nibble cursor.
- Search hex byte strings and ASCII/UTF-8 byte sequences (case option for ASCII), next/previous, cancel, and match count where affordable.
- In-place byte overwrites with undo/redo and save (atomic temp+rename for ordinary files).
- Bookmarks, status bar, recent files, keyboard shortcuts, dark/light/system theme.
- Built-in byte inspector (u8/u16/u32/u64, signed/unsigned, endian, float) and simple structure/selection info.
- Plugin extension points may be designed, but plugin execution is **deferred to v2**; no Wasmtime runtime or plugin manager is required in the v1 binary.

### Out of v1

Plugin execution/installation; insert/delete that changes file size; diff/compare; disassembly; carving/recovery workflows; collaborative editing; writing to physical block devices. These are candidates for later releases only after the core buffer and journaling model is stable.

---

## 2. Architecture

> **Scope note:** Sections in this architecture explicitly labeled “future v2” are planning notes only. v1 ships without plugin execution and without Wasmtime dependencies.

```text
┌──────────────── GTK4 UI (gtk4-rs) ────────────────┐
│ Window / actions / dialogs / search bar / status    │
│ HexView custom widget (virtual rows; 1 draw surface)│
│ HexDocument model (cursor, selection, bookmarks)    │
└──────────────────────┬─────────────────────────────┘
                       │ typed commands/events
┌──────────────────────▼─────────────────────────────┐
│ hexcore (GUI independent)                           │
│ ByteSource · page cache · search · undo journal     │
│ row formatter · selection · bookmarks · inspector  │
└───────────────┬─────────────────────┬──────────────┘
                │                     │
        native file I/O       future extension boundary
        mmap read mode         plugin runtime deferred to v2
        pread + dirty pages    WIT/core-Wasm decision remains open
```

### Workspace crates

- `hexcore`: document, byte sources, search, formatting, undo and save semantics; no GTK imports.
- `hexgtk`: GTK4 application, custom virtual hex view, actions, dialogs and accessibility.
- `hex-cli` (optional but useful in CI): validate byte search/patch operations and run performance tests headlessly.
- Future v2 only: `hexplugin-api` and `hexplugin-host`; choose WIT Component Model versus core-Wasm ABI after a measured data-transfer spike.

### UI model

Use one GTK4 custom widget (Rust `WidgetImpl::snapshot`) that paints only the visible rows as GTK/GSK nodes; don't create labels or row widgets per byte, and avoid using `GtkColumnView` for the grid. `GtkColumnView` builds a cell widget per visible row/column and its `scroll_to()` is only available since GTK 4.12; the target includes older GTK 4.6/4.8. Cache a ring of Pango row layouts and attribute lists, keyed by row offset/content, so a one-row scroll reshapes only the entering row. Keep cell geometry monospace and viewport-local.

Use a `GtkAdjustment` whose value/upper/page size are **row indices**, not absolute pixel positions or byte offsets. `f64` represents the row counts of typical few-hundred-MB files exactly; the bigger risk is widget geometry limits if file size is represented as a giant pixel-height child. Start with a bare `GtkScrollbar` wired to the adjustment; implement `GtkScrollable` later if kinetic scrolling or integration calls for it. Keyboard focus/caret, hit testing, accessible role/children, and selection are part of the custom widget's work, not freebies.

All disk I/O, search, and potentially-large copy/export operations stay off the GTK main thread; UI updates return through the GLib main context. Target GTK 4.0 APIs only (custom snapshot, layout rendering, clipping, adjustment are available since 4.0). Preserve a clean document-command boundary for v2 extensions, but do not load plugin code in v1.

### Byte access and edit model

- **Fast read-only:** `mmap` for ordinary stable files, touched on demand by the OS page cache. It uses virtual address space rather than reading the whole file, but external truncation can produce SIGBUS; do not silently assume mappings survive file replacement/truncation.
- **Write-capable / volatile sources:** fixed-size 64 KiB `pread` pages, bounded cache, and a private dirty-page overlay. Reads resolve dirty pages first; unchanged pages come from `pread`. This avoids making writes to the original before Save and avoids a giant RAM copy.
- **Undo/redo:** transactions record `(offset, old bytes, new bytes)`; coalesce adjacent nibble edits; cap by configured bytes. A crash-safe write-ahead journal is recommended before editing block devices, but v1 should start with ordinary files and atomic save. For overwrites, save to a sibling temporary file and atomic rename when filesystem semantics permit; preserve mode/owner where possible and make failures recoverable.
- **External changes:** capture identity/metadata at open and re-check before save. If size/mtime/inode changed, surface conflict; never overwrite silently. For mmap, monitor and reopen on replace; don't rely on catching SIGBUS.
- **Offsets:** `u64` across the model/API. GTK adjustment is floating-point but row indices for the selected file-size target are far below the exact-integer f64 ceiling (2^53); use rows as the adjustment units. Never express the entire file as a child widget's pixel height: widget dimensions are bounded and renderer geometry should remain viewport-local.

### Search pipeline

- Compile patterns once; hex parser accepts spaces/underscores and optionally `??` wildcard (wildcard can be deferred if it complicates SIMD path).
- First check a short window from current cursor / visible range to deliver the common result quickly.
- Continue a cancellable background scan in chunks; report progress and first hit immediately, not only after full scan.
- For literal bytes, use `memchr`/`memmem` vectorized search and multiple worker threads; carry `pattern_len - 1` bytes at chunk boundaries so crossing matches are not missed.
- Search direction, wrap, and overlapping/non-overlapping match semantics must be specified. V1 `Find next` should return the earliest match after caret; wrap only when user enables it.
- A new keystroke cancels stale scans; a cancellation token is checked at most once per chunk.
- Search is a worker task, never an action on the GTK UI thread. Debounce input; search hex bytes on Enter (or short debounce), while incremental ASCII search can use first-result mode.

### Future v2 extension research (not in v1)

Plugin execution, Wasmtime, and plugin installation are deferred to v2. Preserve typed document commands and selection/range abstractions so future extensions can be added without reaching through the GTK view.

Research points for v2: the Component Model/WIT offers typed, versionable interfaces and resource handles but component byte passing copies data; core-Wasm can expose a lower-level memory ABI. Benchmark realistic payloads before selecting. If Wasmtime is used, omit WASI by default, provide bounded read-only range access, apply guest resource limits and wall-clock/fuel budgets, run off the GTK thread, and validate all returned edits. Decide manifest, capability prompts, API-version policy, local vs registry install, and signing when v2 is scoped.

References for the future decision are collected in Appendix B; no plugin API is frozen in M0.

---

## 3. Performance budgets (acceptance targets)

Measure on a documented reference machine (4+ core x86_64, NVMe, 16 GiB RAM) and on a low-end CI VM. These are targets, not claims until measured.

| Operation | Target | Measurement |
|---|---:|---|
| First visible 60 rows after open (local SSD) | < 100 ms p95 | open-to-first-frame instrumentation |
| Scroll one row / page-up/down with cached pages | < 16 ms p95 frame budget | GTK frame timing + synthetic input |
| Goto random offset in 256 MiB local file | < 50 ms p95 for first rendered viewport | cold and warm cache separated |
| Redraw visible viewport (formatting + text staging) | < 2 ms p95 CPU | headless formatter + GTK profiler |
| Find first hit within first 4 MiB (warm cache) | < 5 ms p95 | cursor-near hit case |
| Full scan 256 MiB, 16-byte pattern, warm cache | < 500 ms target, report actual | no-match case, 1/4/8 worker curves |
| Search cancel after next query | < 50 ms to stop stale UI results | typing while scan is active |
| Open/edit/save 512 MiB ordinary file | no full-file eager copy; bounded dirty-page memory | RSS + page-cache behavior |
| Idle resident memory, read-only 256 MiB file | < 100 MiB RSS target | process RSS; mmap RSS counted separately |
| Deferred plugin call (v2) | Set target after implementation choice | Include runtime startup, host calls, and input/output copies |

Do not use a single “GB/s” number without saying whether the file was in page cache. Benchmark first-hit, full no-match, cold cache (only when responsibly measurable), cancellation, and CPU/thread count. Test on repeated data and a random-ish corpus so the results don't overfit one byte distribution.

---

## 4. Linux compatibility and packaging

GTK4 is a separately installed native library and isn't present on Ubuntu 20.04 or Debian 11. GTK4 availability, GTK API usage, and glibc symbol floor are separate constraints; support means tested distro images, not merely a low glibc number.

### M0 v1 support contract (frozen)

- **Architectures:** x86_64 only.
- **System GTK targets:** Ubuntu 22.04+ (Jammy ships GTK 4.6), Debian 12+ (Bookworm ships GTK 4.8), RHEL 9 / AlmaLinux 9 (GTK 4.12), and current Fedora (verify current/N-1 in release CI). Restrict calls to GTK 4.0 APIs; do not rely on GTK 4.12+ list scrolling or later conveniences.
- **glibc build floor:** build in a glibc 2.34-or-older environment (AlmaLinux 9 is a candidate) and verify symbol imports with CI. Ubuntu 22.04's GTK4 runtime package declares libc6 >= 2.34. The original 2.28 target is not part of v1's system-linked GTK support promise.
- **Files:** regular files only; test and promise smooth operation up to 512 MiB. No block devices in v1.
- **Editing:** overwrite-only; no size-changing insert/delete.
- **Plugins:** plugin execution deferred to v2; v1 has no Wasmtime dependency. Keep extension seams but do not freeze a plugin ABI yet.
- **Debian 11 / Ubuntu 20.04:** unsupported for the GTK4 system-linked build. No AppImage promise for these distros in v1.
- **Packages:** initial release format is tarball + AppImage (AppImage remains a packaging target for supported GTK4 distros, not a way to promise old-distro support). Add `.deb`/RPM if automation is available.
- Include SHA-256 checksums, signed release artifacts, SBOM, reproducible build recipe, and an unpacked tarball.
- Do not claim ARM64 until CI, a real GTK desktop test, and artifacts exist.

### Why GTK4 narrows support

GTK4 is a separately installed native library and isn't present on Ubuntu 20.04 or Debian 11; those are explicitly out of the v1 contract. GTK 4.0 APIs are sufficient for the custom view; package versions confirm GTK 4.6 in Ubuntu 22.04 and GTK 4.8 in Debian 12, while RHEL 9 has GTK 4.12. GTK4 on Ubuntu 22.04 itself declares libc6 >= 2.34. Building against old glibc does not manufacture GTK4 on the user's system.

If older systems become a future requirement, reconsider GTK3 or a bundled/self-contained toolkit before implementation; an AppImage would need explicit GTK/font/display validation. Source evidence includes [Ubuntu Jammy's GTK4 package](https://packages.ubuntu.com/jammy/libgtk-4-1) and the [GTK Snapshot API docs](https://docs.gtk.org/gtk4/method.Snapshot.append_layout.html).

### Release matrix

| Tier | Target | Delivery | Validation |
|---|---|---|---|
| Primary | Ubuntu 22.04/24.04, Debian 12, RHEL 9/AlmaLinux 9, Fedora current | AppImage + tarball; `.deb`/RPM if automation exists | GUI launch, open/edit/save/search, Wayland + X11 |
| Secondary | Fedora N-1; Rocky 9 | same artifacts | launch + smoke test; document missing features |
| Unsupported v1 | Ubuntu 20.04, Debian 11, ARM64 | none | no compatibility claim |
| Future | ARM64; older GTK4 via bundled toolkit | separate artifacts | only claim after CI + hardware/VM test |

---

## 5. Milestones and gates

### M0 CI matrix (required)

- Build in AlmaLinux 9 (or equivalent glibc 2.34 sysroot), with gtk4-rs configured for GTK 4.0 API only.
- Build/runtime smoke on Ubuntu 22.04 and Debian 12; run RHEL 9/AlmaLinux 9 and current Fedora in containers or VMs. Fedora's GTK minor can move, so verify current and N-1 images in release CI rather than pinning a guessed value here.
- For every image: app starts, opens a 512 MiB sparse fixture, jumps to EOF and back, finds a pattern crossing a chunk boundary, performs a byte overwrite, saves/reopens, and verifies content. Repeat on Wayland and X11 on at least one real desktop environment before release.
- Check `readelf --version-info` / equivalent on the linked app to confirm no GLIBC symbol requirement newer than the supported base; distro smoke tests remain authoritative.

This is the **release verification matrix**, not a claim that those distro tests have already passed.

### M0 — Resolve support policy (complete)

- Confirmed GTK4-era support; Debian 11 and Ubuntu 20.04 are out; minimum targets are Ubuntu 22.04+, Debian 12+, RHEL 9+, and current Fedora.
- Confirmed x86_64 only; regular files only; test target up to 512 MiB; in-place overwrite only.
- Confirmed plugins deferred to v2; plugin API and installation/distribution policy remain open for the v2 design.
- Freeze GTK 4.0 API usage; initial artifacts tarball + AppImage (no old-distro support implied by AppImage).
- Output: support contract recorded above, plus the CI matrix below.

**Gate:** do not publish binary compatibility until the glibc symbol floor is checked and every listed distro has a successful launch + smoke test.

### M1 — Core performance spike (in progress)

- Core search correctness hardened: byte-source search distinguishes cancellation (`Interrupted`) from not-found; first-hit and find-all handle prescan/chunk overlap; greedy non-overlap count is separate from overlapping find-all.
- `SearchEngine` now owns a dedicated Rayon pool; configured worker counts are real, not inferred from global Rayon state.
- Deterministic randomized differential tests compare first-hit, overlapping find-all, and greedy count to naive references (100 cases × 4 chunk sizes), plus hand-picked boundary/cancel cases. PreadCache tests cover EOF, partial final page, cross-page reads, and hit/miss counters. Current suite: 12 tests pass in 0.08 seconds; strict Clippy passes.
- Release benchmark supports repeated and deterministic pseudorandom fixtures, sizes 64/256/512 MiB, worker counts 1/2/4/6, a sparse fixture, and 1/2/16-byte query cases. Timed search is explicitly warm-cache; early-hit values print in µs.
- Output: benchmark source and results in Appendix B below. True cold-storage behavior, repeatable query-size-by-worker tables, sparse `pread` page-cache behavior, and GUI/Pango performance remain outstanding.

**Preliminary result:** the latest 512 MiB pseudorandom warm-cache no-hit scan was 17.61 ms at 1 worker and 10.83–11.84 ms at 2–6 workers in one median-of-five run; repeated runs vary (the earlier run measured 14.62 ms at 1 worker). The 60-row formatter-only pass was ~1.84 µs. These do not include GTK/Pango/GSK rendering, filesystem I/O cold-start, or disk latency.

**Gate status:** core search and byte-source correctness pass tests; M1 remains in progress pending sparse-file/random-page performance and representative pattern-length benchmarks. Cold storage is not measured. Current host cannot run GTK/Pango benchmarks, so the formatter figure is not a GUI frame-time result.

### M2 — GTK vertical slice (in progress)

- Added `crates/hexgtk` GTK4 application with custom `WidgetImpl::snapshot()` hex grid, Pango layouts, viewport clipping, direct row-based `GtkAdjustment`, and a separate vertical scrollbar.
- Implemented native file chooser + optional `HEXFORGE_TEST_FILE` fixture path; row offsets and printable ASCII; click-to-place caret; Up/Down/Left/Right, Ctrl+row, Home/End, PageUp/PageDown; hex goto; first-match hex search on a worker thread with cancellation of prior query and stale-generation guard; status/title labels.
- `cargo check -p hexgtk` succeeds against GTK 4.24.1; `cargo test --workspace` passes (12 core tests + GTK target builds); `cargo clippy --workspace --all-targets -- -D warnings` passes.
- Search worker runs without touching GTK: returns plain result data on a thread, sends through `std::sync::mpsc`, and a main-loop timer updates GTK state. Generation check suppresses stale results; each new search cancels the previous one.
- Xvfb startup/file-fixture smoke: final binary remained live through 10s timeout and reported no application errors. `GSK_RENDERER=cairo GTK_A11Y=test` still emitted Mesa DRI3 warning; this is not proof of pure Cairo rendering or screenshot correctness. Screenshot tooling is absent, so no visual review performed.
- Output: initial runnable binary and source; no screenshot artifact yet.

**Remaining M2 gate:** implement/refine pixel-level rendering verification; visually inspect viewport and interactions; profile 60-row Pango/GSK redraw below 16 ms on supported hardware; ensure scrolling does not touch bytes outside visible rows; add a CI/Xvfb smoke test; run one real Wayland or X11 desktop pass. Custom accessibility role/children are not yet exposed, and the current Pango layouts/row strings are recreated each snapshot rather than ring-cached. Keyboard editing, insert/overwrite, copy/paste, reverse-search, wrap, and dirty-buffer support are outside this first M2 slice.

### M3 — Editing safety (in progress)

- Added `EditableDocument`: regular-file-only, fixed-size, positional-read base plus sparse 64 KiB dirty-page overlays. Source file is unchanged until explicit Save.
- Added `ByteEdit` transactions, one-nibble-at-a-time overwrite, undo/redo, dirty-byte tracking, and stale-edit checks. Save writes a same-directory `create_new` temporary file, fsyncs, preserves mode and atime/mtime where possible, rechecks device/inode/size/mtime/ctime, then renames and reopens. On a conflict/error, dirty overlay remains and temp is cleaned.
- GTK has Save/Undo/Redo controls, dirty marker, high/low nibble caret/editing, Ctrl+Z/Ctrl+Y, and Save/Discard/Cancel prompts on close and before Open replaces a dirty document.
- **Save As scope decision:** deferred to v2. In v1, Save atomically replaces only the file opened for editing; there is no Save As action. This avoids ambiguous target metadata/conflict semantics in the first editor release. Copy/paste remains unimplemented.
- Core tests cover source unchanged before save, overlay reads, undo/redo, byte reversion, successful save, external modification refusal, temp cleanup, mode preservation, directory rejection, and injected CreateTemp/write/fsync/timestamp/pre-rename/rename failures. Failure tests assert original bytes remain unchanged, dirty state survives, and temporary files are removed. Latest workspace has 20 core tests passing; strict Clippy was last run before adding the new fault test and will be rerun.
- Open/Close dirty prompts compile with Save/Discard/Cancel. **Save As scope decision:** deferred to v2; v1 Save overwrites only the file opened for editing. Open prompt saves/discards before chooser; Cancel leaves the document intact.
- Opt-in `hexforge --self-test-m3 FILE` under Xvfb exercises nibble-style edit, overlay readback, undo, redo, save, and final file-byte verification; passed (`abcdef…` → `Abcdef…`). This is programmatic UI/core integration, not real keyboard/mouse/dialog automation.
- Save uses a same-directory temporary file, fsync, metadata check and rename. **Not crash-safe journaling**; power-loss and filesystem semantics vary. Ownership/ACL/xattrs are not preserved beyond mode and best-effort atime/mtime. Symlinks are rejected by `symlink_metadata` as non-regular files.

**Gate status:** core injected failure/conflict tests and the edit/save self-test pass. M3 remains in progress pending actual Save/Discard/Cancel prompt automation, native keyboard/mouse matrix, saves on supported distro filesystems, and one real Wayland/X11 desktop test. The environment lacks `xdotool`, AT-SPI launcher and an actual compositor, so those checks are not claimed.

### M4 — Search and analysis UX (complete, pending real-desktop validation)

- Implemented a tested search parser: hex byte tokens (e.g. `48 65`), compact
  hex runs split into byte pairs (e.g. `58F5`), `??`/`**` wildcard bytes, and
  `ascii:`/`ASCII:` text. Invalid tokens, odd hex digits and empty ASCII are
  rejected with messages.
- Implemented Previous/Next with direction and optional wrap; Count (bounded to 4096 shown offsets) with per-chunk progress; Cancel (sets the shared atomic and drops stale results via a generation guard); and a search-history `ComboBoxText` capped at 20 entries.
- Search runs on a worker; progress and results are delivered to the GTK main loop over a channel. Literal-byte Count uses the SIMD streaming `count_all_document`; wildcard/ASCII Count uses a bounded chunked matcher. The UI stays responsive during scans.
- Count stores bounded match offsets and the UI navigates them as a result list (`Next/Prev`/`F3`/`Shift+F3` step through the stored list when the query matches the counted query; the status/label show `match i/N`). Fresh searches clear stale result navigation state.
- Byte inspector panel shows caret offset and decoded values (u8 signed/unsigned, binary, ASCII, u16/u32/u64/i16/i32/i64 little-endian and big-endian) from the live document, refreshed on navigation/edit/open/undo/redo/paste.
- Bookmarks: toggle at caret (`Ctrl+B`), next/previous (`F2`/`Shift+F2`), clear, and a side-panel list showing the current bookmark. Bookmarks/search results are cleared when a new file is opened (offsets would be stale).
- Shortcuts/preferences: the settings dialog shows the keybinding reference and persists backup-on-save / edit-mode-default preferences; window actions expose accelerators for the main commands.
- GTK tests cover parser/wildcard/locate logic, inspector rendering from document bytes, bookmark rendering, and search-result navigation state. The existing Xvfb GTK regression covers key handling, scroll, and selection-band geometry.
- **Remaining validation (environment-blocked / not claimed):** native keyboard/mouse and real Wayland/X11 desktop validation, 256 MiB responsive-scan benchmark on target hardware, and end-to-end GUI automation for search dialogs/count navigation beyond unit/programmatic coverage.

**Gate:** exact offset/wrap semantics are documented in code and covered by unit tests; result-list navigation is covered by state/unit tests. UI-responsive-during-256-MiB-scan is not benchmarked on target hardware in this environment.

### M5 — Plugin host and example (v1 foundation implemented; Wasm/WIT remains v2)

- Implemented (v1): out-of-process plugin host in `crates/hexgtk/src/plugin.rs`. Plugins are discovered from `$XDG_DATA_HOME/hexforge/plugins/<id>/plugin.toml` (or `~/.local/share/...`), `./plugins/*/plugin.toml`, and `HEXFORGE_PLUGIN_PATH`. Manifest is a small TOML subset (id/name/version/description/command/args/capabilities); no new Rust dependencies.
- Protocol: line-delimited JSON over stdin/stdout (`hello`, `inspect`, `list_commands`, `invoke_command`, `transform_selection`, `analyze`, `get_annotations`, `set_annotation`, `shutdown`). Plugin calls run on worker threads; results are polled back with `glib::timeout_add_local`. Broken/timed-out plugins are reset and cannot block GTK.
- Host capabilities exposed: inspector fields, command invocation (can return message/edits/annotations/bookmarks), selection transform (same-length overwrite bytes), range/file analysis, and annotation/comment column rendering. Plugin edit proposals are host-validated (edit mode, bounds, overwrite-only).
- GUI: Settings has a Plugins tab listing discovered plugins with enable/disable persisted to `settings.conf` (`disabled_plugins=...`). Tools menu exposes Plugin Commands / Transform Selection (Plugin) / Analyze with Plugin. `;` opens a comment dialog for the caret when an annotation plugin is enabled.
- Example plugins in `plugins/`: `comments` (annotation column + set/delete/clear/list commands, sidecar `.hexforge-comments.json` storage) and `xor` (transform/command/inspect demo).
- Remaining v2 work: decide Component Model/WIT versus core-Wasm ABI, Wasmtime runtime/pinning, OS-level capability sandboxing, install/signing policy, and resource limits beyond process isolation/timeouts.

**Gate (v1):** plugin work runs off the GTK thread; host validates edits/bounds; a broken plugin cannot corrupt document state (process-isolated). OS-level filesystem/network sandboxing is not enforced by the host in v1 (deferred to Wasm/WIT v2).

### M6 — Ship (3–5 days)

- AppImage/tarball and primary native packages, signatures/checksums/SBOM, release notes.
- Distro launch tests, Wayland + X11, keyboard-only usability, accessibility basics, translations readiness.
- Crash/diagnostic export that redacts filenames by default.

**Gate:** the support statement lists only distributions tested in CI/manual VM; installers/uninstallers and rollback verified.

---

## 6. Testing strategy

- **Unit/property tests:** row boundaries, zero-length files, EOF, offset overflow, search overlap semantics, chunk boundaries, undo/redo reversibility, byte endian decoding.
- **Fuzzing:** hex search parser, file-format plugins, patch validation, save journal recovery.
- **Integration:** randomized source file; perform edits, save, reopen, compare bytes to a reference model; kill process at save phases.
- **Performance:** Criterion for core; scripted UI latency and frame-time sampling for GTK. Record CPU, kernel, storage, GTK, rustc, commit, cache state.
- **GUI CI:** Linux headless Xvfb + Cairo/software renderer. At least one real compositor test (GNOME Wayland and X11) before release; screenshot tests are not proof of GPU performance.
- **Compatibility CI:** build in oldest supported build environment; run app against target distro libraries in containers/VMs. A newer runner can silently raise the glibc symbol floor.
- **Security:** plugin sandbox tests, fuzzing, dependency audit, capability review.

---

## 7. Risks and open questions

| Risk | Mitigation / decision needed |
|---|---|
| GTK4 minimum distro is newer than “as many Linux versions as possible” | Explicitly out Ubuntu 20.04/Debian 11 in v1; revisit GTK3 or a bundled toolkit only if older-system demand justifies v2 work. |
| GTK4 main-thread drawing stalls on text shaping | Custom virtual view, cached Pango layout, fixed monospace geometry; profile on real target hardware. |
| mmap can SIGBUS if another process truncates the file | Use only for read-only stable ordinary files; switch to pread/dirty overlay for editing; detect metadata change; document external-mutation limitation. |
| Search reads entire file from storage | Return near-cursor result first; chunked worker scan, progress/cancel; benchmark cold vs warm. |
| WASM/Wasmtime bundle size and startup costs | Measure minimal configuration; instantiate worker lazily; reuse instances cautiously; use core-Wasm ABI fallback if component runtime is too costly. |
| Future plugin calls flood UI or copy excessive data | Keep plugin execution deferred; benchmark batching and bounded reads before v2 API freeze. |
| Save atomicity differs across filesystems | Save-as + temp/rename for regular files, preserve metadata, verify and recover; block devices deferred. |
| GTK4 system-linked build misses older distros | Support contract excludes Ubuntu 20.04/Debian 11; verify the promised targets in release CI and do not imply AppImage covers older systems. |
| Current machine is headless and lacks GTK4 dev files/sudo | Core benchmark can run here; GUI build needs another CI runner/dev machine or a user-managed GTK SDK environment. Don't claim GUI verified based on this host. |

### Future roadmap questions

1. Should a future release explore Ubuntu 20.04 / Debian 11 support through GTK3 or a bundled/self-contained toolkit?
2. Should a future release add ARM64?
3. Is read-only block-device inspection worth adding in a later release?
4. Should v2 add insert/delete/resize, or remain overwrite-only?
5. Plugin API choice is intentionally deferred; when v2 is scoped, choose WIT Component Model vs core-Wasm ABI and local-only vs registry distribution.

M0 is complete; none of these roadmap questions block the v1 implementation.

---

## 8. Next action

M0 support contract is complete. M1 cold-storage benchmarking, M2 visual/real-desktop validation, M3 native dialog/input/filesystem validation, and M4 real-desktop/256 MiB responsive-search validation remain open. M4 code items (byte inspector, bookmarks, shortcuts/preferences, result-list navigation over bounded Count offsets) are implemented with unit/programmatic tests; the remaining M4/M3/M2 gates are environment/hardware dependent. Next: run the M3/M4 GUI checks on a real Wayland/X11 desktop (keyboard/mouse matrix, dirty-prompt dialogs, search Count/Next/Prev/result navigation, bookmarks, inspector updates), run M1 cold-cache and 256 MiB search-responsiveness measurements on target hardware, then scope M5 plugin host (v2).

---

## Appendix A — Initial spike files

- `crates/hexcore/src/buffer.rs`: mmap read source + bounded 64 KiB pread page cache.
- `crates/hexcore/src/search.rs`: SIMD byte search, chunk-boundary handling, explicit cancellation, and parallel first-hit/find-all scans (greedy count remains a sequential correctness path).
- `crates/hexcore/src/format.rs`: reusable row formatter and regression tests.
- `crates/hexcore/src/bin/bench.rs`: random row formatting, viewport formatting, and basic search microbenchmark.

The initial spike is exploratory, not production-ready. Review correctness and edge cases before relying on its numbers. Its synthetic uniform data and warm mmap do not represent cold storage or arbitrary search workloads.

## Appendix B — Verified references and M1 preliminary measured spike

### GTK4

- Ubuntu 22.04 ships GTK 4.6.9; its runtime package declares `libc6 >= 2.34`: [Ubuntu Jammy libgtk-4-1 package page](https://packages.ubuntu.com/jammy/libgtk-4-1).
- GTK4 `GtkSnapshot.append_layout` is in the GTK 4.0 API: [GTK docs](https://docs.gtk.org/gtk4/method.Snapshot.append_layout.html).
- GTK text/rendering and distro matrix details are based on the completed GTK4 research report; re-verify the exact secondary distro release versions before publishing a support promise.

### Wasmtime plugin sandbox

- Wasmtime's current release page at the time of research listed stable v48.0.11 (2026-12-04); release docs may track a newer development version, so pin exact tested versions and follow security releases: [latest release](https://github.com/bytecodealliance/wasmtime/releases/latest).
- Component Model embedding and WIT-generated bindings are documented under [Wasmtime Component API](https://docs.wasmtime.dev/api/wasmtime/component/index.html); the Wasmtime [stability tiers](https://docs.wasmtime.dev/stability-tiers.html) list the Component Model as Tier 1. Treat that as Wasmtime's own runtime support status, not proof every guest language/toolchain is equally mature.
- The official [WASI P2 plugin example](https://docs.wasmtime.dev/wasip2-plugins.html) demonstrates components with a minimal/no-capability host interface. For this editor, do not add `wasmtime-wasi` or link WASI imports unless a feature explicitly requires them.
- [Wasmtime security model](https://docs.wasmtime.dev/security.html): external interaction comes through explicit imports; linear memory is isolated and bounds-checked.
- [StoreLimitsBuilder](https://docs.wasmtime.dev/api/wasmtime/struct.StoreLimitsBuilder.html) and [`Store::limiter`](https://docs.wasmtime.dev/api/wasmtime/struct.Store.html) can cap guest memory/tables/instances. Also cap host allocations, plugin concurrency, and input/output sizes; guest-memory limits do not impose a complete process RSS limit.
- [Interrupting Wasm](https://docs.wasmtime.dev/examples-interrupting-wasm.html) documents deterministic fuel interruption and wall-clock-driven epoch interruption. The current docs mention around 10% overhead for epochs as an approximate measurement, not a universal benchmark. Use worker threads, fuel/epoch budgets, and bounded host functions; benchmark actual plugin workload rather than promise a fixed call latency.
- No reliable universal host↔guest-call or instantiation latency was found. Keep module/component compilation off the interactive path where possible; lazily compile/cache components, and measure startup + call + data-copy overhead using the real sample plugin.

### Core microbenchmark (preliminary, not a release claim)

Environment: Ubuntu 26.10 x86_64 VM, kernel 7.3.0-11, 6 reported vCPUs, Rust 1.100.1, release profile. Dense synthetic fixtures contain deterministic pseudorandom bytes; every mapped page was touched before search timing, so this is a **warm-cache CPU benchmark**. Search buffer is copied to owned memory before timing. Each full-search scenario is measured 5 times after warm-up; displayed value is median. No GTK/Pango/GSK, no cold-storage test, and no controlled CPU isolation. Benchmark source: `crates/hexcore/src/bin/bench.rs`.

| File size | Workers | Early hit (~1 KiB) | Late hit (~EOF) | No hit | 60-row format-only |
|---:|---:|---:|---:|---:|---:|
| 64 MiB | 1 | 0.160 µs | 2.383 ms | 2.971 ms | 1.63 µs/page |
| 64 MiB | 2 | 0.130 µs | 1.375 ms | 1.150 ms | — |
| 64 MiB | 4 | 0.120 µs | 1.267 ms | 1.079 ms | — |
| 64 MiB | 6 | 0.141 µs | 1.150 ms | 0.996 ms | — |
| 256 MiB | 1 | 0.120 µs | 8.125 ms | 8.380 ms | 1.63 µs/page |
| 256 MiB | 2 | 0.130 µs | 6.330 ms | 6.125 ms | — |
| 256 MiB | 4 | 0.141 µs | 6.447 ms | 7.365 ms | — |
| 256 MiB | 6 | 0.100 µs | 5.330 ms | 5.250 ms | — |
| 512 MiB | 1 | 0.160 µs | 20.335 ms | 17.609 ms | 1.84 µs/page |
| 512 MiB | 2 | 0.130 µs | 12.069 ms | 11.837 ms | — |
| 512 MiB | 4 | 0.100 µs | 11.523 ms | 10.833 ms | — |
| 512 MiB | 6 | 0.140 µs | 13.306 ms | 11.719 ms | — |

The full-file-equivalent rates are only a rough way to compare the late/no-hit rows and are not an end-to-end search speed guarantee. Near-hit results are sub-microsecond in this in-memory function and are not equivalent to a UI keystroke-to-highlight latency.

The 512 MiB sparse fixture produced ~0.04–0.09 µs per mapped random 4 KiB page probe after all pages were touched. This is a warm zero-filled mapping result, not cold disk latency. Pattern-size microbenchmarks now cover 1, 2, and 16 bytes near a planted offset; for the 1-byte pattern, a matching byte can appear a few bytes before the planted location, so the first match is not guaranteed to be the planted offset. The 2-/16-byte cases locate the planted occurrence in the observed run.

Initial tests exposed chunk/prescan boundary and globally non-overlapping count bugs; fixes have regression coverage. Randomized differential tests and strict test/lint runs pass. Worker counts use separate per-engine Rayon pools. True cold-disk measurement, repeated query-size tables by file size/worker count, longer controlled run repetitions, sparse-file `pread` cache behavior, and GUI/Pango frame timings remain before this becomes a release baseline.
