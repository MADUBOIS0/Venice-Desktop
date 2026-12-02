import { Marked, type Tokens } from "marked";
import DOMPurify from "dompurify";
import hljs from "highlight.js/lib/common";
import { t } from "./i18n";

const escapeHtml = (s: string) =>
  s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");

// Blocs de code : le cadre de l'application (en-tête, bouton « Copier ») n'est jamais soumis
// au texte du modèle. Le moteur Markdown laisse un marqueur aléatoire (imprévisible pour le
// modèle), remplacé par le bloc de confiance APRÈS la désinfection.
let codeBlocks: { language: string; html: string }[] = [];
let codeNonce = "";
const codeMarker = (i: number) => `VDCODE${codeNonce}X${i}`;

const marked = new Marked({
  gfm: true,
  breaks: false,
  renderer: {
    code({ text, lang }: Tokens.Code) {
      const language = (lang || "").trim().split(/\s+/)[0];
      let html: string;
      try {
        html = language && hljs.getLanguage(language)
          ? hljs.highlight(text, { language, ignoreIllegals: true }).value
          : hljs.highlightAuto(text).value;
      } catch {
        html = escapeHtml(text);
      }
      const i = codeBlocks.push({ language, html }) - 1;
      return `<p>${codeMarker(i)}</p>\n`;
    },
  },
});

/** Classes admises dans le contenu rendu : coloration syntaxique uniquement (hljs). */
const SAFE_CLASS = /^(hljs(-[\w-]+)?|language-[\w+#.-]+|[a-z]+_+)$/;

DOMPurify.addHook("uponSanitizeAttribute", (_node, data) => {
  // Jamais de classes de l'application (boutons, panneaux, superpositions…) depuis le modèle.
  if (data.attrName !== "class") return;
  data.attrValue = data.attrValue.split(/\s+/).filter((c) => SAFE_CLASS.test(c)).join(" ");
  if (!data.attrValue) data.keepAttr = false;
});

DOMPurify.addHook("afterSanitizeAttributes", (node) => {
  if (node.tagName === "A") node.setAttribute("data-external", "");
});

/** Réponse du modèle : rien d'interactif ni d'attribut de contrôle de l'application. */
const MD_CONFIG = {
  FORBID_TAGS: [
    "style", "form", "input", "iframe", "img", "button", "textarea", "select", "option", "optgroup",
    "label", "fieldset", "output", "dialog", "details", "summary", "svg", "math", "template", "slot",
    "video", "audio", "source", "track", "picture", "object", "embed", "link", "meta", "base",
  ],
  FORBID_ATTR: [
    "style", "hidden", "id", "name", "tabindex", "contenteditable", "draggable", "popover",
    "popovertarget", "inert", "accesskey", "autofocus", "for", "form", "formaction", "target",
  ],
  ALLOW_DATA_ATTR: false,
  SANITIZE_NAMED_PROPS: true,
};

/** Sortie de highlight.js (texte déjà échappé) : seulement des <span class="hljs-…">. */
const HLJS_CONFIG = { ALLOWED_TAGS: ["span"], ALLOWED_ATTR: ["class"], ALLOW_DATA_ATTR: false };

function codeBlockHtml(language: string, html: string): string {
  return `<div class="code-block"><div class="code-head"><span>${escapeHtml(language || "code")}</span>` +
    `<button type="button" class="copy-code">${t("copy")}</button></div>` +
    `<pre><code class="hljs">${DOMPurify.sanitize(html, HLJS_CONFIG)}</code></pre></div>`;
}

export function renderMarkdown(src: string): string {
  codeBlocks = [];
  // getRandomValues (et non randomUUID) : disponible même hors « contexte sécurisé » (tauri:// sous Linux).
  codeNonce = Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, "0")).join("");
  try {
    const html = marked.parse(src, { async: false }) as string;
    const clean = DOMPurify.sanitize(html, MD_CONFIG);
    const blocks = codeBlocks;
    return clean.replace(new RegExp(`<p>VDCODE${codeNonce}X(\\d+)</p>`, "g"), (all, n: string) => {
      const b = blocks[Number(n)];
      return b ? codeBlockHtml(b.language, b.html) : all;
    });
  } finally {
    codeBlocks = [];
  }
}

/** Image affichable : data URL base64 d'un format raster connu, sinon null (valeurs venant de
 * l'API, du stockage ou d'une conversation importée : jamais interpolées telles quelles). */
const IMAGE_SRC = /^data:image\/(png|jpeg|jpg|webp|gif);base64,[A-Za-z0-9+/=]+$/;
export const safeImageSrc = (src: unknown): string | null =>
  typeof src === "string" && IMAGE_SRC.test(src) ? src : null;

export { escapeHtml };
