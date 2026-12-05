// Galerie : toutes les images générées, toutes conversations confondues.
import { api, type GalleryItem } from "./api";
import { escapeHtml, safeImageSrc } from "./markdown";
import { $, errMsg } from "./state";
import { openLightbox } from "./lightbox";
import { openConversation } from "./sidebar";
import { t } from "./i18n";

const dlg = $<HTMLDialogElement>("#gallery");
const grid = $("#gallery-grid");
const search = $<HTMLInputElement>("#gallery-search");
let items: GalleryItem[] = [];

const fileName = (g: GalleryItem) => g.prompt.replace(/[^\p{L}\p{N} _-]+/gu, " ").trim().slice(0, 50).replace(/\s+/g, "-") || "image";

function render() {
  const q = search.value.trim().toLowerCase();
  // Images lues dans le stockage (conversations importées comprises) : data URL validée.
  const shown = items
    .map((g, i) => ({ g, i, src: safeImageSrc(g.src) }))
    .filter(({ g, src }) => src && (!q || `${g.prompt} ${g.convTitle} ${g.model}`.toLowerCase().includes(q)));
  grid.innerHTML = shown.length
    ? shown
        .map(
          ({ g, i, src }) => `<button type="button" class="gallery-item" data-i="${i}" title="${escapeHtml(g.prompt)}">
            <img src="${src}" alt="${escapeHtml(g.prompt.slice(0, 80))}" loading="lazy" />
            <small>${escapeHtml(g.prompt || g.convTitle)}</small>
          </button>`,
        )
        .join("")
    : `<p class="muted small">${items.length ? t("noImageMatch") : t("noImageYet")}</p>`;
}

search.addEventListener("input", render);
$("#gallery-close").addEventListener("click", () => dlg.close());
grid.addEventListener("click", (e) => {
  const b = (e.target as HTMLElement).closest<HTMLElement>("[data-i]");
  const g = b && items[Number(b.dataset.i)];
  if (!g || !safeImageSrc(g.src)) return;
  openLightbox(g.src, fileName(g), {
    openConv: () => {
      dlg.close();
      openConversation(g.convId);
    },
  });
});

export async function openGallery() {
  dlg.showModal();
  grid.innerHTML = `<p class="muted small">${t("loading")}</p>`;
  try {
    items = await api.listGallery();
    render();
  } catch (e) {
    grid.innerHTML = `<p class="small error">${escapeHtml(errMsg(e))}</p>`;
  }
}
