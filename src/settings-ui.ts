// Fenêtre des réglages : clé API, modèles, outils, MCP, chiffrement, consommation.
import { api, type Settings, type SystemPromptPreset } from "./api";
import { aggregate, fmtCost, fmtTokens } from "./usage";
import { escapeHtml } from "./markdown";
import { loadProjects } from "./projects-ui";
import { $, defaultModelFor, el, errMsg, state, uid } from "./state";
import { applyTheme, autoModel, copy, fillModelSelect, fillTopModelSelect, loadModels, mcpStateLabel, toast } from "./ui";
import { refreshConvs, renderSidebar } from "./sidebar";
import { renderChrome } from "./chrome";
import { renderWelcome, renderConversation } from "./thread";
import { refreshPlan, renderAnalytics, renderPlanPanel } from "./plan";
import { applyStaticI18n, onLangChange, setLang, t, locale, type Lang } from "./i18n";

// ---------------------------------------------------------------- réglages

const s = {
  apiKey: $<HTMLInputElement>("#api-key"),
  keyStatus: $("#key-status"),
  model: $<HTMLSelectElement>("#s-model"),
  prompts: $("#s-prompts"),
  temp: $<HTMLInputElement>("#s-temp"),
  max: $<HTMLInputElement>("#s-max"),
  theme: $<HTMLSelectElement>("#s-theme"),
  lang: $<HTMLSelectElement>("#s-lang"),
  enter: $<HTMLInputElement>("#s-enter"),
  base: $<HTMLInputElement>("#s-base"),
  webProvider: $<HTMLSelectElement>("#s-web-provider"),
  webMode: $<HTMLSelectElement>("#s-web-mode"),
  webModeWrap: $("#s-web-mode-wrap"),
  searx: $<HTMLInputElement>("#s-searx"),
  searxWrap: $("#s-searx-wrap"),
  webDefault: $<HTMLInputElement>("#s-web-default"),
  codeModel: $<HTMLSelectElement>("#s-code-model"),
  privateOnly: $<HTMLInputElement>("#s-private-only"),
  venicePrompt: $<HTMLInputElement>("#s-venice-prompt"),
  imageModel: $<HTMLSelectElement>("#s-image-model"),
  imageAspect: $<HTMLSelectElement>("#s-image-aspect"),
  imageNegative: $<HTMLInputElement>("#s-image-negative"),
  imageSafe: $<HTMLInputElement>("#s-image-safe"),
  imageWatermark: $<HTMLInputElement>("#s-image-watermark"),
  imageEditModel: $<HTMLSelectElement>("#s-image-edit-model"),
  imageVariants: $<HTMLSelectElement>("#s-image-variants"),
  ttsModel: $<HTMLInputElement>("#s-tts-model"),
  ttsVoice: $<HTMLInputElement>("#s-tts-voice"),
  ttsSpeed: $<HTMLInputElement>("#s-tts-speed"),
  analyticsPeriod: $<HTMLSelectElement>("#analytics-period"),
  adminKey: $<HTMLInputElement>("#admin-key"),
  adminKeyStatus: $("#admin-key-status"),
  videoModel: $<HTMLSelectElement>("#s-video-model"),
  musicModel: $<HTMLSelectElement>("#s-music-model"),
  sttTimestamps: $<HTMLInputElement>("#s-stt-timestamps"),
  clonedVoices: $("#s-cloned-voices"),
  cloneStatus: $("#s-clone-status"),
  cloneFile: $<HTMLInputElement>("#s-clone-file"),
  balanceAlert: $<HTMLInputElement>("#s-balance-alert"),
  budget: $<HTMLInputElement>("#s-budget"),
  timeout: $<HTMLInputElement>("#s-timeout"),
  mcp: $<HTMLTextAreaElement>("#s-mcp"),
  mcpStatus: $("#mcp-status"),
  mcpAllowed: $("#mcp-allowed"),
  wsList: $("#ws-list"),
  error: $("#settings-error"),
  updates: $<HTMLInputElement>("#s-updates"),
  updateStatus: $("#update-status"),
  maxSteps: $<HTMLInputElement>("#s-max-steps"),
  maxParallel: $<HTMLInputElement>("#s-max-parallel"),
  permission: $<HTMLSelectElement>("#s-permission"),
  compact: $<HTMLInputElement>("#s-compact"),
  autoContinue: $<HTMLInputElement>("#s-auto-continue"),
  usagePeriod: $<HTMLSelectElement>("#usage-period"),
  usageTotal: $("#usage-total"),
  usageTable: $("#usage-table"),
  prices: $<HTMLTextAreaElement>("#s-prices"),
  shell: $<HTMLSelectElement>("#s-shell"),
  shellWrap: $("#s-shell-wrap"),
  shellInfo: $("#s-shell-info"),
  sttModel: $<HTMLInputElement>("#s-stt-model"),
  sttLang: $<HTMLSelectElement>("#s-stt-lang"),
  sttUrl: $<HTMLInputElement>("#s-stt-url"),
  sttVocab: $<HTMLTextAreaElement>("#s-stt-vocab"),
  encrypt: $<HTMLInputElement>("#s-encrypt"),
  shortcut: $<HTMLInputElement>("#s-shortcut"),
  semantic: $<HTMLInputElement>("#s-semantic"),
  embeddingModel: $<HTMLInputElement>("#s-embedding-model"),
  backupPass: $<HTMLInputElement>("#backup-pass"),
  backupSettings: $<HTMLInputElement>("#backup-settings"),
  vaultStatus: $("#vault-status"),
  vaultKeyRow: $("#vault-key-row"),
  vaultKey: $<HTMLInputElement>("#vault-key"),
  vaultKeyAction: $<HTMLButtonElement>("#vault-key-action"),
};

