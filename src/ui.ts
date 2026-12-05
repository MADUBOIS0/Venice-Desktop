// Utilitaires d'interface : notifications, thème, presse-papiers, icônes et liste des modèles.
import { api, type ModelInfo, type Settings } from "./api";
import { escapeHtml } from "./markdown";
import { fmtUsd, modelPricing } from "./usage";
import { defaultModelFor, el, errMsg, state } from "./state";
import { locale, t } from "./i18n";

// ---------------------------------------------------------------- utilitaires

let toastTimer = 0;
export function toast(msg: string, isError = false) {
  el.toast.textContent = msg;
  el.toast.className = isError ? "error" : "";
  el.toast.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => (el.toast.hidden = true), isError ? 6000 : 2500);
}

export function applyTheme(theme: Settings["theme"]) {
  if (theme === "system") document.documentElement.removeAttribute("data-theme");
  else document.documentElement.dataset.theme = theme;
}

export async function copy(text: string, btn?: HTMLElement) {
  await navigator.clipboard.writeText(text);
  if (btn) {
    const old = btn.innerHTML;
    btn.textContent = t("copied");
    setTimeout(() => (btn.innerHTML = old), 1200);
  }
}

export const icons = {
  copy: '<svg viewBox="0 0 24 24"><rect x="9" y="9" width="12" height="12" rx="2"/><path d="M5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1"/></svg>',
  retry: '<svg viewBox="0 0 24 24"><path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5"/></svg>',
  edit: '<svg viewBox="0 0 24 24"><path d="M12 20h9"/><path d="M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z"/></svg>',
  trash: '<svg viewBox="0 0 24 24"><path d="M3 6h18M8 6V4h8v2M6 6l1 14h10l1-14"/></svg>',
  file: '<svg viewBox="0 0 24 24"><path d="M14 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9z"/><path d="M14 3v6h6"/></svg>',
  folder: '<svg viewBox="0 0 24 24"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/></svg>',
  server: '<svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="7" rx="2"/><rect x="3" y="13" width="18" height="7" rx="2"/><path d="M7 7.5h.01M7 16.5h.01"/></svg>',
  speaker: '<svg viewBox="0 0 24 24"><path d="M11 5 6 9H3v6h3l5 4z"/><path d="M15.5 8.5a5 5 0 0 1 0 7M18.5 5.5a9 9 0 0 1 0 13"/></svg>',
  stop: '<svg viewBox="0 0 24 24"><rect x="6" y="6" width="12" height="12" rx="2"/></svg>',
  download: '<svg viewBox="0 0 24 24"><path d="M12 3v12M7 10l5 5 5-5M5 21h14"/></svg>',
  seed: '<svg viewBox="0 0 24 24"><path d="M12 22V11"/><path d="M12 11C12 6 8 3 3 3c0 5 4 8 9 8zM12 13c0-4 3-7 8-7 0 4-3 7-8 7z"/></svg>',
};

export function autoGrow(ta: HTMLTextAreaElement) {
  ta.style.height = "auto";
  ta.style.height = `${Math.min(ta.scrollHeight, 320)}px`;
}

// ---------------------------------------------------------------- modèles

/** Modèles de repli tant que la liste n'est pas chargée (ou si l'API ne répond pas). */
export const FALLBACK_MODEL = "zai-org-glm-5-1";

/** API Venice (images, voix, recherche intégrée), sinon serveur compatible OpenAI. */
export const isVenice = () => state.platform.venice;

/** Modèles proposés : sans les modèles « anonymisés » (fournisseurs tiers) si l'option est active. */
export const visibleModels = (list: ModelInfo[]) =>
  state.settings.privateOnly ? list.filter((m) => m.privacy !== "anonymized") : list;

/** Modèle désigné par Venice pour un rôle (trait « default », « default_code »…). */
function byTrait(list: ModelInfo[], ...traits: string[]): ModelInfo | undefined {
  for (const t of traits) {
    const m = list.find((x) => x.traits.includes(t));
    if (m) return m;
  }
}

/** Choix automatique : modèle par défaut de Venice, en respectant l'option « modèles privés ». */
export function autoModel(kind: "chat" | "code" | "image" | "edit" | "video" | "music"): string {
  if (kind === "image" || kind === "video" || kind === "music") {
    const list = visibleModels(modelsOf(kind));
    return (byTrait(list, "default") ?? list[0])?.id ?? "";
  }
  if (kind === "edit") {
    const list = visibleModels(state.editModels);
    return (byTrait(list, "default") ?? list[0])?.id ?? "firered-image-edit";
  }
  const list = visibleModels(state.models);
  const pick =
    kind === "code"
      ? byTrait(list, "default_code", "code", "most_intelligent") ?? list.find((m) => m.code && m.tools) ?? byTrait(list, "default")
      : byTrait(list, "default") ?? list.find((m) => m.tools);
  return (pick ?? list[0])?.id ?? FALLBACK_MODEL;
}

/** Libellé d'un modèle : nom, puis particularités (confidentialité, vision, raisonnement…). */
export function modelLabel(m: ModelInfo): string {
  const tags = [
    m.e2ee ? "🔐 E2EE" : "",
    m.privacy === "anonymized" ? t("anonymizedTag") : "",
    m.vision ? t("visionTag") : "",
    m.reasoning ? t("reasoningTag") : "",
    m.uncensored ? t("uncensoredTag") : "",
    m.beta ? t("betaTag") : "",
  ].filter(Boolean);
  return `${m.name || m.id}${tags.length ? ` · ${tags.join(" · ")}` : ""}`;
}

