// Panneau des tâches : exécutions actives de toutes les conversations (arrière-plan compris),
// indicateur global dans la barre du haut et file des approbations en attente.
import { activeRuns, convOf, state, type RunState } from "./state";
import { escapeHtml } from "./markdown";
import { icons } from "./ui";
import { fmtDuration } from "./usage";
import { currentLang, onLangChange, t } from "./i18n";
import { openConversation } from "./sidebar";
import { runTitle, stopAll, stopRun } from "./run";
import { bulletinEntry } from "./bulletin";

const $ = <T extends HTMLElement = HTMLElement>(sel: string) => document.querySelector(sel) as T;

const btn = $<HTMLButtonElement>("#tasks-btn");
const btnLabel = btn.querySelector<HTMLElement>(".tasks-label")!;
const btnBadge = btn.querySelector<HTMLElement>(".tasks-badge")!;
const panel = $("#tasks-panel");

/** « Tout arrêter » armé : un second clic dans les 3 s confirme. */
let stopAllArmed = 0;
/** Signature du dernier rendu : la structure n'est refaite que si elle change (sinon, durées seules). */
let lastSig = "";

const isWaiting = (r: RunState) => r.approvals.size > 0;

/** Approbations d'abord, puis exécutions en cours, puis file d'attente ; les plus anciennes en tête. */
function sortedRuns(): RunState[] {
  const rank = (r: RunState) => (isWaiting(r) ? 0 : r.queued ? 2 : 1);
  return activeRuns().sort((a, b) => rank(a) - rank(b) || (a.activity?.runStart ?? a.startedAt) - (b.activity?.runStart ?? b.startedAt));
}

function convTitle(id: string) {
  return convOf(id)?.title || state.convs.find((c) => c.id === id)?.title || t("newConversation");
}

/** Conversation, puis tâche (exécution parallèle dans la même conversation). */
function titleOf(r: RunState) {
  const conv = convTitle(r.convId);
  return r.taskId ? `${conv} › ${runTitle(r, convOf(r.convId))}` : conv;
}

function kindOf(id: string) {
  return convOf(id)?.kind ?? state.convs.find((c) => c.id === id)?.kind ?? "chat";
}

/** Durée totale et étape : rafraîchies chaque seconde sans refaire la ligne. */
function metaText(r: RunState) {
  const a = r.activity;
  const start = a?.runStart ?? r.startedAt;
  const step = a && a.maxSteps > 1 ? ` · ${t("stepShort")} ${a.step}/${a.maxSteps}` : "";
  return `${t("totalWord")} ${fmtDuration(Date.now() - start)}${step}`;
}

const plural = (n: number, one: string, many: string) => (n === 1 ? t(one) : t(many, { n }));

/** Bulletin partagé : fichiers modifiés et dernière note de l'agent. */
function bulletinHtml(r: RunState) {
  const e = bulletinEntry(r.id);
  if (!e || (!e.changed.length && !e.notes.length)) return "";
  const files = e.changed.length > 3 ? `${e.changed.slice(-3).join(", ")} (+${e.changed.length - 3})` : e.changed.join(", ");
  const note = e.notes[e.notes.length - 1]?.text;
  return `<div class="task-bulletin">
    ${files ? `<div title="${escapeHtml(e.changed.join("\n"))}">${escapeHtml(t("bulletinChanged", { files }))}</div>` : ""}
    ${note ? `<div class="task-note">${escapeHtml(t("bulletinNote", { text: note }))}</div>` : ""}
  </div>`;
}

const bulletinSig = (r: RunState) => {
  const e = bulletinEntry(r.id);
  return e ? String(e.rev) : "";
};

function rowHtml(r: RunState) {
  const id = escapeHtml(r.id);
  const waiting = isWaiting(r);
  const cls = `task-row${waiting ? " waiting" : ""}${r.queued ? " queued" : ""}${state.current?.id === r.convId ? " current" : ""}`;
  const a = r.activity;
  const status = waiting
    ? `<span class="task-pill warn">${escapeHtml(plural(r.approvals.size, "approvalsPendingOne", "approvalsPendingMany"))}</span>`
    : r.queued
      ? `<span class="task-pill">${escapeHtml(t("queuedWaiting"))}</span>`
      : "";
  const phase = waiting
    ? `<strong>${escapeHtml(t("taskAwaitingApproval"))}</strong>`
    : a?.phase
      ? `<strong>${escapeHtml(a.phase)}</strong>${a.detail ? ` <span class="task-detail">${escapeHtml(a.detail)}</span>` : ""}`
      : "";
  const open = waiting
    ? `<button type="button" class="btn-primary sm" data-task="open">${escapeHtml(t("taskApproveIn"))}</button>`
    : `<button type="button" class="btn-ghost sm" data-task="open">${escapeHtml(t("taskOpen"))}</button>`;
  return `<div class="${cls}" data-run="${id}">
    <span class="task-dot"></span>
    <div class="task-main">
      <div class="task-head"><span class="task-title">${escapeHtml(titleOf(r))}</span><span class="task-kind">${escapeHtml(t(kindOf(r.convId)))}</span>${status}</div>
      ${phase ? `<div class="task-phase">${phase}</div>` : ""}
      ${bulletinHtml(r)}
      <div class="task-meta" data-meta>${escapeHtml(metaText(r))}</div>
    </div>
    <div class="task-actions">
      ${open}
      <button type="button" class="icon-btn sm" data-task="stop" title="${escapeHtml(t("taskStop"))}" aria-label="${escapeHtml(t("taskStop"))}">${icons.stop}</button>
    </div>
  </div>`;
}

