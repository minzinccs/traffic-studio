# Traffic Studio — Agent & Subagent Rules

Applies to `H:\Zstudio\tech stuff\coding helper\traffic-studio`. **All subagents working on this repo MUST read and follow these rules.**

## Stack & Scope
- **Target**: Windows desktop app first (local-first, no cloud login/telemetry).
- **Stack**: **Tauri 2 (Rust)** + **React / TypeScript / Vite** + Python `engine-sidecar` (`mitm_adapter.py`). Do not introduce Flutter/Dart into the PC app.
- **Originality**: Keep visual design original; do not include Reqable assets or source code.

## Multi-Session & Subagent Tracking (`../my-roadmap/traffic-studio/`)
All ongoing job tracking lives in `../my-roadmap/traffic-studio/` (do **not** scatter new handoff/worklog files inside `traffic-studio/`):
1. **`STATUS.md`**: Update at the start/end of every session with current version, active branch, blockers, and last verified checks.
2. **`TODO.md`**: Contains **only** active/upcoming tasks for the current session.
3. **`DONE.md`**: After completing or verifying a task, **move** it from `TODO.md` to `DONE.md` (with date and verification note).
4. **`changelog/` & Versioning (`VERSION`)**:
   - Track version in `VERSION` using **SemVer** (`MAJOR.MINOR.PATCH`): `PATCH` for fixes/tweaks, `MINOR` for new features, `MAJOR` for breaking/milestone releases.
   - Log ongoing changes in `changelog/unreleased.md`. On release, promote entries into `changelog/vX.Y.Z.md`, bump `VERSION`, and reset `changelog/unreleased.md`.

## Architecture & Code Rules
- Put features in `src/features/<feature>/` (small public `index.ts`, types, components, styles). Keep `src/App.tsx` for shell/routing only.
- Keep `src/domain/` for shared types and `src/data/` for sample fixtures; never leak raw proxy engine objects into React components.
- Route all Rust commands/events through `src/bridge/`; never call global Tauri APIs directly in UI components.
- Keep UI states honest: actions without a working backend must be clearly labeled or disabled; never present synthetic data as real capture.
- Preserve keyboard/mouse accessibility (accessible names/tooltips on icon buttons, visible focus states).
- Any proxy listener exposed beyond localhost requires explicit authentication and clear UI state.

## Verification & Git
- Run `npm run build` after TypeScript/UI changes; run `node tests/diagnostic-log.mjs` or `cargo test` (in `src-tauri/`) when touching diagnostics/Rust.
- **Diagnostics**: App runtime logging is covered by `src/features/diagnostics/diagnosticLog.ts` + `tests/diagnostic-log.mjs` and `src-tauri/src/platform/native_log.rs`.
- **Git**: Do **not** push or publish unless the user explicitly confirms. Split commits logically by topic/content.
