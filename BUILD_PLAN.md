# Build Plan — Fast Linux GUI Hex Editor

**Working title:** HexForge (placeholder)  
**Status:** architecture / performance spike  
**Date:** 2026-12-05  
**Decisions made with the user:** Rust + GTK4 (gtk-rs); x86_64, modern Linux; WASM plugins via Wasmtime; v1 is read + in-place overwrite + search + plugins; typical files are up to a few hundred MB; first increment is this plan plus a headless performance spike. GTK4 research indicates Ubuntu 22.04 / Debian 12 / RHEL 9 are realistic system-library targets; the user's initial glibc 2.28+ ambition conflicts with the GTK4 base dependencies and needs a choice.

---

## 1. Product goal and non-negotiables

Build a small, fast, approachable hex editor that opens a few-hundred-MB file without reading it all into RAM, switches/jumps to any page without a perceptible pause, and finds byte/hex/ASCII patterns quickly without freezing the interface. It should install on a broad and explicitly-tested set of Linux desktops, and its plugin system must be safe enough that format parsers cannot corrupt the editor or hang its UI.

### User-facing v1

- Open a file through GTK's native file chooser; show its size, modification state, and a clear read-only/write mode.
- Hex + printable-ASCII columns; 16 bytes/row by default, configurable; 64-bit offsets.
- Scroll, page-up/down, home/end, goto-offset, select/copy bytes, and editable nibble cursor.
- Search hex byte strings and ASCII/UTF-8 byte sequences (case option for ASCII), next/previous, cancel, and match count where affordable.
- In-place byte overwrites with undo/redo, save (atomic temp+rename for ordinary files), and an explicit warning/read-only guard for block devices.
- Bookmarks, status bar, recent files, keyboard shortcuts, dark/light/system theme.
- Built-in byte inspector (u8/u16/u32/u64, signed/unsigned, endian, float) and simple structure/selection info.
- Plugin manager, versioned host API, enable/disable, permissions shown before activation.

### Out of v1

Insert/delete that changes file size; diff/compare; disassembly; carving/recovery workflows; collaborative editing; untrusted plugin auto-install; writing to physical block devices by default. These are candidates for later releases only after the core buffer and journaling model is stable.

---

## 2. Architecture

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
        native file I/O       plugin worker pool
        mmap read mode         Wasmtime, no WASI by default
        pread + dirty pages    WIT component host API
```

### Workspace crates

- `hexcore`: document, byte sources, search, formatting, undo and save semantics; no GTK imports.
- `hexgtk`: GTK4 application, custom virtual hex view, actions, dialogs and accessibility.
- `hexplugin-api`: WIT definitions and host-side ABI/version negotiation.
- `hexplugin-host`: Wasmtime configuration, sandbox limits, worker scheduling and plugin discovery.
- `hex-cli` (optional but useful in CI): validate byte search/patch operations and run performance tests headlessly.

### UI model

Use one GTK4 custom widget (Rust `WidgetImpl::snapshot`) that paints only the visible rows as GTK/GSK nodes; don't create labels or row widgets per byte, and avoid using `GtkColumnView` for the grid. `GtkColumnView` builds a cell widget per visible row/column and its `scroll_to()` is only available since GTK 4.12; the target includes older GTK 4.6/4.8. Cache a ring of Pango row layouts and attribute lists, keyed by row offset/content, so a one-row scroll reshapes only the entering row. Keep cell geometry monospace and viewport-local.

Use a `GtkAdjustment` whose value/upper/page size are **row indices**, not absolute pixel positions or byte offsets. `f64` represents the row counts of typical few-hundred-MB files exactly; the bigger risk is widget geometry limits if file size is represented as a giant pixel-height child. Start with a bare `GtkScrollbar` wired to the adjustment; implement `GtkScrollable` later if kinetic scrolling or integration calls for it. Keyboard focus/caret, hit testing, accessible role/children, and selection are part of the custom widget's work, not freebies.

All disk I/O, search, plugin calls, and potentially-large copy/export operations stay off the GTK main thread; UI updates return through the GLib main context. Target GTK 4.0 APIs only (custom snapshot, layout rendering, clipping, adjustment are available since 4.0).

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

### Plugin model (WASM Component Model)

Plugins extend file-type recognition, selection inspection/decoding, named views, commands, and batch transforms. Keep plugins away from the raw filesystem by default.

**Suggested WIT surface (design sketch, not committed ABI):**

```wit
package hexforge:plugin@1.0.0;

