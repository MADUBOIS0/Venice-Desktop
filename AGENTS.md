# AGENTS.md

Guidance for coding agents working in this repository.

## Overview

**Venice Desktop** is a lightweight, open-source, telemetry-free desktop client for the
[Venice.ai](https://venice.ai) API, in the spirit of Claude Desktop. It offers chat, a code
agent, web search, image/video/music generation, voice, end-to-end encryption, PDF handling
and MCP servers.

- **Stack**: [Tauri 2](https://tauri.app) + Rust backend + TypeScript frontend (no UI framework).
- **UI layer**: `src/` — TypeScript, Vite, plain DOM (no React/Vue).
- **Backend layer**: `src-tauri/` — Rust, all network calls and OS integrations.
- **E2E tests**: `e2e/` — real app driven by `tauri-driver` (WebDriver) against a fake Venice
  server and real `sshd`.

## Commands

Install dependencies (Node.js ≥ 20 and stable Rust required):

```bash
npm ci
```

Development (Vite dev server + Tauri window):

```bash
npm run tauri dev
```

Build the production installers (output in `src-tauri/target/release/bundle/`):

```bash
npm run tauri build
```

Frontend type-check and bundle only:

```bash
npm run build        # tsc --noEmit && vite build
```

Rust checks (run inside `src-tauri`):

```bash
cargo clippy --all-targets -- -D warnings
cargo test
```

End-to-end tests (Linux; `tauri-driver` + WebKitWebDriver):

```bash
npx tauri build --debug --no-bundle   # build the debug app first
xvfb-run -a npm run test:e2e
```

### Linux prerequisites

```bash
# Debian / Ubuntu
sudo apt install libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libssl-dev libasound2-dev build-essential
# Fedora
sudo dnf install webkit2gtk4.1-devel libappindicator-gtk3-devel librsvg2-devel openssl-devel alsa-lib-devel
```

## Architecture

### Frontend (`src/`)

- `main.ts` — startup, keyboard shortcuts, language/theme init.
- `state.ts` — shared DOM references (`el`), global `state`, `$()` selector helper.
- `ui.ts` — toast, theme, clipboard, model list rendering.
- `sidebar.ts` — conversation list, search, projects, Chat/Code mode tabs.
- `chrome.ts` — top bar and composer (Web/Image/Video/Music toggles, aspect, seed, MCP…).
- `thread.ts` — message rendering, welcome screen, citations, branch navigation.
- `run.ts` — sending, the agent loop (streaming, tool approvals, context, compaction),
  image/video/audio generation, image transforms.
- `agent.ts` — system prompts, API message conversion, approval policy, tool cards.
- `api.ts` — typed IPC calls to the Rust backend (all `invoke` wrappers).
- `settings-ui.ts` — settings window; `plan.ts` — Venice plan/usage; `updates-ui.ts` — updates.
- `projects-ui.ts` — projects (instructions, reference files); `git-ui.ts` — Git panel;
  `ssh-ui.ts` — SSH servers; `dictation.ts`, `voice-ui.ts`, `speech.ts` — voice features.
- `lightbox.ts`, `gallery-ui.ts`, `characters-ui.ts`, `templates-ui.ts`, `attachments.ts`,
  `branches.ts`, `budget.ts`, `usage.ts`, `markdown.ts`.
- `i18n.ts` — **all user-facing strings** live here (FR/EN dictionaries).

### Backend (`src-tauri/src/`)

- `lib.rs` — Tauri commands, keychain, cancellation, PDF/images/voice plumbing.
- `venice.rs` — HTTP client: streaming chat, models, search, transcription, TTS, images, balance.
- `tools.rs` — tool registry and execution; `workspace.rs` — code tools confined to the project folder.
- `mcp.rs` — MCP client (stdio + HTTP, dual protocol generation).
- `storage.rs` — atomic JSON storage, Markdown export, full-text search.
- `vault.rs` — local encryption (XChaCha20-Poly1305, key in keychain); `e2ee.rs` — end-to-end
  encryption (TDX attestation, ECDH secp256k1, AES-GCM); `backup.rs` — passphrase-encrypted backup.
- `semantic.rs`, `textsearch.rs`, `knowledge.rs` — semantic/keyword search and project reference files.
- `plan.rs` — Venice plan, balances, limits; `audio.rs` — microphone capture.
- `target.rs`, `ssh.rs` — local or remote project folder (OpenSSH); `askpass.rs` — SSH passwords/2FA.
- `git.rs`, `shell.rs` — Git operations and shell selection.

### E2E (`e2e/`)

- `harness.mjs` — drives the built app via WebDriver.
- `mock-venice.mjs` — fake Venice API (including a simulated E2EE enclave).
- `ssh-servers.sh` — local `sshd` test instances.

## Conventions

### TypeScript

- No framework; direct DOM manipulation. Prefer small modules over new dependencies.
- **Every user-facing string must go through `t(key)` from `./i18n`** (or `data-i18n*`
  attributes in `index.html`). Add the key to `src/i18n.ts` in both `fr` and `en`. Never
  hardcode user-visible text.
- Locale-dependent formatting (dates, numbers, tokens, costs) uses `locale()` from `./i18n`.
- Follow the existing style: `const $ = <T extends HTMLElement>(sel) => document.querySelector(sel) as T;`,
  typed `el` map in `state.ts`, small exported functions.
- `package.json` scripts: `dev` (vite), `build` (`tsc --noEmit && vite build`), `tauri`,
  `test:e2e`. There is no ESLint/prettier config — match surrounding code manually.

### Rust

- Error handling returns `String` errors (`type R<T> = Result<T, String>` in `storage.rs`).
- Serde structs use `#[serde(rename_all = "camelCase", default)]` to match the TS `Settings`.
- `clippy --all-targets -- -D warnings` must pass in CI — no warnings allowed.
- Keep the same module layout; add new Tauri commands in `lib.rs` and wrap them in `api.ts`.

### i18n

- `src/i18n.ts` is the single source of truth for UI strings. Structure:
  `key: { fr: "...", en: "..." }`. `t(key, vars?)` interpolates `{name}` placeholders.
- Static HTML strings use `data-i18n`, `data-i18n-placeholder`, `data-i18n-title`,
  `data-i18n-aria`; dynamic strings call `t()`.
- Language is a persisted setting (`state.settings.language`, `"fr" | "en"`, default `"fr"`),
  applied at startup and live via the Settings → General selector.

## Pitfalls

- **Do not hardcode user-visible strings** outside `src/i18n.ts`; the app is bilingual.
- **Name collisions with `t`**: several handlers use a local variable named `t` for the event
  target. Always rename such locals (`target`, `sel`, `inp`…) before importing `t` from i18n.
- **Remotes / merge policy** : never open a merge/pull request against the upstream
  `r0mish/Venice-Desktop` repository (`origin`). All work is merged on the personal fork
  `MADUBOIS0/Venice-Desktop` (`mine`) only.
- **Code agent confinement**: tools in `workspace.rs` must refuse `..`, absolute paths and
  symlinks that escape the project folder — preserve this behavior.
- **Privacy defaults**: private models only, Venice system prompt off, encryption on, safe mode
  on. New features must not weaken these defaults.
- **E2EE models** support text only (no tools/web search/images) — do not add tool access.
- **Network calls belong in Rust** (system cert store); the API key is never exposed to the
  WebView. `fetch_url` must keep blocking local-network addresses.
- The E2E job can be flaky under CI load (timed assertions); a failure there is not necessarily
  caused by your change — re-run before assuming a regression.
- The release workflow only publishes versions never published before (keyed on
  `src-tauri/tauri.conf.json` `version`). Bump it when cutting a release.