// ---------------------------------------------------------------- instructions système, modèles de messages

/** Liste éditable (nom + texte), copie de travail enregistrée avec les réglages. */
function presetEditor(box: HTMLElement, addBtn: HTMLElement, opts: { withDefault: boolean; namePhKey: string; textPhKey: string; emptyKey: string }) {
  let items: SystemPromptPreset[] = [];
  let def = "";
  const render = () => {
    box.innerHTML = items.length
      ? items
          .map(
            (p, i) => `<div class="prompt-row" data-i="${i}">
            <div class="row">
              <input data-f="name" value="${escapeHtml(p.name)}" placeholder="${escapeHtml(t(opts.namePhKey))}" spellcheck="false" />
              ${opts.withDefault ? `<label class="check"><input type="checkbox" data-f="default"${p.id === def ? " checked" : ""} /> ${t("defaultLabel")}</label>` : ""}
              <button type="button" class="btn-ghost sm danger" data-del title="${t("deleteWord")}">${t("deleteWord")}</button>
            </div>
            <textarea data-f="text" rows="3" placeholder="${escapeHtml(t(opts.textPhKey))}">${escapeHtml(p.text)}</textarea>
          </div>`,
          )
          .join("")
      : `<p class="muted small">${escapeHtml(t(opts.emptyKey))}</p>`;
  };
  const row = (el2: EventTarget | null) => Number((el2 as HTMLElement).closest<HTMLElement>(".prompt-row")?.dataset.i);
  box.addEventListener("input", (e) => {
    const inp = e.target as HTMLInputElement | HTMLTextAreaElement;
    const p = items[row(inp)];
    if (!p) return;
    if (inp.dataset.f === "name") p.name = inp.value;
    else if (inp.dataset.f === "text") p.text = inp.value;
  });
  box.addEventListener("change", (e) => {
    const chk = e.target as HTMLInputElement;
    if (chk.dataset.f !== "default") return;
    const p = items[row(chk)];
    def = chk.checked && p ? p.id : "";
    render();
  });
  box.addEventListener("click", (e) => {
    if (!(e.target as HTMLElement).closest("[data-del]")) return;
    const [removed] = items.splice(row(e.target), 1);
    if (removed?.id === def) def = "";
    render();
  });
  addBtn.addEventListener("click", () => {
    items.push({ id: uid().slice(0, 8), name: "", text: "" });
    render();
    box.querySelector<HTMLInputElement>(".prompt-row:last-child [data-f=name]")?.focus();
  });
  return {
    /** Nouveau rendu (changement de langue) : les saisies en cours sont déjà dans `items`. */
    refresh: render,
    set(list: SystemPromptPreset[], defaultId = "") {
      items = list.map((p) => ({ ...p }));
      def = defaultId;
      render();
    },
    get() {
      const list = items.filter((p) => p.name.trim() || p.text.trim()).map((p) => ({ ...p, name: p.name.trim() || t("unnamed") }));
      return { list, def: list.some((p) => p.id === def) ? def : "" };
    },
  };
}

const promptEditor = presetEditor(s.prompts, $("#s-prompt-add"), {
  withDefault: true,
  namePhKey: "presetNamePh",
  textPhKey: "presetTextPh",
  emptyKey: "noInstructionsSaved",
});
const templateEditor = presetEditor($("#s-templates"), $("#s-template-add"), {
  withDefault: false,
  namePhKey: "templateNamePh",
  textPhKey: "templateTextPh",
  emptyKey: "noTemplates",
});