/** Place le panneau sous le bouton de la barre du haut (bannière de mise à jour comprise). */
function placePanel() {
  const rect = btn.getBoundingClientRect();
  panel.style.top = `${Math.round(rect.bottom + 6)}px`;
  panel.style.right = `${Math.max(8, Math.round(window.innerWidth - rect.right))}px`;
}

function renderPanel(runs: RunState[]) {
  const approvals = runs.reduce((n, r) => n + r.approvals.size, 0);
  const armed = stopAllArmed > Date.now();
  const sig = [
    currentLang(),
    armed,
    state.current?.id ?? "",
    ...runs.map((r) => [r.id, r.queued, r.approvals.size, r.activity?.phase, r.activity?.detail, titleOf(r), kindOf(r.convId), bulletinSig(r)].join("\u0001")),
  ].join("\u0002");
  if (sig === lastSig) {
    // Rien n'a changé hormis le temps : on ne touche qu'aux durées (les clics restent fiables).
    for (const r of runs) {
      const meta = panel.querySelector<HTMLElement>(`.task-row[data-run="${CSS.escape(r.id)}"] [data-meta]`);
      if (meta) meta.textContent = metaText(r);
    }
    return;
  }
  lastSig = sig;
  panel.innerHTML = `<div class="tasks-head">
      <strong>${escapeHtml(t("tasksHeading"))}</strong>
      ${approvals ? `<span class="task-pill warn">${escapeHtml(plural(approvals, "approvalsPendingOne", "approvalsPendingMany"))}</span>` : ""}
      <span class="spacer"></span>
      ${runs.length ? `<button type="button" class="btn-ghost sm danger${armed ? " confirm" : ""}" data-task="stop-all">${escapeHtml(armed ? t("clickAgainToConfirm") : t("taskStopAll"))}</button>` : ""}
    </div>
    <div class="tasks-list">${runs.map(rowHtml).join("") || `<p class="tasks-empty">${escapeHtml(t("tasksEmpty"))}</p>`}</div>`;
}

/** Redessine l'indicateur (et le panneau s'il est ouvert). Appelé à chaque « venice:runs ». */
export function renderTasks() {
  const runs = sortedRuns();
  const approvals = runs.reduce((n, r) => n + r.approvals.size, 0);
  btn.hidden = runs.length === 0;
  btn.classList.toggle("waiting", approvals > 0);
  btnLabel.textContent = plural(runs.length, "tasksRunningOne", "tasksRunningMany");
  btnBadge.hidden = approvals === 0;
  btnBadge.textContent = String(approvals);
  btnBadge.title = approvals ? plural(approvals, "approvalsPendingOne", "approvalsPendingMany") : "";
  if (!runs.length && !panel.hidden) toggleTasksPanel(false);
  if (panel.hidden) return;
  placePanel();
  renderPanel(runs);
}

export function toggleTasksPanel(open = panel.hidden) {
  panel.hidden = !open;
  btn.setAttribute("aria-expanded", String(open));
  lastSig = "";
  stopAllArmed = 0;
  if (open) renderTasks();
}

/** Échap : ferme le panneau s'il est ouvert (renvoie vrai si c'était le cas). */
export function closeTasksPanel(): boolean {
  if (panel.hidden) return false;
  toggleTasksPanel(false);
  return true;
}

async function openRun(run: RunState, waiting: boolean) {
  toggleTasksPanel(false);
  // La tâche ouverte devient la tâche suivie (barre d'activité, Échap).
  // (Sous-agent : on suit son agent principal ; la carte du sous-agent est amenée à l'écran.)
  state.selectedRun.set(run.convId, (run.sub?.parent ?? run).id);
  if (state.current?.id !== run.convId) await openConversation(run.convId);
  else window.dispatchEvent(new Event("venice:runs"));
  const block = run.sub
    ? document.querySelector(`[data-subagent="${CSS.escape(run.sub.rec.id)}"]`)
    : run.taskId
      ? document.querySelector(`.task-block[data-task="${CSS.escape(run.taskId)}"]`)
      : null;
  // Les cartes d'approbation sont rendues dans le fil : on amène la première (de la tâche) à l'écran.
  const pending = (block ?? document).querySelector(".tool.pending");
  if (waiting && pending) pending.scrollIntoView({ block: "center" });
  else block?.scrollIntoView({ block: "start" });
}

btn.addEventListener("click", () => toggleTasksPanel());

panel.addEventListener("click", (e) => {
  const target = e.target as HTMLElement;
  const action = target.closest<HTMLElement>("[data-task]")?.dataset.task;
  if (!action) return;
  if (action === "stop-all") {
    if (stopAllArmed > Date.now()) {
      stopAllArmed = 0;
      stopAll();
    } else {
      stopAllArmed = Date.now() + 3000;
      setTimeout(renderTasks, 3100);
    }
    renderTasks();
    return;
  }
  const runId = target.closest<HTMLElement>(".task-row")?.dataset.run;
  const run = runId ? state.runs.get(runId) : undefined;
  if (!run) return;
  if (action === "open") openRun(run, isWaiting(run));
  else if (action === "stop") stopRun(run);
});

document.addEventListener("click", (e) => {
  if (panel.hidden) return;
  const target = e.target as HTMLElement;
  if (target.isConnected && !target.closest("#tasks-panel, #tasks-btn")) toggleTasksPanel(false);
});

window.addEventListener("resize", () => {
  if (!panel.hidden) placePanel();
});
window.addEventListener("venice:runs", renderTasks);
window.addEventListener("venice:bulletin", renderTasks);
onLangChange(() => {
  lastSig = "";
  renderTasks();
});