interface host {
  record byte-range { offset: u64, length: u32 }
  resource document-view {
    len: func() -> u64;
    read: func(offset: u64, max: u32) -> result<list<u8>, io-error>;
    selection: func() -> option<byte-range>;
  }
  record command { id: string, label: string, shortcut: option<string> }
  record plugin-info { id: string, name: string, version: string, api: string }
  // Plugin exports are invoked on a worker; results are immutable data/commands.
}
```

Rules:

1. No direct file, network, process, or environment access in the default capability set. No WASI filesystem/preopens for inspection plugins.
2. A read-only document resource exposes bounded, batched reads; one host call per byte/cell is forbidden. Maximum read payload and number of calls per task are configured.
3. Mutations are explicit host commands returning a proposed patch; the core validates ranges and routes changes through undo. Plugins cannot write around undo.
4. A plugin manifest declares stable ID, version, API version range, component file hash, requested capabilities, and entry points. Unknown capabilities deny by default.
5. Do not link WASI by default; no WASI imports means no filesystem/network/environment access unless explicitly exposed by the host. A Wasmtime `Store` limiter should cap each guest linear memory, tables, instances, and stack; app-level limits must also cap host buffers and concurrent plugins. These resource limits do not equal a strict process RSS cap.
6. Instantiate and call on a worker thread; use epoch interruption for a wall-clock backstop and/or fuel for deterministic work budgets, with bounded output sizes and invocation counts. Keep GTK responsive and show plugin failures without taking down the editor.
6. Use a background worker pool and bounded result channel; cancellation is per invocation. Never instantiate or execute a guest from the GTK draw callback.
7. Version host interfaces semantically. Keep `plugin-api@1.x` backwards compatible; newer host APIs coexist until telemetry/opt-in policy supports migration. Don't claim arbitrary old/new Wasmtime component ABI compatibility.
8. Treat plugins as untrusted code; signing/registry/trust policy can be added later. For v1, local plugin install is explicit and displays permissions.

**Component model vs core modules:** the Component Model/WIT gives typed, versionable interfaces and resource handles; verify its Wasmtime maturity and build footprint before committing. A minimal core-Wasm ABI with one batched `analyze(ptr,len)` call is the fallback if component tooling or package size is unacceptable. WASI is not needed for a no-filesystem plugin.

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
| Idle resident memory, read-only 256 MiB file | < 100 MiB RSS target | process RSS; mmap RSS counted separately |
| Plugin call on a 1 MiB selection | < 100 ms typical; bounded timeout | sample plugin, including copying and host-call costs |

Do not use a single “GB/s” number without saying whether the file was in page cache. Benchmark first-hit, full no-match, cold cache (only when responsibly measurable), cancellation, and CPU/thread count. Test on repeated data and a random-ish corpus so the results don't overfit one byte distribution.

---

## 4. Linux compatibility and packaging

The initial request “glibc 2.28+” is not a safe promise for a GTK4 app built on a current distro. GTK4 libraries must exist on the user's system (or be bundled, which is not the normal GTK deployment model), and symbols in the linked GTK runtime have their own floor. Treat distro support as a **tested matrix**, not a glibc integer alone.

### Recommended first release support statement

- x86_64 only; Linux desktop with GTK 4 installed; target Ubuntu 22.04 (GTK 4.6), Debian 12 (GTK 4.8), and RHEL 9/AlmaLinux 9 (GTK 4.12) by restricting calls to GTK 4.0 APIs. Their glibc versions are respectively 2.35, 2.36, and 2.34.
- Build the primary system-linked binary against a glibc 2.34 sysroot/base (e.g. AlmaLinux 9), then test it on each target. Ubuntu 22.04's GTK 4 package itself declares a libc6 >= 2.34 dependency, so glibc 2.28 is not a realistic system-library floor here.
- Also produce an AppImage (or equivalent bundled GTK runtime) as an experiment for wider reach; AppImage does not automatically make every GTK/display/font stack portable and must be tested separately.
- Flatpak is optional, not primary, because sandboxed access to arbitrary binary files and devices can frustrate this use case. If offered, request filesystem access narrowly and document limitations.
- Native packages: Debian/Ubuntu `.deb`, Fedora/RHEL-family RPM only after packaging demand; otherwise AppImage + tarball are sufficient for v1.
- Include SHA-256 checksums, signed release artifacts, SBOM, reproducible build recipe, and a portable unpacked tarball.
- Do not claim ARM64 until CI, a real GTK desktop test, and artifacts exist. Keep code portable and add it as a tested target later.

### Why GTK4 narrows support

GTK4 is a separately installed native library and isn't present on Ubuntu 20.04 or Debian 11. GTK 4.0 APIs are sufficient for the custom view; package versions confirm GTK 4.6 in Ubuntu 22.04 and GTK 4.8 in Debian 12, while RHEL 9 has GTK 4.12. GTK4 on Ubuntu 22.04 itself declares libc6 >= 2.34. Building against old glibc does not manufacture GTK4 on the user's system.

If Ubuntu 20.04/Debian 11 support is a hard requirement, GTK4 should be reconsidered before UI work: options include GTK3 (older distro presence, but legacy toolkit), or a Rust GUI toolkit with a bundled runtime. An AppImage may help but must prove GTK/font/display compatibility, not just glibc compatibility. Source evidence includes [Ubuntu Jammy's GTK4 package](https://packages.ubuntu.com/jammy/libgtk-4-1) and the [GTK Snapshot API docs](https://docs.gtk.org/gtk4/method.Snapshot.append_layout.html).

### Release matrix

| Tier | Target | Delivery | Validation |
|---|---|---|---|
| Primary | Ubuntu 22.04/24.04, Fedora current/N-1, Debian 12 | AppImage + tarball; `.deb`/RPM if automation exists | GUI launch, open/edit/save/search, Wayland + X11 |
| Secondary | Debian 11 / Rocky or Alma 9 | AppImage (subject to runtime) | launch + smoke test; document missing features |
| Future | ARM64; older glibc distributions | separate artifacts | only claim after CI + hardware/VM test |

---

## 5. Milestones and gates

### M0 — Resolve support policy (1–2 days)

- Confirm whether 2022-era distros are acceptable or whether old GTK3-era systems are mandatory.
- Confirm target architecture(s), file size ceiling, and whether block devices are in v1.
- Freeze GTK4 minimum API version and release formats.
- Output: support contract and distro CI list.

**Gate:** do not promise a glibc minimum that hasn't been built and tested in a container plus target distro.

### M1 — Core performance spike (2–4 days)

- Finish `hexcore` crate: byte sources, read cache, row formatting, search, cancellation, correctness tests.
- Bench random page jumps, 60-row redraw formatting, early/late/not-found search at 64/256/512 MiB; test 1/2/4/6 threads and warm/cold cache separately.
- Test 1-byte, 2-byte, 16-byte, ASCII and boundary-crossing patterns.
- Output: checked-in benchmark source + recorded environment/results in `benchmarks/BASELINE.md`.

**Gate:** targets above are met or revised with explanation; no match boundary omissions; cancellation and stale-result handling pass tests.

### M2 — GTK vertical slice (4–7 days)

- GTK app opens a file and displays offset/hex/ASCII with virtual scrolling.
- Key navigation, click-to-place cursor, goto offset, page-up/down, search bar (first-match path), status bar.
- Headless test with Xvfb + software renderer for smoke/screenshot CI, and one real Wayland/X11 manual pass.
- Output: first useful binary and screenshot tests.

**Gate:** no per-byte GTK widgets; 60-row view redraw below 16 ms including Pango; page changes don't touch data outside visible pages.

### M3 — Editing safety (4–6 days)

- Dirty-page overlay, nibble editing, selection/copy/paste, undo/redo, save-as and atomic replace.
- File-change conflict detection and clear unsaved-change prompt.
- Open unknown files read-only by default; only ordinary regular files are editable in v1.

**Gate:** fault-injection tests for short reads/write failures, save interruption, external replace, and undo invariants. Test never modifies source until explicit save.

### M4 — Search and analysis UX (3–5 days)

- Previous/next, wrap option, match count/progress, search history, ASCII/hex parser, cancellation.
- Byte inspector and bookmarks; preferences and shortcuts.

**Gate:** UI remains responsive during full scan on 256 MiB; exact offsets and wrap semantics documented.

### M5 — Plugin host and example (5–8 days)

- Freeze v1 WIT API; create a sample plugin (e.g. ELF header inspector or endian-aware selection decoder).
- Host worker pool, permission manifest, memory/fuel/epoch limits, cancellation/timeouts.
- Test trap, infinite loop, oversized output, invalid patch, panic, unsupported API version, and plugin disable.

**Gate:** plugin cannot read filesystem/network without an explicitly added capability; malicious test modules cannot block GTK or corrupt the document.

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
| GTK4 minimum distro much newer than “as many Linux versions as possible” | Confirm 2022-era minimum; AppImage can widen reach but must be proven. Reconsider GTK3 or alternate toolkit now, not after UI work. |
| GTK4 main-thread drawing stalls on text shaping | Custom virtual view, cached Pango layout, fixed monospace geometry; profile on real target hardware. |
| mmap can SIGBUS if another process truncates the file | Use only for read-only stable ordinary files; switch to pread/dirty overlay for editing; detect metadata change; document external-mutation limitation. |
| Search reads entire file from storage | Return near-cursor result first; chunked worker scan, progress/cancel; benchmark cold vs warm. |
| WASM/Wasmtime bundle size and startup costs | Measure minimal configuration; instantiate worker lazily; reuse instances cautiously; use core-Wasm ABI fallback if component runtime is too costly. |
| Plugin call floods UI with copied bytes | Batch range reads and immutable result structures; no per-byte host calls or per-frame guest calls. |
| Save atomicity differs across filesystems | Save-as + temp/rename for regular files, preserve metadata, verify and recover; block devices deferred. |
| User assumed older distros than the selected GTK4 stack | Clarify minimum target before M0; test actual GTK packages and glibc floor. |
| Current machine is headless and lacks GTK4 dev files/sudo | Core benchmark can run here; GUI build needs another CI runner/dev machine or a user-managed GTK SDK environment. Don't claim GUI verified based on this host. |

### Decisions still needed (ask before M0)

1. Is Ubuntu 22.04 / Debian 12 / Fedora 40-class support acceptable, or must older GTK3-era distros be supported?
2. Which architecture(s) in v1: x86_64 only, or ARM64 too?
3. Is editing block devices a requirement, or should v1 explicitly be ordinary files only?
4. Is insert/delete/resize needed in v1, despite the current overwrite-only scope?
5. Should WASM plugins be downloadable from a registry, or local files only for the first release?

---

## 8. Next action

Run the headless `hexcore` tests and benchmark, fix correctness/performance defects, and record actual results. In parallel, settle the GTK distro floor and measure Wasmtime plugin costs against a sample component. Only after the benchmark gate passes should the GTK vertical slice begin.

---

## Appendix A — Initial spike files

- `crates/hexcore/src/buffer.rs`: mmap read source + bounded 64 KiB pread page cache.
- `crates/hexcore/src/search.rs`: SIMD byte search, chunk-boundary handling, cancellation, parallel scan.
- `crates/hexcore/src/format.rs`: reusable row formatter.
- `crates/hexcore/src/bin/bench.rs`: random row formatting, viewport formatting, and basic search microbenchmark.

The initial spike is exploratory, not production-ready. Review correctness and edge cases before relying on its numbers. Its synthetic uniform data and warm mmap do not represent cold storage or arbitrary search workloads.

## Appendix B — Verified references and preliminary measured spike

### GTK4

- Ubuntu 22.04 ships GTK 4.6.9; its runtime package declares `libc6 >= 2.34`: [Ubuntu Jammy libgtk-4-1 package page](https://packages.ubuntu.com/jammy/libgtk-4-1).
- GTK4 `GtkSnapshot.append_layout` is in the GTK 4.0 API: [GTK docs](https://docs.gtk.org/gtk4/method.Snapshot.append_layout.html).
- GTK text/rendering and distro matrix details are based on the completed GTK4 research report; re-verify the exact secondary distro release versions before publishing a support promise.

### Core microbenchmark (preliminary, not a release claim)

### Wasmtime plugin sandbox

- Wasmtime's current release page at the time of research listed stable v48.0.11 (2026-12-04); release docs may track a newer development version, so pin exact tested versions and follow security releases: [latest release](https://github.com/bytecodealliance/wasmtime/releases/latest).
- Component Model embedding and WIT-generated bindings are documented under [Wasmtime Component API](https://docs.wasmtime.dev/api/wasmtime/component/index.html); the Wasmtime [stability tiers](https://docs.wasmtime.dev/stability-tiers.html) list the Component Model as Tier 1. Treat that as Wasmtime's own runtime support status, not proof every guest language/toolchain is equally mature.
- The official [WASI P2 plugin example](https://docs.wasmtime.dev/wasip2-plugins.html) demonstrates components with a minimal/no-capability host interface. For this editor, do not add `wasmtime-wasi` or link WASI imports unless a feature explicitly requires them.
- [Wasmtime security model](https://docs.wasmtime.dev/security.html): external interaction comes through explicit imports; linear memory is isolated and bounds-checked.
- [StoreLimitsBuilder](https://docs.wasmtime.dev/api/wasmtime/struct.StoreLimitsBuilder.html) and [`Store::limiter`](https://docs.wasmtime.dev/api/wasmtime/struct.Store.html) can cap guest memory/tables/instances. Also cap host allocations, plugin concurrency, and input/output sizes; guest-memory limits do not impose a complete process RSS limit.
- [Interrupting Wasm](https://docs.wasmtime.dev/examples-interrupting-wasm.html) documents deterministic fuel interruption and wall-clock-driven epoch interruption. The current docs mention around 10% overhead for epochs as an approximate measurement, not a universal benchmark. Use worker threads, fuel/epoch budgets, and bounded host functions; benchmark actual plugin workload rather than promise a fixed call latency.
- No reliable universal host↔guest-call or instantiation latency was found. Keep module/component compilation off the interactive path where possible; lazily compile/cache components, and measure startup + call + data-copy overhead using the real sample plugin.

### Core microbenchmark (preliminary, not a release claim)

Environment: Ubuntu 26.10 x86_64 VM, kernel 7.3.0-11, 6 vCPUs, Rust 1.100.1, release profile, synthetic 256 MiB file filled with repeated `0x41`, mmap/page cache warm. This is a formatter/search microbenchmark only—no GTK/Pango draw and no disk-cold claim.

| Test | Result | Caveat |
|---|---:|---|
| 10,000 random row formats | 1.13 µs/row | Formatter only, mapped synthetic uniform data |
| 60-row formatter loop | 1.04 µs/page | Does not include GTK snapshot/text shaping |
| Near hit (offset 1 KiB) | 0.013 ms | In-memory, warm cache; not general UI latency |
| Late hit | 5.68 ms | Full-file data already warm |
| Not found | 6.39 ms | Synthetic repeated data is especially favorable; SIMD may short-circuit many candidate bytes |

Initial tests revealed chunk/prescan boundary and globally non-overlapping count bugs; fixes and regression tests now cover those cases. `SearchEngine.threads` is not wired to a local Rayon pool, so the benchmark did **not** compare 1/2/4/6 worker settings. Treat these numbers as a prototype datapoint only. Next benchmark must use random-ish data, include correctness oracles, and measure multiple patterns/hit positions before recording a baseline.
