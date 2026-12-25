# Agent guide for Verso

## Start here

- **Code changes:** read the affected code and its `//!` module comment. For a split module, use `rg -n '^//!' <dir>` to find the child that owns the behavior; its parent holds shared types.
- **Build, simulator, or release:** use [CONTRIBUTING.md](CONTRIBUTING.md#1-setup) for setup and commands, and [CI](.github/workflows/ci.yml) for the checks. For headless UI captures, start with `scripts/capture-*.py` and the shared [simulator helper](scripts/sim.py).
- **Design or cross-module change:** read the relevant section of [architecture.md](docs/architecture.md). For user-visible behavior, read [user-guide.md](docs/user-guide.md); for hardware and firmware, read [kindle-notes.md](docs/kindle-notes.md). List headings before reading a long doc.
- **External behavior:** verify claims about KOReader, Amazon's reader, hardware, or a library against source and Kindle notes first, then external docs if needed. Flag anything you could not verify.
- **Named plan:** read that plan, keep its status markers current, and record consequential choices under “Decision / Why” after explaining the tradeoff. Only open other plans, archives, or research when asked.

## Invariants

- **Worker ownership:** keep engine, disk scans, and network I/O off the UI thread. Before changing book opening, fonts, or worker lifetimes, read the [cross-module rules](docs/architecture.md#6-cross-module-rules) for crengine ownership, generations, prelayout, font registration, and `Store` self-cycles. Before changing dictionary I/O, check the `verso-dictionary` ownership in the [worker table](docs/architecture.md#3-threads-and-child-processes).
- **Persistence:** only `Reader::after_present()` queues a presented page. Follow the [position-writer ordering rule](docs/architecture.md#position-writer-ordering-rule-storepositionrs) for book writes and flush barriers. Use `store::atomic_bytes` for durable writes; update annotations by writing a new record and swapping the manifest. Keep existing books, settings, reading state, and annotations compatible across updates.
- **Platforms:** `crates/verso` builds as `desktop`, `kindle` or `kobo`; device checks stay in `platform/`.
- **Interface text:** user-visible strings live in `crates/verso/locales/*.ftl`. Change only `en.ftl` with the code; other languages may lag and show English, so don't machine-translate new text into them. A message whose meaning changes gets a new ID, and a removed one is deleted from every locale file.
- **E-ink refresh:** screens redraw and `FrameDiff` finds damage. Widgets hint and screens force refreshes; presentation stays outside screens. Keep regions tight and consult the [waveform rules](docs/architecture.md#4-drawing-damage-tracking-and-e-ink-refresh) before changing when `Fast`, `Ui`, or flashing modes run.
- **Bundled code:** leave `third_party/` unchanged; patch a build-time copy as `CRENGINE_FIXES` does. Ask before changing a submodule pointer. Check license compatibility and update [NOTICE.md](NOTICE.md) for new vendored assets or code.

## Verify and commit

- **Code:** run targeted tests while editing, then `cargo test --locked`, `cargo clippy --locked --all-targets -- -D warnings`, and `cargo fmt --check` before committing. Add `cargo kindle-build --locked` for Kindle-only changes, and both it and `cargo kobo-build --locked` when `platform/` changes. Run `scripts/test-launcher.sh` after changing `dist/kindle/verso/verso.sh`, and `scripts/test-package.sh` after changing packaging or release components. Docs-only changes need no code checks.
- **Tests:** use one test per rule at the lowest level that demonstrates it. Extend a scenario before adding a similar one. Reuse `scripts/sim.py` and `scripts/perf/redraw.py` for captures and timings. Capture changed UI in one orientation unless the layouts differ. Use the device only for hardware-dependent checks such as touch, refresh, integration, or a performance target.
- **Commits:** keep bug fixes and completed plan phases self-contained; commit phase status updates in `notes/` separately. Record decisive checks and measurements in the commit body. Keep fork-specific guidance in a standalone commit; omit it from branches intended for upstream PRs. Ask before pushing or rewriting history.
- **Worktrees:** run dependent plan phases and Kindle/emulator work sequentially in the same checkout. For independent work, use `scripts/worktree-create.sh <name>` and `scripts/worktree-remove.sh <name or path>` so the checkout has the local submodules and shared notes. Claude Code uses its worktree hooks instead (see [CLAUDE.md](CLAUDE.md)).

## On the Kindle

`ssh kindle` is someone's reading device. Follow `notes/skills/verify/` for readiness and cleanup when available. If it is absent, ask before device writes rather than guessing the procedure.

- For device work, `scripts/kindle-awake.sh on|off|status` controls the idle sleep and `scripts/kindle-screenshot.sh` captures the screen.
- Keep the user's books, settings, and reading state intact. Use isolated state under `/mnt/us/verso/<name>-check`.
- Write only under `/mnt/us/verso`, `/mnt/us/extensions/verso`, `/tmp`, or to `/mnt/us/documents/Verso.sh`. Framebuffer writes to `/dev/fb0` and touches to `/dev/input/event1` while Verso has grabbed it are allowed. Never run `mntroot`, `dd`, a factory reset, or a firmware update; leave `/var/local`, `/etc`, and jailbreak files alone.
- Let Verso's launcher pause and resume Amazon's UI; neither Rust nor manual commands may signal those processes. Stop Verso or KOReader cleanly with `SIGTERM` when needed. After device verification, leave the Kindle UI running, awake mode off, and the verified build installed (`scripts/deploy.sh --no-run`).

## Keep documentation at its source

- Put cross-module rules in `docs/architecture.md`, module internals in `//!`, and surprising constraints beside the code. Keep `docs/architecture.md` and `docs/kindle-notes.md` near 400 lines each; trim before expanding. Put reader-facing behavior, defaults, and limits in `docs/user-guide.md`, not implementation details or release history.
- Put private plans, write-ups, and rejected options in `notes/`, a separate gitignored repo that may be absent. Commit there with `git -C notes`; never link private notes from public files. When a plan is complete, update the affected public docs, move the plan to `notes/archive/`, and list it in the archive README.