function renderShellInfo() {
  const p = state.platform;
  s.shellWrap.hidden = p.os !== "windows";
  s.shellInfo.innerHTML = `${t("shellUsedBy")} <strong>${escapeHtml(p.shell)}</strong>${p.shellPath ? ` — <code>${escapeHtml(p.shellPath)}</code>` : ""}${
    p.os === "windows" && !/bash/i.test(p.shell)
      ? `<br>${t("shellAdvice")}`
      : ""
  }`;
}

const pricesToText = (p: Settings["prices"]) =>
  Object.entries(p)
    .sort((a, b) => a[0].localeCompare(b[0]))
    .map(([k, [i, o]]) => `${k} = ${i} / ${o}`)
    .join("\n");

function parsePrices(text: string): Settings["prices"] {
  const out: Settings["prices"] = {};
  for (const [n, raw] of text.split("\n").entries()) {
    const line = raw.trim();
    if (!line || line.startsWith("#")) continue;
    const m = line.match(/^([\w.:-]+)\s*=\s*([\d.,]+)\s*\/\s*([\d.,]+)$/);
    if (!m) throw new Error(t("pricesFormatError", { n: n + 1 }));
    out[m[1]] = [Number(m[2].replace(",", ".")), Number(m[3].replace(",", "."))];
  }
  return out;
}

async function renderUsageTab() {
  const log = await api.getUsage().catch(() => ({}));
  const { rows, total, unknown } = aggregate(log, Number(s.usagePeriod.value), state.settings);
  s.usageTotal.textContent = rows.length ? `${t("usageTotalEst")} ${fmtCost(total)}${unknown ? ` ${t("usageUnknownModels")}` : ""}` : "";
  s.usageTable.innerHTML = rows.length
    ? `<table class="usage"><thead><tr><th>${t("modelColumn")}</th><th>${t("requestsColumn")}</th><th>${t("inputColumn")}</th><th>${t("outputColumn")}</th><th>${t("costColumn")}</th></tr></thead><tbody>${rows
        .map((r) => `<tr><td><code>${escapeHtml(r.model)}</code></td><td>${r.requests}</td><td title="${r.cached ? t("readFromCache", { n: r.cached.toLocaleString(locale()) }) : ""}">${fmtTokens(r.prompt)}${r.cached ? ` <span class="muted">(${Math.round((r.cached / r.prompt) * 100)} ${t("cachePct")})</span>` : ""}</td><td>${fmtTokens(r.completion)}</td><td>${r.cost === null ? t("unknownRate") : fmtCost(r.cost)}</td></tr>`)
        .join("")}</tbody></table>`
    : `<p class="muted small">${t("noUsagePeriod")}</p>`;
}
s.usagePeriod.addEventListener("change", renderUsageTab);

const MCP_EXAMPLE = `{
  "mcpServers": {
    "fichiers": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/chemin/vers/dossier"]
    },
    "serveur-distant": {
      "url": "https://mcp.example.org/mcp",
      "headers": { "Authorization": "Bearer VOTRE_JETON" },
      "disabled": true
    }
  }
}
`;

/** Dernier état connu de la clé API : réaffiché tel quel lors d'un changement de langue. */
let keyStatus: Awaited<ReturnType<typeof api.keyStatus>> | null = null;

function renderKeyStatus() {
  if (!keyStatus) return;
  s.keyStatus.textContent = !keyStatus.configured
    ? t("noKeyConfigured")
    : keyStatus.source === "keyring"
      ? t("keyInKeychain")
      : t("keyFromEnv");
}

export async function refreshKeyStatus() {
  keyStatus = await api.keyStatus();
  state.keyConfigured = keyStatus.configured;
  renderKeyStatus();
}

function showTab(tab: string) {
  document.querySelectorAll<HTMLElement>(".settings-tabs button").forEach((b) => b.classList.toggle("active", b.dataset.tab === tab));
  document.querySelectorAll<HTMLElement>("#settings .tab").forEach((tabEl) => (tabEl.hidden = tabEl.dataset.tab !== tab));
  if (tab === "usage") renderPlanTab();
}
document.querySelector(".settings-tabs")!.addEventListener("click", (e) => {
  const b = (e.target as HTMLElement).closest<HTMLElement>("[data-tab]");
  if (b) showTab(b.dataset.tab!);
});