/** Tarif publié : toutes les décimales utiles, symbole placé selon la langue. */
const usd = (n: number) => fmtUsd(n, 6);

/** État d'un serveur MCP (démarrage, connecté…), traduit au moment de l'affichage. */
export function mcpStateLabel(s: string): string {
  const key = ({ starting: "stateStarting", ready: "stateReady", error: "stateError", disabled: "stateDisabled" } as Record<string, string>)[s];
  return key ? t(key) : s;
}

export function modelTitle(m: ModelInfo | undefined): string {
  if (!m) return t("model");
  const lines = [
    `${m.name || m.id} (${m.id})`,
    m.privacy === "private"
      ? t("privateModelDesc")
      : m.privacy === "anonymized"
        ? t("anonymizedModelDesc")
        : "",
    m.e2ee ? t("e2eeModelDesc") : "",
    m.maxContextLength ? `${t("contextLabel")} ${m.maxContextLength.toLocaleString(locale())} ${t("tokensWord")}` : "",
    m.price ? `${t("rateLabel")} ${usd(m.price[0])} / ${usd(m.price[1])} ${t("perMillionTokens")}` : "",
    m.pricing?.cacheInput != null ? `${t("cacheInputLabel")} ${usd(m.pricing.cacheInput)} ${t("perMillionTokens")}` : "",
    m.pricing?.extended ? `${t("beyondLabel")} ${m.pricing.extended.threshold.toLocaleString(locale())} ${t("inputTokensShort")} ${usd(m.pricing.extended.input)} / ${usd(m.pricing.extended.output)}` : "",
    m.imagePrice ? `${t("rateLabel")} ${usd(m.imagePrice)} ${t("perImage")}` : "",
    m.description ?? "",
  ];
  return lines.filter(Boolean).join("\n");
}

/**
 * Remplit un <select> de modèles. `auto` : première option « Automatique » (valeur vide).
 * `kind` image : liste des modèles d'image.
 */
/** Modèles d'une catégorie. */
export function modelsOf(kind: ModelKind): ModelInfo[] {
  switch (kind) {
    case "image":
      return state.imageModels;
    case "edit":
      return state.editModels;
    case "video":
      return state.videoModels;
    case "music":
      return state.musicModels;
    default:
      return state.models;
  }
}
export type ModelKind = "text" | "image" | "edit" | "video" | "music";

export function fillModelSelect(select: HTMLSelectElement, value: string, { auto = false, kind = "text" as ModelKind } = {}) {
  const source = modelsOf(kind);
  const list = visibleModels(source);
  const extras = kind === "text" ? [state.current?.model, value] : [value];
  const options = list.map((m) => `<option value="${escapeHtml(m.id)}">${escapeHtml(modelLabel(m))}</option>`);
  if (!source.length && kind === "text") options.push(`<option value="${FALLBACK_MODEL}">${FALLBACK_MODEL}</option>`);
  for (const extra of extras) {
    if (extra && !list.some((m) => m.id === extra) && !(extra === FALLBACK_MODEL && !source.length)) {
      const known = source.find((m) => m.id === extra);
      options.unshift(`<option value="${escapeHtml(extra)}">${escapeHtml(known ? modelLabel(known) : extra)}</option>`);
    }
  }
  if (auto) options.unshift(`<option value="">${t("automaticModel")}</option>`);
  select.innerHTML = options.join("");
  select.value = value;
  select.title = modelTitle(source.find((m) => m.id === select.value));
}

/** Sélecteur du haut : modèles de texte, ou de la création active (image, vidéo, musique). */
export function fillTopModelSelect() {
  switch (state.mediaMode) {
    case "image":
      return fillModelSelect(el.modelSelect, state.selectedImageModel, { kind: "image" });
    case "video":
      return fillModelSelect(el.modelSelect, state.selectedVideoModel, { kind: "video" });
    case "music":
      return fillModelSelect(el.modelSelect, state.selectedMusicModel, { kind: "music" });
    default:
      fillModelSelect(el.modelSelect, state.selectedModel);
  }
}

export async function loadModels() {
  if (!state.keyConfigured) return;
  const none = Promise.resolve([] as ModelInfo[]);
  const venice = isVenice();
  const [text, image, edit, video, music] = await Promise.allSettled([
    api.listModels("text"),
    venice ? api.listModels("image") : none,
    venice ? api.listModels("inpaint") : none,
    venice ? api.listModels("video") : none,
    venice ? api.listModels("music") : none,
  ]);
  if (text.status === "fulfilled") {
    state.models = text.value;
    modelPricing.clear();
    for (const m of state.models) {
      const p = m.pricing ?? (m.price ? { input: m.price[0], output: m.price[1], cacheInput: null, cacheWrite: null, extended: null } : null);
      if (p) modelPricing.set(m.id, p);
    }
  } else {
    toast(`${t("modelsUnavailable")} ${errMsg(text.reason)}`, true);
  }
  if (image.status === "fulfilled") state.imageModels = image.value;
  if (edit.status === "fulfilled") state.editModels = edit.value;
  if (video.status === "fulfilled") state.videoModels = video.value;
  if (music.status === "fulfilled") state.musicModels = music.value;
  state.selectedVideoModel ||= state.settings.videoModel || autoModel("video");
  state.selectedMusicModel ||= state.settings.musicModel || autoModel("music");
  if (!state.current) state.selectedModel = defaultModelFor(state.mode);
  state.selectedImageModel ||= state.settings.imageModel || autoModel("image");
  fillTopModelSelect();
}
