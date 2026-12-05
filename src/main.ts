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
import { closeTasksPanel } from "./tasks-ui";
import "./attachments";

$("#open-settings").addEventListener("click", () => openSettings());
$("#open-gallery").addEventListener("click", () => openGallery());
$("#plan-chip").addEventListener("click", () => openSettings("usage"));
$("#new-chat").addEventListener("click", newChat);
$("#toggle-sidebar").addEventListener("click", () => el.app.classList.toggle("sidebar-hidden"));

// ---------------------------------------------------------------- liens
// Liens (réponses du modèle, sources, liens de l'application) : jamais suivis par la WebView
// (ni navigation, ni nouvelle fenêtre). Seules les adresses http(s) absolues sont confiées au
// navigateur du système ; file:, javascript:, mailto:, data:, schémas personnalisés et liens
// relatifs sont ignorés. Écouteurs en phase de capture : aucun autre gestionnaire ne peut
// empêcher le blocage (stopPropagation).

/** Ouvre une adresse http(s) absolue dans le navigateur du système ; ignore tout le reste. */
function openExternal(href: string | URL | undefined | null) {
  let url: URL;
  try {
    url = new URL(String(href ?? ""));
  } catch {
    return;
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") return;
  openUrl(url.href).catch((err) => toast(errMsg(err), true));
}

/** Lien (ou zone cliquable d'image) visé par l'événement. */
const linkOf = (e: Event) => (e.target instanceof Element ? e.target.closest<HTMLAnchorElement | HTMLAreaElement>("a, area") : null);

// Clic principal, Ctrl/Maj/Méta + clic et Entrée sur un lien focalisé (clic synthétique). Un
// « click » d'un autre bouton (anciennes WebView) est seulement bloqué : le clic du milieu est
// ouvert par « auxclick », sans double ouverture.
window.addEventListener(
  "click",
  (e) => {
    const a = linkOf(e);
    if (!a) return;
    e.preventDefault();
    if (e.button === 0) openExternal(a.getAttribute("href"));
  },
  true,
);
// Clic du milieu (auxclick) : même ouverture contrôlée ; autres boutons (droit…) : bloqués.
window.addEventListener(
  "auxclick",
  (e) => {
    const a = linkOf(e);
    if (!a) return;
    e.preventDefault();
    if (e.button === 1) openExternal(a.getAttribute("href"));
  },
  true,
);
// Bouton du milieu enfoncé sur un lien : ni défilement automatique ni collage.
window.addEventListener(
  "mousedown",
  (e) => {
    if (e.button === 1 && linkOf(e)) e.preventDefault();
  },
  true,
);
// Menu contextuel natif sur un lien (« Ouvrir le lien », « … dans une nouvelle fenêtre ») : supprimé.
window.addEventListener(
  "contextmenu",
  (e) => {
    if (linkOf(e)) e.preventDefault();
  },
  true,
);
// Glisser un lien : refusé (un dépôt dans la WebView la ferait naviguer).
window.addEventListener(
  "dragstart",
  (e) => {
    if (linkOf(e)) e.preventDefault();
  },
  true,
);
// Aucune nouvelle fenêtre de WebView : window.open passe par la même ouverture contrôlée.
window.open = ((url?: string | URL) => {
  openExternal(url);
  return null;
}) as typeof window.open;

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
  } else if (e.key === "Escape" && closeTasksPanel()) {
    e.preventDefault();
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