function renderMcpStatus() {
  s.mcpStatus.innerHTML = state.mcp
    .map(
      (m) => `<div class="mcp-server" data-state="${m.state}">
        <div class="row"><span class="dot"></span><strong>${escapeHtml(m.name)}</strong>
          <span class="muted small">${m.transport}${m.protocol ? ` · ${escapeHtml(m.protocol)}` : ""} · ${escapeHtml(mcpStateLabel(m.state))}${m.state === "ready" ? ` · ${m.tools.length} ${t("toolsWord")}` : ""}</span></div>
        ${m.error ? `<pre class="small">${escapeHtml(m.error)}</pre>` : ""}
        ${m.tools.length ? `<details><summary class="small">${t("tabTools")}</summary><ul class="small">${m.tools.map((tool) => `<li><code>${escapeHtml(tool.name)}</code> ${escapeHtml(tool.description.slice(0, 140))}</li>`).join("")}</ul></details>` : ""}
      </div>`,
    )
    .join("");
  const allowed = state.settings.mcpAlwaysAllow;
  s.mcpAllowed.innerHTML = allowed.length
    ? allowed.map((n) => `<span class="chip">${escapeHtml(n)}<button type="button" data-unallow="${escapeHtml(n)}" title="${t("removeWord")}">×</button></span>`).join("")
    : `<p class="muted small">${t("noAlwaysAllowed")}</p>`;
}

s.mcpAllowed.addEventListener("click", (e) => {
  const n = (e.target as HTMLElement).dataset.unallow;
  if (!n) return;
  state.settings.mcpAlwaysAllow = state.settings.mcpAlwaysAllow.filter((x) => x !== n);
  api.saveSettings(state.settings).catch((err) => toast(errMsg(err), true));
  renderMcpStatus();
});

let mcpPoll = 0;
export async function pollMcp() {
  clearTimeout(mcpPoll);
  try {
    state.mcp = await api.mcpStatus();
  } catch {
    return;
  }
  if (el.settings.open) renderMcpStatus();
  renderChrome();
  if (state.mcp.some((m) => m.state === "starting")) mcpPoll = window.setTimeout(pollMcp, 800);
}

$("#mcp-apply").addEventListener("click", async () => {
  s.error.hidden = true;
  try {
    await api.mcpSaveConfig(s.mcp.value);
    toast(t("mcpApplied"));
    pollMcp();
  } catch (e) {
    s.error.textContent = errMsg(e);
    s.error.hidden = false;
  }
});
$("#mcp-example").addEventListener("click", () => {
  s.mcp.value = MCP_EXAMPLE;
});

function renderWsList() {
  s.wsList.innerHTML = state.workspaces.length
    ? state.workspaces.map((w) => `<div class="ws-row"><code>${escapeHtml(w)}</code><button type="button" class="btn-ghost sm danger" data-forget="${escapeHtml(w)}">${t("removeWord")}</button></div>`).join("")
    : `<p class="muted small">${t("noFolders")}</p>`;
}
s.wsList.addEventListener("click", async (e) => {
  const w = (e.target as HTMLElement).dataset.forget;
  if (!w) return;
  state.workspaces = await api.forgetWorkspace(w);
  if (state.draft.workspace === w) state.draft.workspace = undefined;
  renderWsList();
});

// ---------------------------------------------------------------- voix clonées

function renderClonedVoices() {
  const voices = state.settings.clonedVoices ?? [];
  s.clonedVoices.innerHTML = voices
    .map(
      (v, i) => `<div class="ws-row"><span><strong>${escapeHtml(v.name)}</strong> <code>${escapeHtml(v.id)}</code> <span class="muted small">${escapeHtml(v.model)}</span></span>
        <span class="row"><button type="button" class="btn-ghost sm" data-use-voice="${i}">${t("useWord")}</button><button type="button" class="btn-ghost sm danger" data-rm-voice="${i}">${t("removeWord")}</button></span></div>`,
    )
    .join("");
  const list = $<HTMLDataListElement>("#tts-voices");
  list.querySelectorAll("[data-cloned]").forEach((o) => o.remove());
  for (const v of voices) list.insertAdjacentHTML("beforeend", `<option data-cloned value="${escapeHtml(v.id)}">${escapeHtml(v.name)} (${t("clonedVoice")})</option>`);
}

