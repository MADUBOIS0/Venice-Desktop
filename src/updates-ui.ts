// Mises à jour : bandeau, installation signée en un clic (build signé seulement),
// sinon lien vers la page de la release ; vérification périodique.
import { openUrl } from "@tauri-apps/plugin-opener";
import { api } from "./api";
import { escapeHtml } from "./markdown";
import { $, activeRuns, el, errMsg, state } from "./state";
import { toast } from "./ui";
import { locale, t } from "./i18n";

// ---------------------------------------------------------------- mises à jour

/** Installation automatique possible (build signé, type d'installation compatible). */
let updaterSupported = false;
let installing = false;
const updateStatus = () => $("#update-status");

function renderUpdateBanner() {
  const u = state.update;
  if (!u?.available || u.latest === state.settings.skippedVersion) {
    el.updateBanner.hidden = true;
    return;
  }
  el.updateBanner.innerHTML = `<span>🎉 <strong>Venice Desktop ${escapeHtml(u.latest)}</strong> ${t("updateAvailable")} ${escapeHtml(u.current)}).</span>
    <span class="row">
      ${updaterSupported
        ? `<button type="button" class="btn-primary sm" data-upd="install">${t("installRestart")}</button>
      <button type="button" class="btn-ghost sm" data-upd="notes">${t("whatsNew")}</button>`
        : `<button type="button" class="btn-primary sm" data-upd="notes">${t("openReleasePage")}</button>`}
      <button type="button" class="btn-ghost sm" data-upd="skip">${t("skipVersion")}</button>
      <button type="button" class="icon-btn sm" data-upd="close" title="${t("closeWord")}">×</button>
    </span>`;
  el.updateBanner.hidden = false;
}

el.updateBanner.addEventListener("click", (e) => {
  const action = (e.target as HTMLElement).closest<HTMLElement>("[data-upd]")?.dataset.upd;
  const u = state.update;
  if (!action || !u) return;
  // Installation automatique uniquement dans un build signé (clé publique intégrée) ;
  // sinon, seule la page de la release est proposée : l'utilisateur choisit l'installateur.
  if (action === "install" && updaterSupported) installUpdate();
  if (action === "notes") openUrl(u.releaseUrl).catch((err) => toast(errMsg(err), true));
  if (action === "skip") {
    state.settings.skippedVersion = u.latest;
    api.saveSettings(state.settings).catch(() => {});
  }
  if (action === "skip" || action === "close") el.updateBanner.hidden = true;
});

/** Télécharge, vérifie la signature, installe puis redémarre (géré côté Rust). */
async function installUpdate() {
  if (installing) return;
  // Toutes conversations confondues : l'installation redémarre l'application.
  if (activeRuns().length) {
    toast(t("waitForTask"), true);
    return;
  }
  installing = true;
  const btn = el.updateBanner.querySelector<HTMLButtonElement>('[data-upd="install"]');
  if (btn) btn.disabled = true;
  try {
    await api.installUpdate(({ done, total }) => {
      if (btn) {
        btn.textContent = total
          ? t("downloadPercent", { pct: Math.round((done / total) * 100) })
          : t("downloadMegabytes", { mb: (done / 1048576).toLocaleString(locale(), { minimumFractionDigits: 1, maximumFractionDigits: 1 }) });
      }
    });
  } catch (e) {
    toast(errMsg(e), true);
    if (btn) {
      btn.disabled = false;
      btn.textContent = t("installRestart");
    }
  } finally {
    installing = false;
  }
}

async function checkUpdate(manual = false) {
  try {
    state.update = await api.checkUpdate();
    const u = state.update;
    updateStatus().textContent = u.available
      ? `${t("versionAvailable")} ${u.latest} ${t("versionAvailableMid")} ${u.current}).`
      : `${t("upToDate")} ${u.current}).`;
    if (manual && u.available && u.latest === state.settings.skippedVersion) {
      state.settings.skippedVersion = "";
    }
    renderUpdateBanner();
  } catch (e) {
    updateStatus().textContent = `${t("checkFailed")} ${errMsg(e)}`;
    if (manual) toast(`${t("checkFailed")} ${errMsg(e)}`, true);
  }
}
$("#check-update").addEventListener("click", () => checkUpdate(true));

/** Au démarrage : installation possible ? puis vérification, et toutes les 6 h. */
export async function initUpdates() {
  updaterSupported = await api.updaterSupported().catch(() => false);
  if (state.settings.checkUpdates) {
    checkUpdate();
    window.setInterval(() => state.settings.checkUpdates && checkUpdate(), 6 * 3600 * 1000);
  }
}
