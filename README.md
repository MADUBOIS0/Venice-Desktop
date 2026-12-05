# Venice Desktop

A **lightweight, open-source, telemetry-free** desktop client for the [Venice.ai](https://venice.ai) API, in the spirit of Claude Desktop: chat, **code agent**, **web search**, **images, video and music**, **voice**, **end-to-end encryption**, **PDF** and **MCP servers**. macOS, Windows and Linux.

> Independent project, not affiliated with Venice.ai. Derived from [Mistral Desktop](https://github.com/r0mish/Mistral-Desktop) (same Tauri 2 + Rust architecture).

![Chat](docs/screenshot-chat.png)

## Why Venice

Venice runs many of its open-weight models (GLM, Qwen, DeepSeek, Llama, Venice Uncensored…) **without retaining requests**. The client shows, for each model, whether it is:

- **private**: run by Venice, no retention (default option: only these models are offered);
- **◐ anonymized**: a third-party provider's model (OpenAI, Anthropic, Google, xAI…), requests relayed without your identity, but subject to that provider's rules. Can be shown via Settings → General → Privacy.

## Features

### Chat
- **Streaming** responses, stop at any time (■ button or `Esc`)
- **Markdown** rendering: tables, lists, syntax-highlighted code blocks with a "Copy" button
- **Reasoning** from models that publish it (`reasoning_content` or ` thinking` tags) in a collapsible block
- Attachments: **images** (vision models), **PDF** and **text/code files**, via button, drag-and-drop or paste
- Model list from the API: name, context, pricing, vision, reasoning, "uncensored"; **Automatic** model = the one recommended by Venice
- Local history: **full-text search**, rename, delete, grouped by date; edit a message, regenerate a response
- **Multiple saved system instructions** (role, tone, format…), selectable per conversation from the top menu, one default for new conversations
- **Venice characters**: "Choose a character…" in the instructions menu, search the public catalog; the character replaces your instructions for the conversation
- **Message library**: type `/` in the input area to insert a saved template (Settings → General)
- **Reasoning effort** (low / medium / high) for models that offer it
- **Message versions**: editing a question or regenerating a response creates a branch; ‹ 1/3 › arrows to navigate versions
- **Compare two models**: second model chosen in the composer, side-by-side responses, "Keep" the one that serves as context going forward
- Temperature, max tokens, **Markdown export** (with sources)
- **Read aloud** of responses (speaker button, Kokoro by default, French voice `ff_siwis`)

### End-to-end encryption (E2EE)
Models marked **🔐 E2EE** run in a hardware enclave (Intel TDX + NVIDIA GPU): even Venice cannot see your messages.
- **Attestation verified locally** before the first send: valid TDX quote type, enclave out of debug mode, **your nonce** and **the enclave key** bound to the quote (REPORTDATA), Venice's verification results checked
- Each message is **encrypted on your machine** for the enclave key (ECDH secp256k1, HKDF-SHA256, AES-256-GCM); the response arrives encrypted for an ephemeral client key and is only decrypted locally
- Text only: no tools, web search or images (the enclave does not relay them)
- Limitation: the Intel certificate chain is not re-verified locally (nonce/key binding only)

### Image generation
**Image** button in the input area (Chat tab): your messages become image descriptions.

![Images](docs/screenshot-image.png)
- Venice image models (API list), **aspect ratio** chosen in the input area (1:1, 16:9, 9:16…, or the ratios imposed by the model)
- **1 to 4 variants** per generation, **seed** displayed and reusable to reproduce an image
- Negative prompt, **safe mode** (blurring of adult content, on by default), hidden watermark
- **Viewer** on image click: zoom with wheel, click or `+`/`−`, actual size (`1`), pan with mouse
- From the viewer: **upscale** (×2, ×4), **background removal** (transparent background), **edit by prompt** ("replace the sky with a sunset")
- **Gallery** of all generated images, with access to the original conversation
- Regenerate, **save** the image (native "Save as" dialog); images stored in the conversation, encrypted like the rest

### Video and music
**Video** and **Music** toggles in the input area: duration, aspect ratio, resolution, sound, lyrics or instrumental depending on the model. The **estimated cost** is shown before sending; generation runs in a queue with progress tracking, then the file is **retrieved and deleted from Venice**, kept encrypted locally and exportable.

### Voice
- **Voice conversation**: hands-free mode, end-of-sentence detection, transcription, response read aloud, then listening again
- **Transcription of attached audio and video files** (optional segment timestamps)
- **Voice cloning** (Settings → Tools) from a short sample, usable for read-aloud

### Projects
Like Claude Desktop: grouped conversations that share **instructions** and **reference files** (text, Markdown, code, CSV, PDF).
- Selector at the top of the sidebar: filters conversations; new conversations are attached to the displayed project
- Project **working folder**: local folder or folder on an **SSH server**
- **Large projects** (beyond 60,000 characters): local BM25 excerpt search; only relevant passages are sent, and the model has a `search_project_files` tool
- **Semantic search** (optional, off by default, Settings → Tools): finds passages that answer the question even with no common word, combined with BM25 via rank fusion. File chunks are vectorized once by the Venice embeddings API (`text-embedding-bge-m3`, no retention); the index stays **encrypted on the machine** and only modified chunks are re-sent

### Web search
**Web** toggle in the input area. Four providers (Settings → Tools):
- **Venice** (default): search built into the API (`venice_parameters.enable_web_search`), triggered automatically by the model or on every message; **sources cited** with clickable numbered references
- **Brave via Venice**: `web_search` tool (the model formulates its queries, can run several), **no request retention** (ZDR)
- **Google via Venice**: same, anonymized requests
- **SearXNG** self-hosted

`fetch_url` reads pages from your machine; local network addresses (router, NAS, 10.x, 192.168.x…) are **blocked** to prevent a malicious page from making the model probe your LAN.

### Voice dictation
Microphone button (`Ctrl/⌘+Shift+D`, `Esc` to cancel): native microphone capture, transcription by Venice (**Parakeet v3** by default, 25 European languages; **Whisper large v3** optional, with custom language and vocabulary). Automatic fallback to Whisper if the chosen model is refused.
- Audio stays **in memory** (16 kHz mono WAV, never written to disk), 15 min max
- **Self-hosted transcription server** possible (any `/v1/audio/transcriptions`-compatible API: Speaches/faster-whisper, whisper.cpp, vLLM…); the Venice key is then never transmitted

### PDF
**Local** text extraction (nothing is sent for conversion). Since Venice offers no OCR, a scanned PDF is flagged: run it through a local OCR ([ocrmypdf](https://github.com/ocrmypdf/OCRmyPDF)) or attach screenshots to a vision model.

### Code agent (**Code** tab)

![Code](docs/screenshot-code.png)

A Claude Code-style agent works in a folder on your machine or an SSH server, with a tool-calling model (by default the one Venice recommends for code):
- Tools: `list_files`, `read_file`, `search_files` (regex, respects `.gitignore`), `edit_file` (exact replacement), `write_file`, `run_command`, `git_status`, `git_diff`, `git_log`
- **Colored diff** before each change, per-command approval
- Three permission levels per session: **Ask every time**, **Auto edits** (default, adjustable in Settings → Code), **Autonomous**
- **System access** ("System" button, off by default): files outside the project via absolute path (`/etc/fail2ban/jail.local`…), each write submitted for approval with its diff (except in Autonomous)
- Access **confined to the chosen folder** (`..`, absolute paths and symlinks pointing outside are refused)
- **Instruction files**: `AGENTS.md` (open standard), `VENICE.md` or `CLAUDE.md` at the root are read automatically on every task, locally and over SSH. If there are none, the agent can generate one
- **Shell**: bash on macOS/Linux; on Windows, Git Bash if installed, else PowerShell 7, else 5.1

### Remote SSH servers
**Code** tab → **SSH server…**: reading, search, editing, commands and git run remotely.
- **System OpenSSH client**: aliases, `ProxyJump`, keys and options from `~/.ssh/config` apply
- Authentication by **key/agent**, or **password + 2FA code** (TOTP, PAM keyboard-interactive); password optionally in the **system keychain**, never on disk or on the command line
- **Unknown host**: SHA256 fingerprints shown before any trust; changed host key flagged
- Reused connections (ControlMaster) on macOS/Linux; reliable termination of the remote process group

### Git
**⎇** button (`Ctrl/⌘+G`), locally and over SSH: branches, modified files and diff, stage/unstage/discard, **commit** with model-generated message, fetch/pull (`--ff-only`)/push, history.

### MCP servers
Configuration in the **Claude Desktop format** (Settings → MCP):

```json
{
  "mcpServers": {
    "files": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/Documents"]
    },
    "remote": {
      "url": "https://mcp.example.org/mcp",
      "headers": { "Authorization": "Bearer TOKEN" }
    }
  }
}
```

- **stdio** and **Streamable HTTP** transports, **MCP 2026-07-28** protocol with automatic fallback (≤ 2025-11-25)
- Each call requires your approval, with "Always allow this tool"
- Not supported: OAuth for remote servers (use an `Authorization` header), sampling, elicitation

### Agent tracking
- **Activity bar**: current phase, timer, step number; end-of-task summary with **Continue** button
- **Resilience**: automatic retry (5 times, `Retry-After` honored) on 429/5xx and network drops; 120 s silent stream aborted
- **Context gauge** and **automatic compaction** at 80% (model summary)
- **Usage**: tokens and estimated cost per conversation and per day, based on the **rates published by the API**, as Venice bills: input re-read from the **context cache** at the reduced rate, cache writes, "long context" rate beyond the model threshold. Each conversation sends its own cache key (`prompt_cache_key`) so the history re-sent at each agent step is read from cache
- **Venice plan**: gauge at the bottom of the sidebar (daily DIEM, subscription credits or balance), detail in Settings → Usage: balances usable by the key, daily reset, model tier and rate limits. With an optional **ADMIN key** (Venice reserves `/billing` for this key type): percentage of daily DIEM, plan credits consumed since the last renewal, **billed statement** per day and per model (7 to 90 days)
- **Alerts**: balance (USD + plan credits) below a threshold, estimated monthly budget exceeded (Settings → Usage)
- Signed **updates** (minisign), can be disabled

### Shortcuts
`Ctrl/⌘+N` new conversation · `Ctrl/⌘+1` / `2` Chat / Code · `Ctrl/⌘+K` search · `Ctrl/⌘+B` sidebar · `Ctrl/⌘+,` settings · `Ctrl/⌘+G` Git panel · `Ctrl/⌘+Shift+D` dictation · `Esc` stop

**Global shortcut** `Ctrl/⌘+Shift+Space` (configurable, Settings → General): brings the window to the foreground from any application, on a new conversation. On Wayland, the desktop may block global shortcuts.

## Privacy and security

| Point | Choice |
|---|---|
| Telemetry | None. Only unsolicited request: update check (`api.github.com`, no identifier), can be disabled. |
| Models | **Private only** by default (run by Venice without retention). Third-party models are flagged ◐ and hidden until you enable them. |
| Venice system prompt | Off by default (`include_venice_system_prompt: false`): only your instructions apply. |
| API key | **System keychain** (Keychain, Credential Manager, Secret Service/KWallet). Fallback: `VENICE_API_KEY` variable. Optional ADMIN key (statements): keychain too, or `VENICE_ADMIN_KEY`; used read-only on `/billing`. |
| Network calls | Made **on the Rust side** (system certificate store); the key is never exposed to the WebView. Destinations: the configured API URL, the optional SearXNG instance, pages read by `fetch_url`, your MCP servers, your transcription server. |
| Conversations | Local JSON files, never synced, **encrypted by default** (XChaCha20-Poly1305, 256-bit key in the keychain): conversations (including generated images), index, projects and `mcp.json`. Recovery key to back up in your password manager (Settings → General). |
| Backup | Export/import all data in a `.vdbk` file encrypted with a **passphrase** (Argon2id 64 MiB + XChaCha20-Poly1305, authenticated header), independent of the keychain: to switch computers. API key never included; data re-encrypted with the local key on import. |
| E2EE | 🔐 models: enclave attestation verified locally, messages encrypted before leaving the machine. See above. |
| WebView | Strict CSP (no remote resources, hence no tracking pixel), HTML sanitized by DOMPurify, links opened in the system browser. |
| Code agent | Allowed folders only via the native dialog or a validated SSH connection. ⚠️ In **Autonomous** mode, commands run with your permissions without confirmation: reserve for trusted projects. |
| Voice | Microphone open only during recording or voice conversation; audio in memory. Speech synthesis played in memory, never recorded. |
| Generated media | Videos and music deleted from Venice upon retrieval (`delete_media_on_completion`), stored encrypted locally. |
| Self-hosting | Configurable API URL: any OpenAI-compatible server (vLLM, Ollama, llama.cpp…), e.g. `http://localhost:11434/v1`. Plain HTTP only accepted on `localhost`. With SearXNG, local PDF extraction and a local transcription server, **100% local** operation is possible (images, speech synthesis and built-in search require the Venice API). |

Local paths:

| OS | Data (conversations, allowed folders) | Settings (`settings.json`, `mcp.json`) |
|---|---|---|
| Linux | `~/.local/share/dev.r0mish.venice-desktop/` (+ `projects/`) | `~/.config/dev.r0mish.venice-desktop/` |
| macOS | `~/Library/Application Support/dev.r0mish.venice-desktop/` | same |
| Windows | `%APPDATA%\dev.r0mish.venice-desktop\` | same |

## Installation

### Binaries

Installers in the [Releases](https://github.com/MADUBOIS0/Venice-Desktop/releases): `_arm64.dmg` (Mac Apple Silicon M1…M4; no Intel build), `.exe`/`.msi` (Windows), `.deb`, `.rpm` and `.AppImage` (Linux).

A release is built and published automatically for all systems as soon as a never-published version (`version` in `src-tauri/tauri.conf.json`) lands on `main`; manual launch possible: Actions → Release → Run workflow.

The binaries are not signed:
- **macOS** (ad-hoc signature, no Apple developer account): on first launch, macOS blocks the app; open System Settings → Privacy & Security → "Open Anyway". Or, in a terminal: `xattr -cr "/Applications/Venice Desktop.app"`
- **Windows**: SmartScreen → "More info" → "Run anyway"

### Signed updates (maintainers)

Once only:

```bash
npx @tauri-apps/cli signer generate -w ~/.tauri/venice-desktop.key
```

Then in the GitHub repo → Settings → Secrets and variables → Actions:
- secret `TAURI_SIGNING_PRIVATE_KEY`: contents of `~/.tauri/venice-desktop.key`
- secret `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`: the chosen password
- variable `TAURI_UPDATER_PUBKEY`: contents of `~/.tauri/venice-desktop.key.pub`

Without these keys, everything works (manual download of updates).

### Build

Prerequisites: stable [Rust](https://rustup.rs), Node.js ≥ 20, and on Linux:

```bash
# Debian / Ubuntu
sudo apt install libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libssl-dev libasound2-dev build-essential
# Fedora
sudo dnf install webkit2gtk4.1-devel libappindicator-gtk3-devel librsvg2-devel openssl-devel alsa-lib-devel
```

```bash
npm ci
npm run tauri dev      # development
npm run tauri build    # installers in src-tauri/target/release/bundle/
```

## Architecture

```
src/                    UI (TypeScript, no framework)
  main.ts               Startup, keyboard shortcuts
  state.ts, ui.ts       Shared state, notifications, theme, models (privacy, automatic selection)
  sidebar.ts            Sidebar: conversations, search, projects
  chrome.ts, thread.ts  Top bar and composer (Web, Image, aspect), message thread, sources
  run.ts                Sending, agent loop (streaming, tools, approvals, context), image generation
  speech.ts             Read aloud; voice-ui.ts: voice conversation
  branches.ts           Message versions; lightbox.ts, gallery-ui.ts: viewer, gallery
  characters-ui.ts, templates-ui.ts, budget.ts   Characters, message templates, alerts
  attachments.ts        Attachments (images, PDF, text)
  settings-ui.ts        Settings; plan.ts: Venice plan (gauge, statement); updates-ui.ts: updates
  agent.ts              System prompts, API conversion, approval policy, tool cards
  markdown.ts           marked + highlight.js + DOMPurify
  api.ts                Typed IPC calls to Rust
  projects-ui.ts        Projects (instructions, reference files)
  dictation.ts          Voice dictation
  ssh-ui.ts, git-ui.ts  SSH servers, Git panel
  i18n.ts               French / English dictionaries and language switching
src-tauri/src/
  lib.rs                Tauri commands, keychain, cancellation, PDF, images, voice
  venice.rs             HTTP client: streaming chat (venice_parameters, citations,  thinking), models,
                        search, transcription, speech synthesis, images, balance
  tools.rs              Tool registry and execution
  workspace.rs          Code tools confined to the project folder
  web.rs                SearXNG, page reading (local network protection)
  mcp.rs                MCP client stdio / HTTP, dual protocol generation
  storage.rs            Atomic JSON storage, Markdown export, full-text search
  vault.rs              Local encryption (XChaCha20-Poly1305, key in keychain)
  e2ee.rs               End-to-end encryption: TDX attestation, ECDH secp256k1, AES-GCM
  backup.rs             Passphrase-encrypted backup (Argon2id)
  semantic.rs           Semantic search: embeddings, incremental encrypted index
  plan.rs               Plan: key balances and limits, credits since last renewal
  textsearch.rs         Local search: full text, chunking and BM25 ranking
  knowledge.rs          Project reference files: full or relevant excerpts
  audio.rs              Microphone capture (cpal), 16 kHz resampling, WAV in memory
  target.rs, ssh.rs     Local or remote project folder (OpenSSH), instruction files
  askpass.rs            SSH passwords and 2FA codes (relayed SSH_ASKPASS, keychain)
  git.rs, shell.rs      Git, shell selection (bash, Git Bash, PowerShell)
e2e/                    End-to-end tests: the real app driven by tauri-driver
                        (WebDriver) against a fake Venice server (simulated E2EE enclave included)
                        and real sshd
```

### Tests

```bash
cd src-tauri && cargo test                               # Rust unit tests
npx tauri build --debug --no-bundle                      # Linux: test app
xvfb-run -a npm run test:e2e                             # end-to-end tests (tauri-driver, WebKitWebDriver)
```

Tauri 2 uses the OS native WebView (WebKit, WebView2): a binary of about 10-15 MB, versus ~150 MB for an Electron app.

## License

MIT