s.clonedVoices.addEventListener("click", (e) => {
  const target = e.target as HTMLElement;
  const voices = state.settings.clonedVoices ?? [];
  const use = target.dataset.useVoice;
  const rm = target.dataset.rmVoice;
  if (use !== undefined) {
    const v = voices[Number(use)];
    s.ttsVoice.value = v.id;
    s.ttsModel.value = v.model;
  } else if (rm !== undefined) {
    state.settings.clonedVoices = voices.filter((_, i) => i !== Number(rm));
    api.saveSettings(state.settings).catch((err) => toast(errMsg(err), true));
    renderClonedVoices();
  }
});

$("#s-clone-voice").addEventListener("click", () => {
  const name = $<HTMLInputElement>("#s-clone-name");
  if (!name.value.trim()) {
    name.focus();
    return toast(t("nameVoiceFirst"), true);
  }
  s.cloneFile.click();
});
s.cloneFile.addEventListener("change", async () => {
  const file = s.cloneFile.files?.[0];
  s.cloneFile.value = "";
  if (!file) return;
  if (file.size > 20 * 1024 * 1024) return toast(t("sampleTooLarge"), true);
  const nameInput = $<HTMLInputElement>("#s-clone-name");
  const name = nameInput.value.trim() || file.name.replace(/\.[^.]+$/, "");
  s.cloneStatus.textContent = t("cloning");
  try {
    const b64 = await new Promise<string>((res, rej) => {
      const r = new FileReader();
      r.onload = () => res((r.result as string).split(",")[1] ?? "");
      r.onerror = () => rej(r.error);
      r.readAsDataURL(file);
    });
    const model = "tts-chatterbox-hd";
    const id = await api.cloneVoice(file.name, file.type || "audio/mpeg", b64, model);
    state.settings.clonedVoices = [...(state.settings.clonedVoices ?? []), { id, name, model }];
    await api.saveSettings(state.settings);
    s.ttsVoice.value = id;
    s.ttsModel.value = model;
    s.cloneStatus.textContent = t("voiceCreated", { name });
    nameInput.value = "";
    renderClonedVoices();
  } catch (e) {
    s.cloneStatus.textContent = "";
    toast(`${t("cloningFailed")} ${errMsg(e)}`, true);
  }
});

function renderWebProvider() {
  s.searxWrap.hidden = s.webProvider.value !== "searxng";
  s.webModeWrap.hidden = s.webProvider.value !== "venice";
}
s.webProvider.addEventListener("change", renderWebProvider);

// ---------------------------------------------------------------- forfait Venice

/** Présence d'une clé ADMIN, gardée pour réafficher l'état après un changement de langue. */
let hasAdminKey: boolean | null = null;
const renderAdminKeyStatus = () => {
  if (hasAdminKey !== null) s.adminKeyStatus.textContent = hasAdminKey ? t("adminKeySaved") : t("noAdminKey");
};

async function renderAdminKey() {
  hasAdminKey = await api.adminKeyStatus().catch(() => false);
  renderAdminKeyStatus();
  s.adminKey.value = "";
}

/** Onglet Utilisation : forfait, clé ADMIN et relevé facturé. */
async function renderPlanTab(force = false) {
  await renderPlanPanel(force);
  await renderAdminKey();
  await renderAnalytics(s.analyticsPeriod.value);
}

$("#plan-refresh").addEventListener("click", () => renderPlanTab(true));
s.analyticsPeriod.addEventListener("change", () => renderAnalytics(s.analyticsPeriod.value));
$("#admin-key-save").addEventListener("click", async () => {
  try {
    await api.setAdminKey(s.adminKey.value);
    toast(t("adminKeyRecorded"));
    await renderPlanTab(true);
  } catch (e) {
    toast(errMsg(e), true);
  }
});
$("#admin-key-delete").addEventListener("click", async () => {
  try {
    await api.deleteAdminKey();
    toast(t("adminKeyRemoved"));
    await renderPlanTab(true);
  } catch (e) {
    toast(errMsg(e), true);
  }
});

async function renderVaultStatus() {
  const v = await api.vaultStatus().catch(() => null);
  if (!v) return;
  s.vaultStatus.className = v.error ? "small error" : "muted small";
  s.vaultStatus.textContent = v.error
    ? `${t("encryptionInactive")} ${v.error}`
    : v.enabled
      ? t("dataEncrypted")
      : v.hasKey
        ? t("encryptionDisabledPlain")
        : t("encryptionDisabled");
}

// ---------------------------------------------------------------- sauvegarde chiffrée

