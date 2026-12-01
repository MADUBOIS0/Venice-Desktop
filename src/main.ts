import "highlight.js/styles/github-dark.css";
import "./styles.css";
import { listen } from "@tauri-apps/api/event";
import { openUrl } from "@tauri-apps/plugin-opener";
import { api } from "./api";
import { addUsage, today } from "./usage";
import { initSshUi, loadHosts } from "./ssh-ui";
import { initGitUi, toggleGitPanel } from "./git-ui";
import { initProjectsUi, loadProjects } from "./projects-ui";
import { cancelDictation, initDictation, toggleDictation } from "./dictation";
import { $, el, errMsg, opts, state } from "./state";
import { applyStaticI18n, setLang, type Lang } from "./i18n";
import { applyTheme, loadModels, toast } from "./ui";
import { newChat, onProjectChange, refreshConvs, setMode } from "./sidebar";
import { openRemoteWorkspace, renderChrome, toggleWsMenu } from "./chrome";
import { renderUsage, stop } from "./run";
import { openSettings, pollMcp, refreshKeyStatus } from "./settings-ui";
import { initUpdates } from "./updates-ui";
import { initLightbox } from "./lightbox";
import { initTemplates } from "./templates-ui";
import { checkBudget } from "./budget";
import { openGallery } from "./gallery-ui";
import { initVoice, stopVoice } from "./voice-ui";
import "./attachments";

$("#open-settings").addEventListener("click", () => openSettings());
$("#open-gallery").addEventListener("click", () => openGallery());
$("#plan-chip").addEventListener("click", () => openSettings("usage"));
$("#new-chat").addEventListener("click", newChat);
$("#toggle-sidebar").addEventListener("click", () => el.app.classList.toggle("sidebar-hidden"));

// Liens : toujours dans le navigateur du système, jamais dans la WebView.
document.addEventListener("click", (e) => {
  const a = (e.target as HTMLElement).closest("a");
  if (!a) return;
  e.preventDefault();
  const href = a.getAttribute("href") ?? "";
  if (/^(https?:|mailto:)/i.test(href)) openUrl(href).catch((err) => toast(errMsg(err), true));
});

window.addEventListener("keydown", (e) => {
  const mod = e.ctrlKey || e.metaKey;
  const k = e.key.toLowerCase();
  if (mod && k === "n") {
    e.preventDefault();
    newChat();
  } else if (mod && e.key === ",") {
    e.preventDefault();
    openSettings();
  } else if (mod && k === "b") {
    e.preventDefault();
    el.app.classList.toggle("sidebar-hidden");
  } else if (mod && k === "k") {
    e.preventDefault();
    el.search.focus();
  } else if (mod && k === "g" && opts().kind === "code" && opts().workspace) {
    e.preventDefault();
    toggleGitPanel();
  } else if (mod && (e.key === "1" || e.key === "2")) {
    e.preventDefault();
    setMode(e.key === "1" ? "chat" : "code");
  } else if (mod && e.shiftKey && k === "d") {
    e.preventDefault();
    toggleDictation();
  } else if (e.key === "Escape" && !el.wsMenu.hidden) {
    e.preventDefault();
    toggleWsMenu(false);
  } else if (e.key === "Escape" && document.querySelector("dialog[open]")) {
    // WebKitGTK ne ferme pas toujours le <dialog> natif avec Échap.
    e.preventDefault();
    [...document.querySelectorAll<HTMLDialogElement>("dialog[open]")].pop()!.close();
  } else if (e.key === "Escape" && stopVoice()) {
    e.preventDefault();
  } else if (e.key === "Escape" && cancelDictation()) {
    e.preventDefault();
  } else if (e.key === "Escape" && state.busy) {
    stop();
  }
});

// ---------------------------------------------------------------- démarrage

/** Applique la langue courante : attributs statiques, locale, et re-rendu des vues dynamiques. */
export function applyLanguage(lang: Lang) {
  setLang(lang);
  document.documentElement.lang = lang;
  applyStaticI18n(document);
}

async function init() {
  try {
    state.settings = await api.getSettings();
  } catch (e) {
    toast(errMsg(e), true);
    return;
  }
  const lang = (state.settings.language === "en" ? "en" : "fr") as Lang;
  applyLanguage(lang);
  applyTheme(state.settings.theme);
  state.platform = await api.platform().catch(() => state.platform);
  state.workspaces = await api.listWorkspaces().catch(() => []);
  await loadHosts();
  await loadProjects();
  initSshUi({ onOpen: openRemoteWorkspace, toast });
  initProjectsUi({
    onChange: onProjectChange,
    toast,
    onWorkspaceAdded: () => api.listWorkspaces().then((w) => (state.workspaces = w)).catch(() => {}),
  });
  initDictation({ input: el.input, toast });
  initLightbox({ toast });
  initTemplates();
  initVoice();
  initGitUi({
    workspace: () => (opts().kind === "code" ? opts().workspace : undefined),
    model: () => state.selectedModel || state.settings.codeModel,
    toast,
    recordUsage: (model, u) => {
      api.recordUsage(today(), model, u).catch(() => {});
      if (state.current) {
        state.current.extraUsage ??= {};
        addUsage((state.current.extraUsage[model] ??= { promptTokens: 0, completionTokens: 0 }), u);
        renderUsage();
      }
    },
  });
  await refreshKeyStatus();
  newChat();
  // Raccourci global : fenêtre ramenée au premier plan, nouvelle conversation.
  listen("quick-chat", () => {
    if (state.current) newChat();
    el.input.focus();
  }).catch(() => {});
  try {
    const pending = sessionStorage.getItem("toast");
    sessionStorage.removeItem("toast");
    if (pending) toast(pending);
  } catch {}
  await refreshConvs().catch((e) => toast(errMsg(e), true));
  pollMcp();
  el.input.focus();
  await loadModels();
  // Bascules qui dépendent des modèles disponibles (Image, Réflexion…).
  renderChrome();
  checkBudget(true);
  await initUpdates();
}

init();