async function backup(action: "export" | "import", btn: HTMLButtonElement) {
  const pass = s.backupPass.value;
  if (pass.length < 12) {
    toast(t("passphraseMin"), true);
    return s.backupPass.focus();
  }
  btn.disabled = true;
  const label = btn.textContent;
  btn.textContent = action === "export" ? t("encrypting") : t("decrypting");
  try {
    if (action === "export") {
      const n = await api.exportBackup(pass);
      if (n != null) toast(t("backupDone", { n }));
    } else {
      const r = await api.importBackup(pass, s.backupSettings.checked);
      if (!r) return;
      const msg = t("importDone", { convs: r.conversations, projects: r.projects, media: r.media, settings: r.settings ? t("andSettings") : "" });
      if (r.settings) {
        // Réglages remplacés : rechargement complet de l'interface.
        try {
          sessionStorage.setItem("toast", msg);
        } catch {}
        return location.reload();
      }
      toast(msg);
      await refreshConvs();
      await loadProjects();
      renderSidebar();
    }
    s.backupPass.value = "";
  } catch (e) {
    toast(errMsg(e), true);
  } finally {
    btn.disabled = false;
    btn.textContent = label;
  }
}
$<HTMLButtonElement>("#backup-export").addEventListener("click", (e) => backup("export", e.currentTarget as HTMLButtonElement));
$<HTMLButtonElement>("#backup-import").addEventListener("click", (e) => backup("import", e.currentTarget as HTMLButtonElement));

let vaultMode: "copy" | "restore" = "copy";
$("#vault-show").addEventListener("click", async () => {
  try {
    s.vaultKey.value = await api.vaultExportKey();
    s.vaultKey.readOnly = true;
    vaultMode = "copy";
    s.vaultKeyAction.textContent = t("copy");
    s.vaultKeyRow.hidden = false;
    s.vaultKey.select();
  } catch (e) {
    toast(errMsg(e), true);
  }
});
$("#vault-restore").addEventListener("click", () => {
  s.vaultKey.value = "";
  s.vaultKey.readOnly = false;
  s.vaultKey.placeholder = t("pasteRecoveryKey");
  vaultMode = "restore";
  s.vaultKeyAction.textContent = t("restoreWord");
  s.vaultKeyRow.hidden = false;
  s.vaultKey.focus();
});
s.vaultKeyAction.addEventListener("click", async () => {
  if (vaultMode === "copy") return copy(s.vaultKey.value, s.vaultKeyAction);
  try {
    await api.vaultImportKey(s.vaultKey.value);
    s.vaultKeyRow.hidden = true;
    toast(t("keyRestored"));
    await refreshConvs();
    await loadProjects();
    renderSidebar();
    renderVaultStatus();
  } catch (e) {
    toast(errMsg(e), true);
  }
});

export async function openSettings(tab = "general") {
  const st = state.settings;
  await refreshKeyStatus();
  s.apiKey.value = "";
  fillModelSelect(s.model, st.defaultModel, { auto: true });
  fillModelSelect(s.codeModel, st.codeModel, { auto: true });
  fillModelSelect(s.imageModel, st.imageModel, { auto: true, kind: "image" });
  fillModelSelect(s.imageEditModel, st.imageEditModel ?? "", { auto: true, kind: "edit" });
  fillModelSelect(s.videoModel, st.videoModel ?? "", { auto: true, kind: "video" });
  fillModelSelect(s.musicModel, st.musicModel ?? "", { auto: true, kind: "music" });
  s.sttTimestamps.checked = !!st.transcriptionTimestamps;
  s.cloneStatus.textContent = "";
  renderClonedVoices();
  s.imageVariants.value = String(st.imageVariants || 1);
  promptEditor.set(st.systemPrompts ?? [], st.defaultPrompt ?? "");
  templateEditor.set(st.promptTemplates ?? []);
  s.balanceAlert.value = st.balanceAlert?.toString() ?? "";
  s.budget.value = st.monthlyBudget?.toString() ?? "";
  s.temp.value = st.temperature?.toString() ?? "";
  s.max.value = st.maxTokens?.toString() ?? "";
  s.theme.value = st.theme;
  s.lang.value = st.language === "en" ? "en" : "fr";
  s.enter.checked = st.sendOnEnter;
  s.base.value = st.baseUrl;
  s.webProvider.value = st.webSearchProvider;
  s.webMode.value = st.webSearchMode ?? "auto";
  s.searx.value = st.searxngUrl;
  renderWebProvider();
  s.webDefault.checked = st.webSearchDefault;
  s.privateOnly.checked = st.privateOnly;
  s.venicePrompt.checked = st.veniceSystemPrompt;
  s.imageAspect.value = st.imageAspect || "1:1";
  s.imageNegative.value = st.imageNegativePrompt ?? "";
  s.imageSafe.checked = st.imageSafeMode !== false;
  s.imageWatermark.checked = st.imageHideWatermark !== false;
  s.ttsModel.value = st.ttsModel ?? "";
  s.ttsVoice.value = st.ttsVoice ?? "";
  s.ttsSpeed.value = String(st.ttsSpeed ?? 1);
  s.timeout.value = String(st.commandTimeout);
  s.maxSteps.value = String(st.maxSteps);
  s.maxParallel.value = String(st.maxParallelRuns || 4);
  s.permission.value = st.defaultPermission ?? "acceptEdits";
  s.compact.value = String(st.autoCompactPercent);
  s.autoContinue.checked = st.autoContinue;
  s.updates.checked = st.checkUpdates;
  s.prices.value = pricesToText(st.prices ?? {});
  s.shell.value = st.shell ?? "auto";
  s.sttModel.value = st.transcriptionModel ?? "";
  s.sttLang.value = st.transcriptionLanguage ?? "fr";
  s.sttUrl.value = st.transcriptionUrl ?? "";
  s.sttVocab.value = st.transcriptionVocabulary ?? "";
  s.encrypt.checked = st.encryptData !== false;
  s.shortcut.value = st.globalShortcut ?? "";
  s.semantic.checked = !!st.semanticSearch;
  s.embeddingModel.value = st.embeddingModel ?? "";
  s.backupPass.value = "";
  s.vaultKeyRow.hidden = true;
  renderVaultStatus();
  renderShellInfo();
  if (!s.updateStatus.textContent) s.updateStatus.textContent = `${t("installedVersion")} ${state.platform.version}`;
  renderUsageTab();
  s.mcp.value = await api.mcpGetConfig().catch(() => "");
  s.error.hidden = true;
  $("#data-dir").textContent = await api.dataDir().catch(() => "?");
  state.workspaces = await api.listWorkspaces().catch(() => state.workspaces);
  renderWsList();
  renderMcpStatus();
  showTab(tab);
  el.settings.showModal();
  pollMcp();
}

$("#save-key").addEventListener("click", async () => {
  try {
    await api.setKey(s.apiKey.value);
    s.apiKey.value = "";
    await refreshKeyStatus();
    await loadModels();
    fillModelSelect(s.model, s.model.value, { auto: true });
    fillModelSelect(s.codeModel, s.codeModel.value, { auto: true });
    fillModelSelect(s.imageModel, s.imageModel.value, { auto: true, kind: "image" });
    if (!state.current) renderWelcome();
    refreshPlan(true);
    toast(t("apiKeySaved"));
  } catch (e) {
    s.error.textContent = errMsg(e);
    s.error.hidden = false;
  }
});

$("#delete-key").addEventListener("click", async () => {
  await api.deleteKey().catch((e) => toast(errMsg(e), true));
  await refreshKeyStatus();
  refreshPlan(true);
  if (!state.current) renderWelcome();
});

$("#settings-cancel").addEventListener("click", () => el.settings.close());
s.theme.addEventListener("change", () => applyTheme(s.theme.value as Settings["theme"]));
s.lang.addEventListener("change", () => {
  const lang = (s.lang.value === "en" ? "en" : "fr") as Lang;
  setLang(lang);
  document.documentElement.lang = lang;
  applyStaticI18n(document);
  // Met à jour la valeur affichée sans rouvrir la fenêtre.
  state.settings.language = lang;
  renderSidebar();
  renderChrome();
  renderUsageTab();
  if (state.current) renderConversation(); else renderWelcome();
  toast(t("langSwitched"));
});
// Éléments de la fenêtre des réglages construits dynamiquement : redessinés dans la nouvelle langue.
onLangChange(() => {
  renderKeyStatus();
  renderAdminKeyStatus();
  renderMcpStatus();
  renderShellInfo();
  promptEditor.refresh();
  templateEditor.refresh();
  if (el.settings.open) renderVaultStatus();
});
el.settings.addEventListener("close", () => applyTheme(state.settings.theme));

$("#settings-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const num = (v: string) => (v.trim() === "" ? null : Number(v));
  const next: Settings = {
    ...state.settings,
    baseUrl: s.base.value.trim() || "https://api.venice.ai/api/v1",
    defaultModel: s.model.value,
    systemPrompt: "",
    systemPrompts: promptEditor.get().list,
    defaultPrompt: promptEditor.get().def,
    promptTemplates: templateEditor.get().list,
    balanceAlert: num(s.balanceAlert.value),
    monthlyBudget: num(s.budget.value) || null,
    temperature: num(s.temp.value),
    maxTokens: num(s.max.value),
    theme: s.theme.value as Settings["theme"],
    language: s.lang.value === "en" ? "en" : "fr",
    sendOnEnter: s.enter.checked,
    webSearchProvider: s.webProvider.value as Settings["webSearchProvider"],
    webSearchMode: s.webMode.value as Settings["webSearchMode"],
    searxngUrl: s.searx.value.trim(),
    webSearchDefault: s.webDefault.checked,
    codeModel: s.codeModel.value,
    privateOnly: s.privateOnly.checked,
    veniceSystemPrompt: s.venicePrompt.checked,
    imageModel: s.imageModel.value,
    imageAspect: s.imageAspect.value,
    imageNegativePrompt: s.imageNegative.value.trim(),
    imageSafeMode: s.imageSafe.checked,
    imageHideWatermark: s.imageWatermark.checked,
    imageEditModel: s.imageEditModel.value,
    videoModel: s.videoModel.value,
    musicModel: s.musicModel.value,
    transcriptionTimestamps: s.sttTimestamps.checked,
    imageVariants: Number(s.imageVariants.value) || 1,
    ttsModel: s.ttsModel.value.trim() || "tts-kokoro",
    ttsVoice: s.ttsVoice.value.trim(),
    ttsSpeed: Math.min(2, Math.max(0.5, Number(s.ttsSpeed.value) || 1)),
    commandTimeout: Math.max(5, Number(s.timeout.value) || 120),
    maxSteps: Math.max(5, Number(s.maxSteps.value) || 100),
    maxParallelRuns: Math.min(16, Math.max(1, Math.round(Number(s.maxParallel.value)) || 4)),
    defaultPermission: s.permission.value as Settings["defaultPermission"],
    autoCompactPercent: Math.min(95, Math.max(0, Number(s.compact.value) || 0)),
    autoContinue: s.autoContinue.checked,
    checkUpdates: s.updates.checked,
    prices: state.settings.prices,
    shell: s.shell.value as Settings["shell"],
    transcriptionModel: s.sttModel.value.trim() || "nvidia/parakeet-tdt-0.6b-v3",
    transcriptionLanguage: s.sttLang.value,
    transcriptionUrl: s.sttUrl.value.trim(),
    transcriptionVocabulary: s.sttVocab.value,
    encryptData: s.encrypt.checked,
    globalShortcut: s.shortcut.value.trim(),
    semanticSearch: s.semantic.checked,
    embeddingModel: s.embeddingModel.value.trim(),
  };
  try {
    next.prices = parsePrices(s.prices.value);
  } catch (err) {
    s.error.textContent = errMsg(err);
    s.error.hidden = false;
    return showTab("usage");
  }
  if (next.webSearchProvider === "searxng" && !/^https?:\/\//.test(next.searxngUrl)) {
    s.error.textContent = t("searxUrlRequired");
    s.error.hidden = false;
    return;
  }
  try {
    const baseChanged = next.baseUrl !== state.settings.baseUrl;
    await api.saveSettings(next);
    if (next.encryptData !== state.settings.encryptData || next.encryptData) {
      const v = await api.vaultStatus().catch(() => null);
      if (v?.error && next.encryptData) toast(`${t("encryptionInactive")} ${v.error}`, true);
      else if (next.encryptData !== state.settings.encryptData) toast(next.encryptData ? t("dataNowEncrypted") : t("dataNowDecrypted"));
    }
    const platformChanged = ["shell", "baseUrl", "webSearchProvider"].some((k) => next[k as keyof Settings] !== state.settings[k as keyof Settings]);
    const prev = state.settings;
    state.settings = next;
    if (platformChanged) state.platform = await api.platform().catch(() => state.platform);
    applyTheme(next.theme);
    if (!state.current) {
      state.selectedModel = defaultModelFor(state.mode);
      state.draft.webSearch = next.webSearchDefault;
      state.draft.permissionMode = next.defaultPermission;
      state.draft.promptId = next.defaultPrompt;
    }
    if (next.imageModel !== prev.imageModel) state.selectedImageModel = next.imageModel || autoModel("image");
    if (next.videoModel !== prev.videoModel) state.selectedVideoModel = next.videoModel || autoModel("video");
    if (next.musicModel !== prev.musicModel) state.selectedMusicModel = next.musicModel || autoModel("music");
    el.settings.close();
    if (baseChanged) await loadModels();
    else fillTopModelSelect();
    renderChrome();
  } catch (err) {
    s.error.textContent = errMsg(err);
    s.error.hidden = false;
  }
});

